//! Platform integrations: autostart adapters, legacy service detection, and notifications.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use thiserror::Error;

pub mod linux;
pub mod macos;
pub mod notify;
pub mod windows;

#[derive(Debug, Error)]
pub enum PlatformError {
    #[error("platform I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("autostart command failed: {0}")]
    Command(String),

    #[error("unsupported platform operation: {0}")]
    Unsupported(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AutostartStatus {
    pub adapter_name: String,
    pub installed: bool,
    pub running: bool,
    pub entry_path: Option<PathBuf>,
    pub legacy_entries: Vec<String>,
}

/// Install user-scoped autostart entry for the current platform.
pub fn install_autostart(
    headless: bool,
    migrate_legacy: bool,
) -> Result<AutostartStatus, PlatformError> {
    let exe = std::env::current_exe()?;
    let headless = headless || !cfg!(feature = "tray");
    #[cfg(target_os = "macos")]
    {
        macos::install_autostart(&exe, headless, migrate_legacy)
    }
    #[cfg(target_os = "linux")]
    {
        linux::install_autostart(&exe, headless, migrate_legacy)
    }
    #[cfg(target_os = "windows")]
    {
        windows::install_autostart(&exe, headless, migrate_legacy)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        let _ = (exe, headless, migrate_legacy);
        Err(PlatformError::Unsupported(
            "autostart not implemented on this OS".into(),
        ))
    }
}

/// Apply the tray's launch-at-login preference.
pub fn set_tray_autostart(enabled: bool) -> Result<AutostartStatus, PlatformError> {
    if enabled {
        return install_autostart(false, false);
    }
    #[cfg(target_os = "macos")]
    macos::remove_autostart_plist(&crate::config::user_home_dir())?;
    #[cfg(not(target_os = "macos"))]
    uninstall_autostart(false)?;
    Ok(autostart_status())
}

/// Uninstall user-scoped autostart entry for the current platform.
pub fn uninstall_autostart(include_legacy: bool) -> Result<Vec<String>, PlatformError> {
    #[cfg(target_os = "macos")]
    {
        macos::uninstall_autostart(include_legacy)
    }
    #[cfg(target_os = "linux")]
    {
        linux::uninstall_autostart(include_legacy)
    }
    #[cfg(target_os = "windows")]
    {
        windows::uninstall_autostart(include_legacy)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        let _ = include_legacy;
        Err(PlatformError::Unsupported(
            "autostart not implemented on this OS".into(),
        ))
    }
}

/// Query current autostart state and detect any legacy Python startup entries.
pub fn autostart_status() -> AutostartStatus {
    #[cfg(target_os = "macos")]
    {
        macos::autostart_status()
    }
    #[cfg(target_os = "linux")]
    {
        linux::autostart_status()
    }
    #[cfg(target_os = "windows")]
    {
        windows::autostart_status()
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        AutostartStatus {
            adapter_name: "Unsupported".into(),
            installed: false,
            running: false,
            entry_path: None,
            legacy_entries: Vec::new(),
        }
    }
}
