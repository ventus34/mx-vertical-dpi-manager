//! Dedicated GUI/tray entrypoint (hides console window on Windows).
#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

use std::process::ExitCode;

use tracing_subscriber::EnvFilter;

fn main() -> ExitCode {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .try_init();

    let args: Vec<String> = std::env::args().collect();
    if args
        .iter()
        .any(|a| a == "--settings-window" || a == "settings-window")
    {
        #[cfg(feature = "settings-ui")]
        {
            let code = mx_dpi_manager::ui::settings::run_settings_window();
            return ExitCode::from(u8::try_from(code.clamp(0, 255)).unwrap_or(1));
        }
        #[cfg(not(feature = "settings-ui"))]
        {
            eprintln!("Built without settings-ui feature.");
            return ExitCode::from(1);
        }
    }

    let open_settings = args.iter().any(|a| a == "--settings");
    let code = mx_dpi_manager::ui::tray::run_tray_mode(open_settings);
    ExitCode::from(u8::try_from(code.clamp(0, 255)).unwrap_or(1))
}
