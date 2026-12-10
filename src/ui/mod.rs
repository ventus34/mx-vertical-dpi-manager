//! User interface modules (tray/menu-bar and on-demand settings window).

#[cfg(feature = "tray")]
pub mod tray {
    pub fn run_tray_mode(_open_settings_on_start: bool) -> i32 {
        eprintln!("Tray UI not yet initialized.");
        1
    }
}

#[cfg(feature = "settings-ui")]
pub mod settings {
    pub fn run_settings_window() -> i32 {
        eprintln!("Settings UI not yet initialized.");
        1
    }
}
