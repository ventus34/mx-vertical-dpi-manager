//! Tray-first UX using `tray-icon` and `winit` with zero windows created at startup.

use std::collections::HashMap;
use std::process::{Child, Command as ProcessCommand};
use std::sync::Arc;
use std::sync::mpsc::{self, Sender};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use tracing::{error, info, warn};
use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem};
use tray_icon::{TrayIcon, TrayIconBuilder};
use winit::application::ApplicationHandler;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::window::WindowId;

use crate::config::{ConfigStore, default_state_dir};
use crate::controller::commands::{Command, CommandRequest};
use crate::controller::events::EngineEvent;
use crate::controller::state::{ConnectionState, DpiSyncState, EngineSnapshot};
use crate::controller::worker::{HidWorker, WorkerOptions};
use crate::hidpp::discovery::HidapiEnumerator;
use crate::hidpp::transport::SystemClock;
use crate::instance::{InstanceError, InstanceLock, SettingsWindowLock};
use crate::ipc::{IpcRequest, IpcResponse, IpcServer, OpenSettingsCallback, send_ipc_request};
use crate::platform::{self, AutostartStatus, notify};
use crate::ui::icon::build_tray_icon;

#[derive(Debug, Clone)]
enum TrayUserEvent {
    Engine(Box<EngineEvent>),
    Menu(MenuEvent),
    OpenSettings,
}

#[derive(Debug, Clone)]
enum MenuAction {
    SetPreset(u16),
    ToggleButtonCycle,
    ToggleAutoRestore,
    ToggleAutostart,
    #[cfg(feature = "settings-ui")]
    OpenSettings,
    Reconnect,
    Quit,
}

struct TrayApplication {
    snapshot: EngineSnapshot,
    autostart: AutostartStatus,
    autostart_error: Option<String>,
    tray_icon: Option<TrayIcon>,
    menu_actions: HashMap<MenuId, MenuAction>,
    cmd_tx: Sender<CommandRequest>,
    open_settings_on_start: bool,
    settings_child: Option<Child>,
    ipc_server: Option<IpcServer>,
    worker_join: Option<JoinHandle<()>>,
    _instance_lock: InstanceLock,
}

impl TrayApplication {
    fn format_tray_title(snap: &EngineSnapshot) -> String {
        match snap.connection_state {
            ConnectionState::Connected => {
                if let Some(ref dev) = snap.device
                    && let Some(obs) = dev.observed_dpi
                {
                    match snap.dpi_sync_state {
                        DpiSyncState::Confirmed => format!("{obs}"),
                        DpiSyncState::UnverifiedAck => format!("{obs}*"),
                        DpiSyncState::Mismatch { .. } | DpiSyncState::Error(_) => format!("{obs}?"),
                        DpiSyncState::Unknown => format!("{obs}"),
                    }
                } else if snap.dpi_sync_state == DpiSyncState::UnverifiedAck {
                    format!("{}*", snap.desired_dpi)
                } else {
                    "--".to_string()
                }
            }
            ConnectionState::Discovering
            | ConnectionState::Connecting
            | ConnectionState::Reconnecting => "...".to_string(),
            ConnectionState::Disconnected => "--".to_string(),
        }
    }

    fn format_tooltip(snap: &EngineSnapshot) -> String {
        match (&snap.connection_state, &snap.device) {
            (ConnectionState::Connected, Some(dev)) => {
                let dpi_part = dev
                    .observed_dpi
                    .map(|d| format!("{d} DPI"))
                    .unwrap_or_else(|| format!("{} DPI (desired)", snap.desired_dpi));
                let bat_part = dev
                    .battery
                    .as_ref()
                    .map(|b| format!(" · {}", b.display_summary()))
                    .unwrap_or_default();
                format!("{} · {dpi_part}{bat_part}", dev.name)
            }
            (ConnectionState::Reconnecting, _) => {
                format!(
                    "MX DPI Manager · Reconnecting (attempt {})",
                    snap.reconnect_attempt
                )
            }
            (ConnectionState::Discovering | ConnectionState::Connecting, _) => {
                "MX DPI Manager · Searching for mouse…".to_string()
            }
            _ => "MX DPI Manager · No mouse connected".to_string(),
        }
    }

    fn build_native_menu(&mut self) -> Result<Menu, String> {
        let menu = Menu::new();
        self.menu_actions.clear();

        let (header_label, subtitle_label) =
            match (&self.snapshot.connection_state, &self.snapshot.device) {
                (ConnectionState::Connected, Some(dev)) => {
                    let bat = dev
                        .battery
                        .as_ref()
                        .map(|b| format!("{} · ", b.display_summary()))
                        .unwrap_or_default();
                    let sync_note = match &self.snapshot.dpi_sync_state {
                        DpiSyncState::Mismatch {
                            requested,
                            observed,
                        } => format!(" · mismatch ({observed} vs {requested})"),
                        DpiSyncState::UnverifiedAck => " · unverified".to_string(),
                        DpiSyncState::Error(e) => format!(" · error: {e}"),
                        _ => String::new(),
                    };
                    (
                        dev.name.clone(),
                        format!("{bat}{}{sync_note}", dev.connection),
                    )
                }
                (ConnectionState::Discovering, _) => (
                    "MX DPI Manager".to_string(),
                    "Scanning for Logitech devices…".to_string(),
                ),
                (ConnectionState::Connecting, _) => {
                    ("MX DPI Manager".to_string(), "Connecting…".to_string())
                }
                (ConnectionState::Reconnecting, _) => (
                    "MX DPI Manager".to_string(),
                    format!(
                        "Reconnecting (attempt {})…",
                        self.snapshot.reconnect_attempt
                    ),
                ),
                _ => (
                    "MX DPI Manager".to_string(),
                    "No supported mouse connected".to_string(),
                ),
            };

        let header = MenuItem::new(header_label, false, None);
        let subtitle = MenuItem::new(subtitle_label, false, None);
        menu.append(&header).map_err(|e| e.to_string())?;
        menu.append(&subtitle).map_err(|e| e.to_string())?;

        if let Some(ref err) = self.snapshot.last_error {
            let err_item = MenuItem::new(format!("Status: {err}"), false, None);
            menu.append(&err_item).map_err(|e| e.to_string())?;
        }
        if let Some(ref err) = self.autostart_error {
            let err_item = MenuItem::new(format!("Autostart: {err}"), false, None);
            menu.append(&err_item).map_err(|e| e.to_string())?;
        }

        menu.append(&PredefinedMenuItem::separator())
            .map_err(|e| e.to_string())?;

        let confirmed_dpi = self.snapshot.device.as_ref().and_then(|d| d.observed_dpi);
        let is_synced = matches!(
            self.snapshot.dpi_sync_state,
            DpiSyncState::Confirmed | DpiSyncState::UnverifiedAck
        );

        for &preset in &self.snapshot.config.presets {
            let checked = is_synced && confirmed_dpi == Some(preset);
            let item = CheckMenuItem::new(format!("{preset} DPI"), true, checked, None);
            self.menu_actions
                .insert(item.id().clone(), MenuAction::SetPreset(preset));
            menu.append(&item).map_err(|e| e.to_string())?;
        }

        if confirmed_dpi != Some(self.snapshot.desired_dpi) {
            let desired_item = MenuItem::new(
                format!("Desired: {} DPI (pending)", self.snapshot.desired_dpi),
                false,
                None,
            );
            menu.append(&desired_item).map_err(|e| e.to_string())?;
        }

        menu.append(&PredefinedMenuItem::separator())
            .map_err(|e| e.to_string())?;

        let chk_cycle = CheckMenuItem::new(
            "Cycle with top button",
            true,
            self.snapshot.config.top_button_cycle,
            None,
        );
        self.menu_actions
            .insert(chk_cycle.id().clone(), MenuAction::ToggleButtonCycle);
        menu.append(&chk_cycle).map_err(|e| e.to_string())?;

        let chk_restore = CheckMenuItem::new(
            "Restore on reconnect",
            true,
            self.snapshot.config.auto_restore,
            None,
        );
        self.menu_actions
            .insert(chk_restore.id().clone(), MenuAction::ToggleAutoRestore);
        menu.append(&chk_restore).map_err(|e| e.to_string())?;

        let chk_autostart =
            CheckMenuItem::new("Launch at login", true, self.autostart.installed, None);
        self.menu_actions
            .insert(chk_autostart.id().clone(), MenuAction::ToggleAutostart);
        menu.append(&chk_autostart).map_err(|e| e.to_string())?;

        menu.append(&PredefinedMenuItem::separator())
            .map_err(|e| e.to_string())?;

        #[cfg(feature = "settings-ui")]
        {
            let item_settings = MenuItem::new("Configure presets…", true, None);
            self.menu_actions
                .insert(item_settings.id().clone(), MenuAction::OpenSettings);
            menu.append(&item_settings).map_err(|e| e.to_string())?;
        }

        let item_reconnect = MenuItem::new("Reconnect device", true, None);
        self.menu_actions
            .insert(item_reconnect.id().clone(), MenuAction::Reconnect);
        menu.append(&item_reconnect).map_err(|e| e.to_string())?;

        menu.append(&PredefinedMenuItem::separator())
            .map_err(|e| e.to_string())?;

        let item_quit = MenuItem::new("Quit MX DPI Manager", true, None);
        self.menu_actions
            .insert(item_quit.id().clone(), MenuAction::Quit);
        menu.append(&item_quit).map_err(|e| e.to_string())?;

        Ok(menu)
    }

    fn refresh_tray_visuals(&mut self) {
        let Ok(menu) = self.build_native_menu() else {
            return;
        };
        let title = Self::format_tray_title(&self.snapshot);
        let tooltip = Self::format_tooltip(&self.snapshot);

        if let Some(ref tray) = self.tray_icon {
            tray.set_menu(Some(Box::new(menu)));
            tray.set_title(Some(&title));
            let _ = tray.set_tooltip(Some(&tooltip));
        }
    }

    fn touch_settings_focus(state_dir: &std::path::Path) {
        let focus_path = state_dir.join("settings.focus");
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let _ = std::fs::write(focus_path, ts.to_string());
    }

    fn spawn_settings_window(&mut self) {
        let state_dir = default_state_dir();
        if let Some(ref mut child) = self.settings_child {
            match child.try_wait() {
                Ok(None) => {
                    Self::touch_settings_focus(&state_dir);
                    return;
                }
                Ok(Some(_)) | Err(_) => self.settings_child = None,
            }
        }

        // Check lock quickly without holding it (child process acquires its own lock).
        if let Ok(test_lock) = SettingsWindowLock::try_acquire(&state_dir) {
            drop(test_lock);
        } else {
            Self::touch_settings_focus(&state_dir);
            return;
        }

        let Ok(exe) = std::env::current_exe() else {
            return;
        };
        let arg = if exe
            .file_stem()
            .is_some_and(|s| s.to_string_lossy().contains("mxdpi-tray"))
        {
            "--settings-window"
        } else {
            "settings-window"
        };

        match ProcessCommand::new(exe).arg(arg).spawn() {
            Ok(child) => {
                self.settings_child = Some(child);
            }
            Err(e) => {
                warn!(error = %e, "failed to launch on-demand settings window");
            }
        }
    }

    fn handle_menu_action(&mut self, action: MenuAction, event_loop: &ActiveEventLoop) {
        match action {
            MenuAction::SetPreset(dpi) => {
                let _ = self.cmd_tx.send(CommandRequest::new(
                    Command::SetDpi { dpi, persist: true },
                    None,
                ));
            }
            MenuAction::ToggleButtonCycle => {
                let next = !self.snapshot.config.top_button_cycle;
                let _ = self
                    .cmd_tx
                    .send(CommandRequest::new(Command::SetButtonCycle(next), None));
            }
            MenuAction::ToggleAutoRestore => {
                let next = !self.snapshot.config.auto_restore;
                let _ = self
                    .cmd_tx
                    .send(CommandRequest::new(Command::SetAutoRestore(next), None));
            }
            MenuAction::ToggleAutostart => {
                match platform::set_tray_autostart(!self.autostart.installed) {
                    Ok(status) => {
                        self.autostart = status;
                        self.autostart_error = None;
                    }
                    Err(error) => {
                        warn!(%error, "failed to update autostart");
                        self.autostart_error = Some(error.to_string());
                    }
                }
                self.refresh_tray_visuals();
            }
            #[cfg(feature = "settings-ui")]
            MenuAction::OpenSettings => {
                self.spawn_settings_window();
            }
            MenuAction::Reconnect => {
                let _ = self
                    .cmd_tx
                    .send(CommandRequest::new(Command::Reconnect, None));
            }
            MenuAction::Quit => {
                self.shutdown_and_exit(event_loop);
            }
        }
    }

    fn shutdown_and_exit(&mut self, event_loop: &ActiveEventLoop) {
        let (reply_tx, reply_rx) = mpsc::channel();
        let _ = self
            .cmd_tx
            .send(CommandRequest::new(Command::Shutdown, Some(reply_tx)));
        let _ = reply_rx.recv_timeout(Duration::from_secs(2));

        if let Some(ipc) = self.ipc_server.take() {
            ipc.stop();
        }
        if let Some(join) = self.worker_join.take() {
            let _ = join.join();
        }
        if let Some(ref mut child) = self.settings_child {
            let _ = child.kill();
            let _ = child.wait();
        }
        self.tray_icon = None;
        event_loop.exit();
    }
}

impl ApplicationHandler<TrayUserEvent> for TrayApplication {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        event_loop.set_control_flow(ControlFlow::Wait);

        if self.tray_icon.is_none() {
            let icon = match build_tray_icon() {
                Ok(i) => i,
                Err(e) => {
                    error!(error = %e, "failed to build tray icon image");
                    self.shutdown_and_exit(event_loop);
                    return;
                }
            };

            let menu = match self.build_native_menu() {
                Ok(m) => m,
                Err(e) => {
                    error!(error = %e, "failed to build tray menu");
                    self.shutdown_and_exit(event_loop);
                    return;
                }
            };

            let title = Self::format_tray_title(&self.snapshot);
            let tooltip = Self::format_tooltip(&self.snapshot);

            let mut builder = TrayIconBuilder::new()
                .with_menu(Box::new(menu))
                .with_tooltip(&tooltip)
                .with_title(&title)
                .with_autosave_name("com.local.mxdpi.tray");

            #[cfg(target_os = "macos")]
            {
                builder = builder.with_icon_templated(icon);
            }
            #[cfg(not(target_os = "macos"))]
            {
                builder = builder.with_icon(icon);
            }

            match builder.build() {
                Ok(tray) => {
                    self.tray_icon = Some(tray);
                    info!("tray icon initialized");
                    if self.open_settings_on_start {
                        self.spawn_settings_window();
                    }
                }
                Err(e) => {
                    eprintln!(
                        "Error: failed to create system tray icon ({e}). On headless Linux or environments without a tray host, run 'mxdpi daemon'."
                    );
                    self.shutdown_and_exit(event_loop);
                }
            }
        }
    }

    fn window_event(
        &mut self,
        _event_loop: &ActiveEventLoop,
        _window_id: WindowId,
        _event: WindowEvent,
    ) {
        // Tray mode creates no winit windows.
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: TrayUserEvent) {
        match event {
            TrayUserEvent::Engine(evt) => match *evt {
                EngineEvent::SnapshotChanged(snap) => {
                    self.snapshot = *snap;
                    self.refresh_tray_visuals();
                }
                EngineEvent::BatteryUpdated(bat) => {
                    if let Some(ref mut dev) = self.snapshot.device {
                        dev.battery = Some(bat);
                    }
                    self.refresh_tray_visuals();
                }
                EngineEvent::DpiChanged { .. } => {}
                EngineEvent::ErrorOccurred(msg) => {
                    self.snapshot.last_error = Some(msg);
                    self.refresh_tray_visuals();
                }
                EngineEvent::ShuttingDown => {
                    self.shutdown_and_exit(event_loop);
                }
            },
            TrayUserEvent::Menu(menu_evt) => {
                if let Some(action) = self.menu_actions.get(menu_evt.id()).cloned() {
                    self.handle_menu_action(action, event_loop);
                }
            }
            TrayUserEvent::OpenSettings => {
                self.spawn_settings_window();
            }
        }
    }
}

/// Start the tray-first application on the current (main) thread.
pub fn run_tray_mode(open_settings_on_start: bool) -> i32 {
    let state_dir = default_state_dir();
    let lock = match InstanceLock::try_acquire(&state_dir) {
        Ok(l) => l,
        Err(InstanceError::AlreadyRunning(_)) => {
            // If already running in tray mode, request opening settings instead of failing silently.
            match send_ipc_request(&state_dir, &IpcRequest::OpenSettings) {
                Ok(IpcResponse::Ok) => return 0,
                Ok(IpcResponse::Error(msg)) => {
                    eprintln!("MX DPI Manager is already running ({msg}).");
                    return 1;
                }
                _ => {
                    eprintln!("MX DPI Manager is already running.");
                    return 1;
                }
            }
        }
        Err(e) => {
            eprintln!("Lock error: {e}");
            return 1;
        }
    };

    let mut builder = EventLoop::<TrayUserEvent>::with_user_event();
    #[cfg(target_os = "macos")]
    {
        use winit::platform::macos::{ActivationPolicy, EventLoopBuilderExtMacOS};
        builder.with_activation_policy(ActivationPolicy::Accessory);
    }

    let event_loop = match builder.build() {
        Ok(el) => el,
        Err(e) => {
            eprintln!(
                "Error initializing GUI event loop ({e}). For headless operation run 'mxdpi daemon'."
            );
            return 1;
        }
    };

    let cfg_store = ConfigStore::open_default();
    let (cmd_tx, cmd_rx) = mpsc::channel();
    let (evt_tx, evt_rx) = mpsc::channel();

    let proxy: EventLoopProxy<TrayUserEvent> = event_loop.create_proxy();

    // Forward menu events to winit event loop
    let menu_proxy = proxy.clone();
    MenuEvent::set_event_handler(Some(Arc::new(move |event| {
        let _ = menu_proxy.send_event(TrayUserEvent::Menu(event));
    })));

    // Open-settings IPC callback
    let settings_proxy = proxy.clone();
    let on_open_settings: OpenSettingsCallback = Arc::new(move || {
        settings_proxy
            .send_event(TrayUserEvent::OpenSettings)
            .map_err(|e| e.to_string())
    });

    let ipc_server = match IpcServer::start(&state_dir, cmd_tx.clone(), Some(on_open_settings)) {
        Ok(srv) => Some(srv),
        Err(e) => {
            warn!(error = %e, "failed to start IPC server in tray mode");
            None
        }
    };

    let worker = HidWorker::new(
        HidapiEnumerator,
        SystemClock,
        cfg_store,
        cmd_rx,
        Some(evt_tx),
        WorkerOptions::default(),
    );
    let initial_snapshot = worker.snapshot().clone();
    let mut worker = worker;

    let worker_join = match thread::Builder::new()
        .name("mxdpi-hid".into())
        .spawn(move || worker.run())
    {
        Ok(j) => Some(j),
        Err(e) => {
            eprintln!("Failed to spawn HID worker thread: {e}");
            return 1;
        }
    };

    // Bridge EngineEvents to notifications + winit EventLoopProxy
    let evt_proxy = proxy.clone();
    let mut show_notifications = initial_snapshot.config.show_notifications;
    let _ = thread::Builder::new()
        .name("mxdpi-events".into())
        .spawn(move || {
            while let Ok(evt) = evt_rx.recv() {
                match &evt {
                    EngineEvent::SnapshotChanged(snap) => {
                        show_notifications = snap.config.show_notifications;
                    }
                    EngineEvent::DpiChanged {
                        dpi,
                        device_name,
                        outcome,
                        notify_user,
                    } if *notify_user && show_notifications && outcome.is_accepted() => {
                        notify::notify_dpi_change(device_name, *dpi);
                    }
                    _ => {}
                }
                let is_shutdown = matches!(evt, EngineEvent::ShuttingDown);
                let _ = evt_proxy.send_event(TrayUserEvent::Engine(Box::new(evt)));
                if is_shutdown {
                    break;
                }
            }
        });

    // Forward Ctrl+C / SIGTERM cleanly to worker shutdown
    let ctrlc_tx = cmd_tx.clone();
    let _ = ctrlc::set_handler(move || {
        let _ = ctrlc_tx.send(CommandRequest::new(Command::Shutdown, None));
    });

    let mut app = TrayApplication {
        snapshot: initial_snapshot,
        autostart: platform::autostart_status(),
        autostart_error: None,
        tray_icon: None,
        menu_actions: HashMap::new(),
        cmd_tx,
        open_settings_on_start,
        settings_child: None,
        ipc_server,
        worker_join,
        _instance_lock: lock,
    };

    if let Err(e) = event_loop.run_app(&mut app) {
        eprintln!("Tray event loop error: {e}");
        return 1;
    }

    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AppConfig;
    use crate::controller::state::DeviceSnapshot;
    use crate::hidpp::device::ConnectionKind;
    use crate::hidpp::features::battery::{BatteryChargeStatus, BatteryInfo};

    #[test]
    fn tray_title_and_tooltip_reflect_sync_and_connection_states() {
        let mut snap = EngineSnapshot {
            connection_state: ConnectionState::Disconnected,
            desired_dpi: 1400,
            dpi_sync_state: DpiSyncState::Unknown,
            device: None,
            config: AppConfig::default(),
            last_error: None,
            reconnect_attempt: 0,
        };
        assert_eq!(TrayApplication::format_tray_title(&snap), "--");
        assert!(TrayApplication::format_tooltip(&snap).contains("No mouse connected"));

        snap.connection_state = ConnectionState::Reconnecting;
        snap.reconnect_attempt = 2;
        assert_eq!(TrayApplication::format_tray_title(&snap), "...");
        assert!(TrayApplication::format_tooltip(&snap).contains("attempt 2"));

        snap.connection_state = ConnectionState::Connected;
        snap.dpi_sync_state = DpiSyncState::Confirmed;
        snap.device = Some(DeviceSnapshot {
            name: "MX Vertical".into(),
            connection: ConnectionKind::Bluetooth,
            device_index: 0xFF,
            product_id: 0xB020,
            transport_path: "bt://mx".into(),
            supports_adjustable_dpi: true,
            observed_dpi: Some(1400),
            default_dpi: Some(1000),
            supported_dpi: None,
            battery: Some(BatteryInfo {
                percentage: Some(85),
                level: None,
                status: BatteryChargeStatus::Discharging,
                external_power: None,
            }),
            diverted_cids: vec![0x00FD],
        });
        assert_eq!(TrayApplication::format_tray_title(&snap), "1400");
        let tip = TrayApplication::format_tooltip(&snap);
        assert!(tip.contains("MX Vertical"));
        assert!(tip.contains("1400 DPI"));
        assert!(tip.contains("85%"));

        snap.dpi_sync_state = DpiSyncState::Mismatch {
            requested: 1800,
            observed: 1400,
        };
        assert_eq!(TrayApplication::format_tray_title(&snap), "1400?");

        snap.device.as_mut().unwrap().observed_dpi = None;
        snap.dpi_sync_state = DpiSyncState::Error("read failed".into());
        assert_eq!(TrayApplication::format_tray_title(&snap), "--");
    }
}
