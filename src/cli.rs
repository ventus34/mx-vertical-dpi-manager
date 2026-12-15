//! Command-line interface parsing and execution for `mxdpi`.

use std::process::ExitCode;
use std::sync::mpsc;

use clap::{Parser, Subcommand};
use serde::Serialize;

use crate::config::{
    ConfigStore, default_config_path, default_state_dir, parse_presets_csv, validate_dpi,
};
use crate::controller::commands::{Command, CommandRequest};
use crate::controller::state::EngineSnapshot;
use crate::controller::worker::{HidWorker, WorkerOptions};
use crate::hidpp::discovery::{HidapiEnumerator, TransportPool, discover_devices};
use crate::hidpp::features::dpi::SetDpiOutcome;
use crate::hidpp::transport::{SystemClock, TransportId};
use crate::instance::{InstanceError, InstanceLock, is_engine_locked};
use crate::ipc::{IpcError, IpcRequest, IpcResponse, IpcServer, send_ipc_request};
use crate::platform::{self, AutostartStatus};

#[derive(Debug, Parser)]
#[command(
    name = "mxdpi",
    version,
    about = "Lightweight tray-first DPI manager and daemon for Logitech MX series mice"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<SubCommand>,
}

#[derive(Debug, Subcommand)]
pub enum SubCommand {
    /// Show connected Logitech device status and DPI info
    Status {
        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
    },

    /// Set mouse DPI directly (or via running tray/daemon engine)
    Set {
        /// Target DPI value (e.g. 1000, 1400, 1800)
        dpi: u16,
        /// Apply without saving current_dpi to config.json
        #[arg(long)]
        no_persist: bool,
    },

    /// Run headless background daemon to maintain DPI and handle top-button cycling
    Daemon {
        /// Target DPI value (persisted to config if provided)
        #[arg(long)]
        dpi: Option<u16>,
        /// Comma-separated presets (e.g. 1000,1400,1800,2400)
        #[arg(long)]
        presets: Option<String>,
        /// Disable top button preset cycling
        #[arg(long)]
        no_button: bool,
        /// Reconciliation check interval in seconds (default: from config)
        #[arg(long)]
        interval: Option<u64>,
    },

    /// Launch tray-first menu bar / notification area mode
    Tray,

    /// Open the optional settings window (starting tray mode if not running)
    #[command(alias = "settings")]
    Gui,

    /// Internal: launch only the on-demand settings window connected to the running engine
    #[command(name = "settings-window", hide = true)]
    SettingsWindow,

    /// Trigger immediate device reconnect on a running engine
    Reconnect,

    /// Install user-scoped autostart entry
    Install {
        /// Install headless daemon autostart instead of tray mode
        #[arg(long)]
        headless: bool,
        /// Save the DPI to use on the next engine start
        #[arg(long)]
        dpi: Option<u16>,
        /// Remove legacy Python startup entries during installation
        #[arg(long)]
        migrate_legacy: bool,
    },

    /// Uninstall user-scoped autostart entry
    Uninstall {
        /// Also remove legacy Python startup entries
        #[arg(long)]
        include_legacy: bool,
    },

    /// Print local diagnostics (config, locks, autostart, HID interfaces, engine state)
    Diagnostics {
        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
    },
}

pub fn run_cli() -> ExitCode {
    let cli = Cli::parse();
    let code = match cli.command {
        None | Some(SubCommand::Tray) => run_tray_command(false),
        Some(SubCommand::Gui) => run_gui_command(),
        Some(SubCommand::SettingsWindow) => run_settings_window_command(),
        Some(SubCommand::Status { json }) => run_status(json),
        Some(SubCommand::Set { dpi, no_persist }) => run_set(dpi, !no_persist),
        Some(SubCommand::Daemon {
            dpi,
            presets,
            no_button,
            interval,
        }) => run_daemon(dpi, presets, no_button, interval),
        Some(SubCommand::Reconnect) => run_reconnect(),
        Some(SubCommand::Install {
            headless,
            dpi,
            migrate_legacy,
        }) => run_install(headless, dpi, migrate_legacy),
        Some(SubCommand::Uninstall { include_legacy }) => run_uninstall(include_legacy),
        Some(SubCommand::Diagnostics { json }) => run_diagnostics(json),
    };
    ExitCode::from(code)
}

pub fn run_tray_command(open_settings_on_start: bool) -> u8 {
    #[cfg(feature = "tray")]
    {
        let code = crate::ui::tray::run_tray_mode(open_settings_on_start);
        u8::try_from(code.clamp(0, 255)).unwrap_or(1)
    }
    #[cfg(not(feature = "tray"))]
    {
        let _ = open_settings_on_start;
        eprintln!(
            "Error: this binary was built without the 'tray' feature (headless build). Run 'mxdpi daemon' instead."
        );
        1
    }
}

fn run_gui_command() -> u8 {
    let state_dir = default_state_dir();
    match send_ipc_request(&state_dir, &IpcRequest::OpenSettings) {
        Ok(IpcResponse::Ok) => 0,
        Ok(IpcResponse::Error(_)) => {
            // Engine is running headless; launch settings-window directly if compiled with settings-ui
            run_settings_window_command()
        }
        Ok(_) => 0,
        Err(IpcError::NotRunning) => run_tray_command(true),
        Err(e) => {
            eprintln!("IPC error: {e}");
            1
        }
    }
}

fn run_settings_window_command() -> u8 {
    #[cfg(feature = "settings-ui")]
    {
        let code = crate::ui::settings::run_settings_window();
        u8::try_from(code.clamp(0, 255)).unwrap_or(1)
    }
    #[cfg(not(feature = "settings-ui"))]
    {
        eprintln!("Error: this binary was built without the 'settings-ui' feature.");
        1
    }
}

fn print_snapshot_human(snap: &EngineSnapshot) {
    println!("Engine state  : {:?}", snap.connection_state);
    println!("Desired DPI   : {} DPI", snap.desired_dpi);
    println!("Sync status   : {:?}", snap.dpi_sync_state);
    if let Some(ref dev) = snap.device {
        println!();
        println!("[1] {}", dev.name);
        println!(
            "    Connection  : {} (Device Index: 0x{:02X})",
            dev.connection, dev.device_index
        );
        if let Some(ref bat) = dev.battery {
            println!("    Battery     : {}", bat.display_summary());
        }
        if let Some(obs) = dev.observed_dpi {
            println!("    Current DPI : {obs} DPI");
        }
        if let Some(def) = dev.default_dpi {
            println!("    Default DPI : {def} DPI");
        }
        if let Some(ref caps) = dev.supported_dpi
            && let (Some(min), Some(max)) = (caps.min(), caps.max())
        {
            println!(
                "    Supported   : {min} - {max} DPI (step {})",
                caps.step_hint()
            );
        }
    } else {
        println!("\n[!] No active Logitech DPI device connected.");
    }
    if let Some(ref err) = snap.last_error {
        println!("Last error    : {err}");
    }
}

fn run_status(json: bool) -> u8 {
    let state_dir = default_state_dir();
    match send_ipc_request(&state_dir, &IpcRequest::Status) {
        Ok(IpcResponse::Snapshot(snap)) => {
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&*snap).unwrap_or_default()
                );
            } else {
                print_snapshot_human(&snap);
            }
            return if snap.device.is_some() { 0 } else { 1 };
        }
        Ok(IpcResponse::Error(msg)) => {
            eprintln!("Error querying engine: {msg}");
            return 1;
        }
        Ok(_) => return 1,
        Err(IpcError::NotRunning) => {}
        Err(e) => {
            eprintln!("IPC error: {e}");
            return 1;
        }
    }

    // One-shot direct probe protected by InstanceLock
    let _lock = match InstanceLock::try_acquire(&state_dir) {
        Ok(l) => l,
        Err(InstanceError::AlreadyRunning(_)) => {
            eprintln!("Another engine instance is starting; retry 'mxdpi status'.");
            return 1;
        }
        Err(e) => {
            eprintln!("Lock error: {e}");
            return 1;
        }
    };

    let cfg_store = ConfigStore::open_default();
    let mut pool = TransportPool::with_clock(SystemClock);
    let enumerator = HidapiEnumerator;
    let devices = match discover_devices(&mut pool, &enumerator) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("HID enumeration failed: {e}");
            return 1;
        }
    };

    if json {
        #[derive(Serialize)]
        struct OneShotStatus {
            desired_dpi: u16,
            devices: Vec<OneShotDev>,
        }
        #[derive(Serialize)]
        struct OneShotDev {
            name: String,
            connection: String,
            device_index: u8,
            supports_adjustable_dpi: bool,
            current_dpi: Option<u16>,
            default_dpi: Option<u16>,
            battery: Option<crate::hidpp::features::battery::BatteryInfo>,
        }
        let mut out = Vec::new();
        for mut dev in devices {
            if let Some(disp) = pool.get_mut(&dev.transport_id) {
                let bat = dev.get_battery(disp).ok().flatten();
                let dpi = dev.get_dpi(disp).ok().flatten();
                out.push(OneShotDev {
                    name: dev.name,
                    connection: dev.connection_kind.to_string(),
                    device_index: dev.device_index,
                    supports_adjustable_dpi: dev.supports_adjustable_dpi,
                    current_dpi: dpi.map(|r| r.current),
                    default_dpi: dpi.map(|r| r.default),
                    battery: bat,
                });
            }
        }
        let payload = OneShotStatus {
            desired_dpi: cfg_store.get().current_dpi,
            devices: out,
        };
        println!(
            "{}",
            serde_json::to_string_pretty(&payload).unwrap_or_default()
        );
        return if payload.devices.is_empty() { 1 } else { 0 };
    }

    println!("Scanning for Logitech HID++ devices...");
    if devices.is_empty() {
        println!("\n[!] No active Logitech HID++ devices found.");
        println!("Tips:");
        println!("  1. Ensure your mouse is powered on and connected.");
        println!("  2. Quit Logi Options / Logi Options+ so it does not contend for HID++.");
        #[cfg(target_os = "macos")]
        println!("  3. On macOS, check System Settings -> Privacy & Security -> Input Monitoring.");
        #[cfg(target_os = "linux")]
        println!("  3. On Linux, check udev permissions for /dev/hidraw*.");
        return 1;
    }

    println!("\nFound {} device(s):\n", devices.len());
    for (i, mut dev) in devices.into_iter().enumerate() {
        println!("[{}] {}", i + 1, dev.name);
        println!(
            "    Connection  : {} (Device Index: 0x{:02X})",
            dev.connection_kind, dev.device_index
        );
        if let Some(disp) = pool.get_mut(&dev.transport_id) {
            if let Ok(Some(bat)) = dev.get_battery(disp) {
                println!("    Battery     : {}", bat.display_summary());
            }
            if let Ok(Some(dpi)) = dev.get_dpi(disp) {
                println!("    Current DPI : {} DPI", dpi.current);
                println!("    Default DPI : {} DPI", dpi.default);
                if let Some(ref caps) = dev.dpi_capabilities
                    && let (Some(min), Some(max)) = (caps.min(), caps.max())
                {
                    println!(
                        "    Supported   : {min} - {max} DPI (step {})",
                        caps.step_hint()
                    );
                }
            } else {
                println!("    DPI Control : Not supported on this device");
            }
        }
        println!();
    }

    0
}

fn run_set(dpi: u16, persist: bool) -> u8 {
    if let Err(e) = validate_dpi(dpi) {
        eprintln!("Error: {e}");
        return 2;
    }

    let state_dir = default_state_dir();
    match send_ipc_request(&state_dir, &IpcRequest::SetDpi { dpi, persist }) {
        Ok(IpcResponse::DpiApplied { outcome, .. }) => match outcome {
            SetDpiOutcome::Confirmed { dpi } => {
                println!("[OK] Set DPI to {dpi}");
                return 0;
            }
            SetDpiOutcome::UnverifiedAck => {
                println!("[OK] Sent DPI {dpi} (device ACKed, read-back unverified)");
                return 0;
            }
            SetDpiOutcome::Mismatch {
                requested,
                observed,
            } => {
                eprintln!("[!] Requested {requested} DPI, but device reported {observed} DPI");
                return 1;
            }
        },
        Ok(IpcResponse::DpiDeferred(_)) => {
            println!("[OK] Queued {dpi} DPI for when a mouse connects.");
            return 0;
        }
        Ok(IpcResponse::Error(msg)) => {
            eprintln!("[X] {msg}");
            return 1;
        }
        Ok(_) => return 1,
        Err(IpcError::NotRunning) => {}
        Err(e) => {
            eprintln!("IPC error: {e}");
            return 1;
        }
    }

    let _lock = match InstanceLock::try_acquire(&state_dir) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("Lock error: {e}");
            return 1;
        }
    };

    let mut cfg_store = ConfigStore::open_default();
    let mut pool = TransportPool::with_clock(SystemClock);
    let enumerator = HidapiEnumerator;
    let devices = match discover_devices(&mut pool, &enumerator) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("HID discovery failed: {e}");
            return 1;
        }
    };

    let Some(mut dev) = devices.into_iter().find(|d| d.supports_adjustable_dpi) else {
        eprintln!("Error: No Logitech devices supporting Adjustable DPI were found.");
        return 1;
    };

    if let Err(error) = dev.check_dpi_support(dpi) {
        eprintln!("Error: {error}");
        return 2;
    }

    let Some(disp) = pool.get_mut(&dev.transport_id) else {
        eprintln!("Error: missing HID transport.");
        return 1;
    };

    println!("Setting DPI to {dpi} on '{}'...", dev.name);
    match dev.set_dpi(disp, dpi) {
        Ok(outcome @ (SetDpiOutcome::Confirmed { .. } | SetDpiOutcome::UnverifiedAck)) => {
            if persist && let Err(error) = cfg_store.set_current_dpi(dpi, true) {
                eprintln!("Device accepted {dpi} DPI. Saving the configuration failed. {error}");
                return 1;
            }
            if let SetDpiOutcome::Confirmed { dpi } = outcome {
                println!("[OK] Confirmed DPI set to {dpi}");
            } else {
                println!("[OK] Sent DPI {dpi} (read-back unverified)");
            }
            0
        }
        Ok(SetDpiOutcome::Mismatch {
            requested,
            observed,
        }) => {
            eprintln!("[X] Device reported {observed} DPI after requesting {requested} DPI");
            1
        }
        Err(e) => {
            eprintln!("[X] Failed to set DPI: {e}");
            1
        }
    }
}

fn run_daemon(
    dpi: Option<u16>,
    presets_csv: Option<String>,
    no_button: bool,
    interval: Option<u64>,
) -> u8 {
    if let Some(d) = dpi
        && let Err(e) = validate_dpi(d)
    {
        eprintln!("Error: {e}");
        return 2;
    }

    let parsed_presets = match presets_csv {
        Some(ref s) => match parse_presets_csv(s) {
            Ok(p) => Some(p),
            Err(e) => {
                eprintln!("Error: {e}");
                return 2;
            }
        },
        None => None,
    };

    let state_dir = default_state_dir();
    let _lock = match InstanceLock::try_acquire(&state_dir) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("Error: {e}");
            return 1;
        }
    };

    let cfg_store = ConfigStore::open_default();
    if let Some(warn_msg) = cfg_store.load_warning() {
        eprintln!("Warning: {warn_msg}");
    }

    let options = WorkerOptions {
        override_dpi: dpi,
        override_presets: parsed_presets,
        override_button_cycle: if no_button { Some(false) } else { None },
        override_interval_secs: interval,
        ..WorkerOptions::default()
    };

    let (cmd_tx, cmd_rx) = mpsc::channel();
    let ipc = match IpcServer::start(&state_dir, cmd_tx.clone(), None) {
        Ok(server) => Some(server),
        Err(e) => {
            eprintln!("Warning: failed to start local IPC server: {e}");
            None
        }
    };

    let ctrlc_tx = cmd_tx.clone();
    let _ = ctrlc::set_handler(move || {
        let _ = ctrlc_tx.send(CommandRequest::new(Command::Shutdown, None));
    });

    let mut worker = HidWorker::new(
        HidapiEnumerator,
        SystemClock,
        cfg_store,
        cmd_rx,
        None,
        options,
    );

    println!("[*] Starting MX DPI Manager headless daemon...");
    println!("[*] Desired DPI   : {}", worker.snapshot().desired_dpi);
    println!("[*] Presets       : {:?}", worker.active_config().presets);
    println!(
        "[*] Button Cycle  : {}",
        if worker.active_config().top_button_cycle {
            "Enabled"
        } else {
            "Disabled"
        }
    );

    worker.run();
    drop(ipc);
    println!("[*] Daemon stopped cleanly.");
    0
}

fn run_reconnect() -> u8 {
    let state_dir = default_state_dir();
    match send_ipc_request(&state_dir, &IpcRequest::Reconnect) {
        Ok(IpcResponse::Snapshot(snap)) => {
            println!("Reconnect completed: {:?}", snap.connection_state);
            if let Some(ref dev) = snap.device {
                println!("Connected device: {}", dev.name);
                0
            } else {
                println!("No supported DPI device connected yet.");
                1
            }
        }
        Ok(IpcResponse::Error(msg)) => {
            eprintln!("Reconnect error: {msg}");
            1
        }
        Ok(_) => 0,
        Err(e) => {
            eprintln!("Error: {e}");
            1
        }
    }
}

fn run_install(headless: bool, dpi: Option<u16>, migrate_legacy: bool) -> u8 {
    if let Some(dpi) = dpi
        && let Err(error) = validate_dpi(dpi)
    {
        eprintln!("Error: {error}");
        return 2;
    }

    let headless = headless || !cfg!(feature = "tray");
    match platform::install_autostart(headless, migrate_legacy) {
        Ok(status) => {
            println!("[OK] Installed autostart ({})", status.adapter_name);
            if let Some(path) = status.entry_path {
                println!("     Path: {}", path.display());
            }
            if !status.legacy_entries.is_empty() {
                println!(
                    "[!] Detected legacy Python startup entry: {}",
                    status.legacy_entries.join(", ")
                );
                println!(
                    "    Re-run with '--migrate-legacy' or run 'mxdpi uninstall --include-legacy' to avoid duplicate daemons."
                );
            }
            if let Some(dpi) = dpi
                && let Err(error) = save_startup_dpi(dpi)
            {
                eprintln!("Autostart was installed. Could not save startup DPI. {error}");
                return 1;
            }
            #[cfg(target_os = "macos")]
            if headless
                && !status.running
                && !is_engine_locked(&default_state_dir())
                && let Err(error) = platform::macos::start_installed_agent()
            {
                eprintln!(
                    "Autostart was installed for the next login. Could not start the daemon now. {error}"
                );
            }
            0
        }
        Err(e) => {
            eprintln!("Error installing autostart: {e}");
            1
        }
    }
}

fn save_startup_dpi(dpi: u16) -> Result<(), String> {
    let state_dir = default_state_dir();
    match InstanceLock::try_acquire(&state_dir) {
        Ok(_lock) => ConfigStore::open_default()
            .set_current_dpi(dpi, true)
            .map_err(|e| e.to_string()),
        Err(InstanceError::AlreadyRunning(_)) => {
            match send_ipc_request(&state_dir, &IpcRequest::SaveStartupDpi(dpi)) {
                Ok(IpcResponse::Snapshot(_)) => Ok(()),
                Ok(IpcResponse::Error(error)) => Err(error),
                Ok(_) => Err("unexpected response while saving startup DPI".into()),
                Err(error) => Err(format!("Cannot save through the running engine. {error}")),
            }
        }
        Err(error) => Err(error.to_string()),
    }
}

fn run_uninstall(include_legacy: bool) -> u8 {
    match platform::uninstall_autostart(include_legacy) {
        Ok(removed) => {
            if removed.is_empty() {
                println!("No autostart entries removed.");
            } else {
                for item in removed {
                    println!("[OK] Removed {item}");
                }
            }
            0
        }
        Err(e) => {
            eprintln!("Error uninstalling autostart: {e}");
            1
        }
    }
}

fn run_diagnostics(json: bool) -> u8 {
    #[derive(Serialize)]
    struct DiagnosticsReport {
        os: &'static str,
        arch: &'static str,
        version: &'static str,
        config_path: String,
        config_status: String,
        config_warning: Option<String>,
        state_dir: String,
        engine_locked: bool,
        autostart: AutostartStatus,
        engine_snapshot: Option<EngineSnapshot>,
        hid_interfaces: Vec<HidInterfaceDiag>,
        hid_enumeration_error: Option<String>,
    }

    #[derive(Serialize)]
    struct HidInterfaceDiag {
        product_id: String,
        usage_page: String,
        usage: String,
        interface_number: i32,
        product_string: Option<String>,
        path: String,
    }

    impl From<TransportId> for HidInterfaceDiag {
        fn from(id: TransportId) -> Self {
            Self {
                product_id: format!("0x{:04X}", id.product_id),
                usage_page: format!("0x{:04X}", id.usage_page),
                usage: format!("0x{:04X}", id.usage),
                interface_number: id.interface_number,
                product_string: id.product_string,
                path: id.path,
            }
        }
    }

    let state_dir = default_state_dir();
    let cfg_path = default_config_path();
    let cfg_store = ConfigStore::open_at(cfg_path.clone());
    let engine_locked = is_engine_locked(&state_dir);
    let autostart = platform::autostart_status();
    let engine_snapshot = match send_ipc_request(&state_dir, &IpcRequest::Status) {
        Ok(IpcResponse::Snapshot(snap)) => Some(*snap),
        _ => None,
    };

    let (hid_interfaces, hid_enumeration_error) = match HidapiEnumerator::list_logitech_interfaces()
    {
        Ok(list) => (list.into_iter().map(HidInterfaceDiag::from).collect(), None),
        Err(e) => (Vec::new(), Some(e.to_string())),
    };

    let report = DiagnosticsReport {
        os: std::env::consts::OS,
        arch: std::env::consts::ARCH,
        version: env!("CARGO_PKG_VERSION"),
        config_path: cfg_path.display().to_string(),
        config_status: format!("{:?}", cfg_store.load_status()),
        config_warning: cfg_store.load_warning().map(str::to_string),
        state_dir: state_dir.display().to_string(),
        engine_locked,
        autostart,
        engine_snapshot,
        hid_interfaces,
        hid_enumeration_error,
    };

    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&report).unwrap_or_default()
        );
    } else {
        println!(
            "MX DPI Manager v{} ({}/{})",
            report.version, report.os, report.arch
        );
        println!(
            "Config path    : {} ({})",
            report.config_path, report.config_status
        );
        if let Some(ref w) = report.config_warning {
            println!("Config warning : {w}");
        }
        println!("State dir      : {}", report.state_dir);
        println!("Engine running : {}", report.engine_locked);
        println!(
            "Autostart      : {} (installed={}, running={})",
            report.autostart.adapter_name, report.autostart.installed, report.autostart.running
        );
        if !report.autostart.legacy_entries.is_empty() {
            println!(
                "Legacy entries : {}",
                report.autostart.legacy_entries.join(", ")
            );
        }
        if let Some(ref snap) = report.engine_snapshot {
            println!(
                "Engine state   : {:?}, desired={} DPI, sync={:?}",
                snap.connection_state, snap.desired_dpi, snap.dpi_sync_state
            );
        }
        println!(
            "Logitech HID++ candidate interfaces ({}):",
            report.hid_interfaces.len()
        );
        for iface in &report.hid_interfaces {
            println!(
                "  - PID={} usage_page={} iface={} name={:?}",
                iface.product_id, iface.usage_page, iface.interface_number, iface.product_string
            );
        }
        if let Some(ref err) = report.hid_enumeration_error {
            println!("HID enum error : {err}");
        }
    }

    0
}
