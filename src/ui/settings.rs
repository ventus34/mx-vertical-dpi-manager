//! Optional on-demand settings window (`eframe` / `egui`) instantiated only when requested.

use std::io;
use std::path::PathBuf;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use eframe::egui;

use crate::config::{DEFAULT_DPI, default_state_dir, parse_presets_csv};
use crate::controller::state::{ConnectionState, DpiSyncState, EngineSnapshot};
use crate::hidpp::features::dpi::SetDpiOutcome;
use crate::instance::{InstanceError, SettingsWindowLock};
use crate::ipc::{IpcError, IpcRequest, IpcResponse, send_ipc_request};
use crate::platform::{self, AutostartStatus};

const STATUS_POLL_INTERVAL: Duration = Duration::from_millis(900);

enum SettingsUpdate {
    Status(Result<Box<EngineSnapshot>, String>),
    Command(Result<IpcResponse, IpcError>),
}

fn run_ipc_worker(
    state_dir: PathBuf,
    commands: mpsc::Receiver<IpcRequest>,
    updates: mpsc::Sender<SettingsUpdate>,
    ctx: egui::Context,
) {
    let focus_path = state_dir.join("settings.focus");
    let mut last_focus_mtime = std::fs::metadata(&focus_path)
        .and_then(|m| m.modified())
        .ok();
    let mut last_status = None;
    let mut next_poll = Instant::now();

    loop {
        let delay = next_poll.saturating_duration_since(Instant::now());
        match commands.recv_timeout(delay) {
            Ok(command) => {
                let response = send_ipc_request(&state_dir, &command);
                if updates.send(SettingsUpdate::Command(response)).is_err() {
                    break;
                }
                ctx.request_repaint();
                next_poll = Instant::now();
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let focus_mtime = std::fs::metadata(&focus_path)
                    .and_then(|m| m.modified())
                    .ok();
                if focus_mtime.is_some() && focus_mtime != last_focus_mtime {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                    ctx.request_repaint();
                }
                last_focus_mtime = focus_mtime;

                let status = match send_ipc_request(&state_dir, &IpcRequest::Status) {
                    Ok(IpcResponse::Snapshot(snapshot)) => Ok(snapshot),
                    Ok(IpcResponse::Error(error)) => Err(error),
                    Ok(_) => Err("Unexpected engine status response".into()),
                    Err(error) => Err(error.to_string()),
                };
                if last_status.as_ref() != Some(&status) {
                    last_status = Some(status.clone());
                    if updates.send(SettingsUpdate::Status(status)).is_err() {
                        break;
                    }
                    ctx.request_repaint();
                }
                next_poll = Instant::now() + STATUS_POLL_INTERVAL;
            }
        }
    }
}

struct SettingsApp {
    commands: mpsc::Sender<IpcRequest>,
    updates: mpsc::Receiver<SettingsUpdate>,
    pending_command: Option<IpcRequest>,
    snapshot: Option<Box<EngineSnapshot>>,
    ipc_error: Option<String>,
    autostart: AutostartStatus,
    slider_dpi: u16,
    last_committed_dpi: u16,
    presets_input: String,
    presets_dirty: bool,
    status_banner: Option<String>,
    last_seen_desired: Option<u16>,
    last_seen_presets: Vec<u16>,
    initial_focus_sent: bool,
}

impl SettingsApp {
    fn new(state_dir: PathBuf, autostart: AutostartStatus, ctx: egui::Context) -> io::Result<Self> {
        let (commands, command_rx) = mpsc::channel();
        let (update_tx, updates) = mpsc::channel();
        thread::Builder::new()
            .name("mxdpi-settings-ipc".into())
            .spawn(move || run_ipc_worker(state_dir, command_rx, update_tx, ctx))?;

        Ok(Self {
            commands,
            updates,
            pending_command: None,
            snapshot: None,
            ipc_error: None,
            autostart,
            slider_dpi: DEFAULT_DPI,
            last_committed_dpi: DEFAULT_DPI,
            presets_input: String::new(),
            presets_dirty: false,
            status_banner: None,
            last_seen_desired: None,
            last_seen_presets: Vec::new(),
            initial_focus_sent: false,
        })
    }

    fn send_command(&mut self, request: IpcRequest) {
        if self.pending_command.is_none() {
            if self.commands.send(request.clone()).is_ok() {
                self.pending_command = Some(request);
                self.status_banner = None;
            } else {
                self.status_banner = Some("The settings IPC worker has stopped".into());
            }
        }
    }

    fn apply_updates(&mut self) {
        while let Ok(update) = self.updates.try_recv() {
            match update {
                SettingsUpdate::Status(Ok(snapshot)) => {
                    self.snapshot = Some(snapshot);
                    self.ipc_error = None;
                }
                SettingsUpdate::Status(Err(error)) => self.ipc_error = Some(error),
                SettingsUpdate::Command(result) => self.apply_command_result(result),
            }
        }
    }

    fn apply_command_result(&mut self, result: Result<IpcResponse, IpcError>) {
        let request = self.pending_command.take();
        match result {
            Ok(IpcResponse::Snapshot(snapshot)) => {
                self.snapshot = Some(snapshot);
                self.ipc_error = None;
            }
            Ok(IpcResponse::DpiApplied { outcome, snapshot }) => {
                self.snapshot = Some(snapshot);
                self.ipc_error = None;
                if let SetDpiOutcome::Mismatch {
                    requested,
                    observed,
                } = outcome
                {
                    self.status_banner = Some(format!(
                        "Requested {requested} DPI. The sensor reported {observed} DPI."
                    ));
                    return;
                }
            }
            Ok(IpcResponse::DpiDeferred(snapshot)) => {
                self.status_banner = Some(format!(
                    "Queued {} DPI for when a mouse connects.",
                    snapshot.desired_dpi
                ));
                self.snapshot = Some(snapshot);
                self.ipc_error = None;
            }
            Ok(IpcResponse::Ok) => {}
            Ok(IpcResponse::Error(error)) => {
                self.status_banner = Some(error);
                return;
            }
            Err(error) => {
                self.status_banner = Some(format!("IPC error: {error}"));
                return;
            }
        }
        match request {
            Some(IpcRequest::SetDpi { dpi, .. }) => self.last_committed_dpi = dpi,
            Some(IpcRequest::UpdatePresets(presets)) => {
                self.presets_dirty = false;
                self.status_banner = Some(format!("Saved presets: {presets:?}"));
            }
            _ => {}
        }
    }
}

impl eframe::App for SettingsApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.apply_updates();
        let snap_opt = self.snapshot.clone();

        if !self.initial_focus_sent {
            self.initial_focus_sent = true;
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::Focus);
        }

        if let Some(ref snap) = snap_opt {
            if self.last_seen_desired != Some(snap.desired_dpi) {
                let next_dpi = if snap.dpi_sync_state == DpiSyncState::UnverifiedAck {
                    snap.desired_dpi
                } else {
                    snap.device
                        .as_ref()
                        .and_then(|d| d.observed_dpi)
                        .unwrap_or(snap.desired_dpi)
                };
                self.slider_dpi = next_dpi;
                self.last_committed_dpi = next_dpi;
                self.last_seen_desired = Some(snap.desired_dpi);
            }
            if !self.presets_dirty && self.last_seen_presets != snap.config.presets {
                self.presets_input = snap
                    .config
                    .presets
                    .iter()
                    .map(u16::to_string)
                    .collect::<Vec<_>>()
                    .join(", ");
                self.last_seen_presets = snap.config.presets.clone();
            }
        }

        egui::CentralPanel::default().show(ui, |ui| {
            ui.heading("MX DPI Manager");
            ui.add_space(4.0);

            if let Some(ref err) = self.ipc_error {
                ui.colored_label(egui::Color32::LIGHT_RED, format!("Engine IPC: {err}"));
                ui.add_space(4.0);
            }

            let Some(snap) = snap_opt else {
                ui.label("Waiting for MX DPI Manager engine…");
                if ui.button("Close to tray").clicked() {
                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                }
                return;
            };

            // Device & Battery Card
            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.strong("Device & Battery");
                match (&snap.connection_state, &snap.device) {
                    (ConnectionState::Connected, Some(dev)) => {
                        ui.label(format!("Device: {}", dev.name));
                        ui.label(format!(
                            "Connection: {} (index 0x{:02X})",
                            dev.connection, dev.device_index
                        ));
                        if let Some(ref bat) = dev.battery {
                            ui.label(format!("Battery: {}", bat.display_summary()));
                        } else {
                            ui.label("Battery: Not reported");
                        }
                        let obs = dev
                            .observed_dpi
                            .map(|d| format!("{d} DPI"))
                            .unwrap_or_else(|| "Unknown".into());
                        let sync = match &snap.dpi_sync_state {
                            DpiSyncState::Confirmed => "Confirmed".to_string(),
                            DpiSyncState::UnverifiedAck => "ACKed (unverified)".to_string(),
                            DpiSyncState::Mismatch {
                                requested,
                                observed,
                            } => format!("Mismatch (requested {requested}, got {observed})"),
                            DpiSyncState::Error(e) => format!("Error: {e}"),
                            DpiSyncState::Unknown => "Pending".to_string(),
                        };
                        ui.label(format!(
                            "Sensor DPI: {obs} · Desired: {} DPI ({sync})",
                            snap.desired_dpi
                        ));
                    }
                    (state, _) => {
                        ui.label(format!("State: {state:?}"));
                        ui.label(format!("Desired DPI: {} DPI", snap.desired_dpi));
                    }
                }
            });

            ui.add_space(6.0);

            // DPI Sensitivity Card
            egui::Frame::group(ui.style()).show(ui, |ui| {
                if self.pending_command.is_some() {
                    ui.disable();
                }
                ui.set_width(ui.available_width());
                ui.strong("Sensor DPI");

                let caps_opt = snap.device.as_ref().and_then(|d| d.supported_dpi.as_ref());
                let (min_dpi, max_dpi, step) = caps_opt
                    .map(|c| {
                        (
                            c.min().unwrap_or(400),
                            c.max().unwrap_or(4000),
                            c.step_hint().max(1),
                        )
                    })
                    .unwrap_or((400, 4000, 50));

                let mut val = self.slider_dpi.clamp(min_dpi, max_dpi);
                let slider_resp = ui.add(
                    egui::Slider::new(&mut val, min_dpi..=max_dpi)
                        .step_by(f64::from(step))
                        .suffix(" DPI"),
                );
                if slider_resp.changed() {
                    self.slider_dpi = caps_opt.and_then(|c| c.nearest(val)).unwrap_or(val);
                }
                let should_commit = slider_resp.drag_stopped()
                    || slider_resp.lost_focus()
                    || (slider_resp.changed() && !slider_resp.dragged() && !slider_resp.has_focus());
                if should_commit && self.slider_dpi != self.last_committed_dpi {
                    self.send_command(IpcRequest::SetDpi {
                        dpi: self.slider_dpi,
                        persist: true,
                    });
                }

                ui.horizontal_wrapped(|ui| {
                    for &preset in &snap.config.presets {
                        let selected = snap.device.as_ref().and_then(|d| d.observed_dpi) == Some(preset);
                        if ui.selectable_label(selected, format!("{preset}")).clicked() {
                            self.slider_dpi = preset;
                            self.send_command(IpcRequest::SetDpi {
                                dpi: preset,
                                persist: true,
                            });
                        }
                    }
                });
            });

            ui.add_space(6.0);

            // Top Button & Presets Card
            egui::Frame::group(ui.style()).show(ui, |ui| {
                if self.pending_command.is_some() {
                    ui.disable();
                }
                ui.set_width(ui.available_width());
                ui.strong("Top Button & Presets");

                let mut cycle = snap.config.top_button_cycle;
                if ui
                    .checkbox(&mut cycle, "Cycle presets with top hardware button")
                    .changed()
                {
                    self.send_command(IpcRequest::SetButtonCycle(cycle));
                }

                ui.horizontal(|ui| {
                    ui.label("Presets:");
                    let edit = ui.text_edit_singleline(&mut self.presets_input);
                    if edit.changed() {
                        self.presets_dirty = true;
                    }
                    if ui.button("Save").clicked() {
                        match parse_presets_csv(&self.presets_input) {
                            Ok(parsed) => self.send_command(IpcRequest::UpdatePresets(parsed)),
                            Err(e) => {
                                self.status_banner = Some(format!("Invalid presets: {e}"));
                            }
                        }
                    }
                });
            });

            ui.add_space(6.0);

            // Behavior & Startup Card
            egui::Frame::group(ui.style()).show(ui, |ui| {
                if self.pending_command.is_some() {
                    ui.disable();
                }
                ui.set_width(ui.available_width());
                ui.strong("Behavior & Startup");

                let mut restore = snap.config.auto_restore;
                if ui
                    .checkbox(&mut restore, "Restore desired DPI on sleep/wake & reconnect")
                    .changed()
                {
                    self.send_command(IpcRequest::SetAutoRestore(restore));
                }

                let mut notify_flag = snap.config.show_notifications;
                if ui
                    .checkbox(&mut notify_flag, "Show desktop notification & audio cue")
                    .changed()
                {
                    self.send_command(IpcRequest::SetShowNotifications(notify_flag));
                }

                let mut autostart_enabled = self.autostart.installed;
                if ui
                    .checkbox(
                        &mut autostart_enabled,
                        format!("Launch at login ({})", self.autostart.adapter_name),
                    )
                    .changed()
                {
                    match platform::set_tray_autostart(autostart_enabled) {
                        Ok(status) => self.autostart = status,
                        Err(e) => {
                            self.status_banner = Some(format!("Autostart error: {e}"));
                        }
                    }
                }

                if !self.autostart.legacy_entries.is_empty() {
                    ui.colored_label(
                        egui::Color32::YELLOW,
                        format!(
                            "Legacy startup entry detected: {}. Run 'mxdpi install --migrate-legacy' to clean up.",
                            self.autostart.legacy_entries.join(", ")
                        ),
                    );
                }
            });

            if self.pending_command.is_some() {
                ui.add_space(4.0);
                ui.label("Applying…");
            } else if let Some(ref banner) = self.status_banner {
                ui.add_space(4.0);
                ui.label(banner);
            }

            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if ui
                    .add_enabled(self.pending_command.is_none(), egui::Button::new("Reconnect device"))
                    .clicked()
                {
                    self.send_command(IpcRequest::Reconnect);
                }
                if ui.button("Close to tray").clicked() {
                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                }
            });
        });
    }
}

/// Launch the on-demand `eframe` settings window connected to the running engine over IPC.
pub fn run_settings_window() -> i32 {
    let state_dir = default_state_dir();
    let _window_lock = match SettingsWindowLock::try_acquire(&state_dir) {
        Ok(l) => l,
        Err(InstanceError::SettingsAlreadyOpen(_)) => return 0,
        Err(e) => {
            eprintln!("Settings lock error: {e}");
            return 1;
        }
    };

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([430.0, 500.0])
            .with_min_inner_size([390.0, 440.0])
            .with_title("MX DPI Manager — Settings"),
        ..Default::default()
    };

    let autostart = platform::autostart_status();
    match eframe::run_native(
        "MX DPI Manager — Settings",
        options,
        Box::new(move |cc| {
            Ok(Box::new(SettingsApp::new(
                state_dir,
                autostart,
                cc.egui_ctx.clone(),
            )?))
        }),
    ) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("Settings UI error: {e}");
            1
        }
    }
}
