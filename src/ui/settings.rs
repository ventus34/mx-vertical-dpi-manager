//! Optional on-demand settings window (`eframe` / `egui`) instantiated only when requested.

use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use eframe::egui;

use crate::config::{AppConfig, default_state_dir, parse_presets_csv};
use crate::controller::state::{ConnectionState, DpiSyncState, EngineSnapshot};
use crate::instance::{InstanceError, SettingsWindowLock};
use crate::ipc::{IpcRequest, IpcResponse, send_ipc_request};
use crate::platform::{self, AutostartStatus};

struct SharedState {
    snapshot: Option<EngineSnapshot>,
    ipc_error: Option<String>,
    autostart: AutostartStatus,
}

struct SettingsApp {
    state_dir: std::path::PathBuf,
    shared: Arc<Mutex<SharedState>>,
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
    fn new(
        state_dir: std::path::PathBuf,
        shared: Arc<Mutex<SharedState>>,
        ctx: egui::Context,
    ) -> Self {
        let (slider_dpi, presets, presets_input) = {
            let guard = shared.lock().unwrap();
            if let Some(ref snap) = guard.snapshot {
                let d = snap
                    .device
                    .as_ref()
                    .and_then(|dev| dev.observed_dpi)
                    .unwrap_or(snap.desired_dpi);
                let p_str = snap
                    .config
                    .presets
                    .iter()
                    .map(u16::to_string)
                    .collect::<Vec<_>>()
                    .join(", ");
                (d, snap.config.presets.clone(), p_str)
            } else {
                let def = AppConfig::default();
                let p_str = def
                    .presets
                    .iter()
                    .map(u16::to_string)
                    .collect::<Vec<_>>()
                    .join(", ");
                (def.current_dpi, def.presets, p_str)
            }
        };

        // Reactive background poller active ONLY while settings window is open.
        let poll_dir = state_dir.clone();
        let poll_shared = shared.clone();
        let focus_ctx = ctx.clone();
        let _ = thread::Builder::new()
            .name("mxdpi-settings-poll".into())
            .spawn(move || {
                let focus_path = poll_dir.join("settings.focus");
                let mut last_focus_mtime = std::fs::metadata(&focus_path)
                    .and_then(|m| m.modified())
                    .ok();
                loop {
                    thread::sleep(Duration::from_millis(900));
                    let cur_focus_mtime = std::fs::metadata(&focus_path)
                        .and_then(|m| m.modified())
                        .ok();
                    if cur_focus_mtime.is_some() && cur_focus_mtime != last_focus_mtime {
                        last_focus_mtime = cur_focus_mtime;
                        focus_ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                        focus_ctx.request_repaint();
                    }

                    let next_snap = send_ipc_request(&poll_dir, &IpcRequest::Status);
                    let mut changed = false;
                    {
                        let Ok(mut guard) = poll_shared.lock() else {
                            break;
                        };
                        match next_snap {
                            Ok(IpcResponse::Snapshot(snap)) => {
                                if guard.snapshot.as_ref() != Some(&*snap) {
                                    guard.snapshot = Some(*snap);
                                    changed = true;
                                }
                                if guard.ipc_error.is_some() {
                                    guard.ipc_error = None;
                                    changed = true;
                                }
                            }
                            Ok(IpcResponse::Error(msg)) => {
                                guard.ipc_error = Some(msg);
                                changed = true;
                            }
                            Ok(_) => {}
                            Err(e) => {
                                let msg = e.to_string();
                                if guard.ipc_error.as_deref() != Some(msg.as_str()) {
                                    guard.ipc_error = Some(msg);
                                    changed = true;
                                }
                            }
                        }
                    }
                    if changed {
                        ctx.request_repaint();
                    }
                }
            });

        Self {
            state_dir,
            shared,
            slider_dpi,
            last_committed_dpi: slider_dpi,
            presets_input,
            presets_dirty: false,
            status_banner: None,
            last_seen_desired: Some(slider_dpi),
            last_seen_presets: presets,
            initial_focus_sent: false,
        }
    }

    fn send_command(&mut self, req: IpcRequest) -> bool {
        match send_ipc_request(&self.state_dir, &req) {
            Ok(IpcResponse::Snapshot(snap))
            | Ok(IpcResponse::DpiApplied { snapshot: snap, .. }) => {
                let mut guard = self.shared.lock().unwrap();
                guard.snapshot = Some(*snap);
                guard.ipc_error = None;
                self.status_banner = None;
                true
            }
            Ok(IpcResponse::Ok) => true,
            Ok(IpcResponse::Error(msg)) => {
                self.status_banner = Some(msg);
                false
            }
            Err(e) => {
                self.status_banner = Some(format!("IPC error: {e}"));
                false
            }
        }
    }
}

impl eframe::App for SettingsApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let (snap_opt, ipc_err, autostart) = {
            let guard = self.shared.lock().unwrap();
            (
                guard.snapshot.clone(),
                guard.ipc_error.clone(),
                guard.autostart.clone(),
            )
        };

        if !self.initial_focus_sent {
            self.initial_focus_sent = true;
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::Focus);
        }

        if let Some(ref snap) = snap_opt {
            if self.last_seen_desired != Some(snap.desired_dpi) {
                let next_dpi = snap
                    .device
                    .as_ref()
                    .and_then(|d| d.observed_dpi)
                    .unwrap_or(snap.desired_dpi);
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

            if let Some(ref err) = ipc_err {
                ui.colored_label(egui::Color32::LIGHT_RED, format!("Engine IPC: {err}"));
                ui.add_space(4.0);
            }

            let Some(snap) = snap_opt else {
                ui.label("Waiting for MX DPI Manager engine…");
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
                    let dpi_to_send = self.slider_dpi;
                    if self.send_command(IpcRequest::SetDpi {
                        dpi: dpi_to_send,
                        persist: true,
                    }) {
                        self.last_committed_dpi = dpi_to_send;
                    }
                }

                ui.horizontal_wrapped(|ui| {
                    for &preset in &snap.config.presets {
                        let selected = snap.device.as_ref().and_then(|d| d.observed_dpi) == Some(preset);
                        if ui.selectable_label(selected, format!("{preset}")).clicked() {
                            self.slider_dpi = preset;
                            if self.send_command(IpcRequest::SetDpi {
                                dpi: preset,
                                persist: true,
                            }) {
                                self.last_committed_dpi = preset;
                            }
                        }
                    }
                });
            });

            ui.add_space(6.0);

            // Top Button & Presets Card
            egui::Frame::group(ui.style()).show(ui, |ui| {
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
                            Ok(parsed) => {
                                if self.send_command(IpcRequest::UpdatePresets(parsed.clone())) {
                                    self.presets_dirty = false;
                                    self.status_banner = Some(format!("Saved presets: {parsed:?}"));
                                }
                            }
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

                let mut autostart_enabled = autostart.installed;
                if ui
                    .checkbox(
                        &mut autostart_enabled,
                        format!("Launch at login ({})", autostart.adapter_name),
                    )
                    .changed()
                {
                    let res = if autostart_enabled {
                        platform::install_autostart(false, false).map(|_| ())
                    } else {
                        platform::uninstall_autostart(false).map(|_| ())
                    };
                    match res {
                        Ok(()) => {
                            self.shared.lock().unwrap().autostart = platform::autostart_status();
                        }
                        Err(e) => {
                            self.status_banner = Some(format!("Autostart error: {e}"));
                        }
                    }
                }

                if !autostart.legacy_entries.is_empty() {
                    ui.colored_label(
                        egui::Color32::YELLOW,
                        format!(
                            "Legacy startup entry detected: {}. Run 'mxdpi install --migrate-legacy' to clean up.",
                            autostart.legacy_entries.join(", ")
                        ),
                    );
                }
            });

            if let Some(ref banner) = self.status_banner {
                ui.add_space(4.0);
                ui.label(banner);
            }

            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if ui.button("Reconnect device").clicked() {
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

    let initial_snap = match send_ipc_request(&state_dir, &IpcRequest::Status) {
        Ok(IpcResponse::Snapshot(s)) => (Some(*s), None),
        Ok(IpcResponse::Error(msg)) => (None, Some(msg)),
        Ok(_) => (None, None),
        Err(e) => (None, Some(e.to_string())),
    };

    let shared = Arc::new(Mutex::new(SharedState {
        snapshot: initial_snap.0,
        ipc_error: initial_snap.1,
        autostart: platform::autostart_status(),
    }));

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([430.0, 500.0])
            .with_min_inner_size([390.0, 440.0])
            .with_title("MX DPI Manager — Settings"),
        ..Default::default()
    };

    let shared_c = shared.clone();
    let dir_c = state_dir.clone();
    match eframe::run_native(
        "MX DPI Manager — Settings",
        options,
        Box::new(move |cc| {
            Ok(Box::new(SettingsApp::new(
                dir_c,
                shared_c,
                cc.egui_ctx.clone(),
            )))
        }),
    ) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("Settings UI error: {e}");
            1
        }
    }
}
