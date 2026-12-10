//! Windows HKCU Run registry autostart and legacy (`MX_DPI_Daemon`) detection/migration.

use std::path::Path;

use crate::platform::{AutostartStatus, PlatformError};

pub const WINDOWS_RUN_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
pub const WINDOWS_VALUE_NAME: &str = "MX_DPI_Manager";
pub const WINDOWS_LEGACY_VALUE_NAME: &str = "MX_DPI_Daemon";

/// Format the user Run registry command for Windows startup.
pub fn format_windows_run_command(exe_path: &Path, headless: bool) -> String {
    if headless {
        format!("\"{}\" daemon", exe_path.to_string_lossy())
    } else {
        let tray_sibling = exe_path.with_file_name("mxdpi-tray.exe");
        if tray_sibling.exists() {
            format!("\"{}\"", tray_sibling.to_string_lossy())
        } else {
            format!("\"{}\" tray", exe_path.to_string_lossy())
        }
    }
}

pub fn is_legacy_windows_command(cmd: &str) -> bool {
    let lower = cmd.to_ascii_lowercase();
    lower.contains("python") || lower.contains("mx_dpi.py")
}

#[cfg(target_os = "windows")]
pub fn autostart_status() -> AutostartStatus {
    use winreg::RegKey;
    use winreg::enums::*;

    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let mut installed = false;
    let mut legacy_entries = Vec::new();

    if let Ok(run_key) = hkcu.open_subkey_with_flags(WINDOWS_RUN_SUBKEY, KEY_READ) {
        if run_key.get_value::<String, _>(WINDOWS_VALUE_NAME).is_ok() {
            installed = true;
        }
        if let Ok(legacy_val) = run_key.get_value::<String, _>(WINDOWS_LEGACY_VALUE_NAME) {
            legacy_entries.push(format!(
                "HKCU\\{WINDOWS_RUN_SUBKEY}\\{WINDOWS_LEGACY_VALUE_NAME} ({legacy_val})"
            ));
        }
    }

    AutostartStatus {
        adapter_name: "Windows HKCU Run".into(),
        installed,
        running: false,
        entry_path: None,
        legacy_entries,
    }
}

#[cfg(not(target_os = "windows"))]
pub fn autostart_status() -> AutostartStatus {
    AutostartStatus {
        adapter_name: "Windows HKCU Run".into(),
        installed: false,
        running: false,
        entry_path: None,
        legacy_entries: Vec::new(),
    }
}

#[cfg(target_os = "windows")]
pub fn install_autostart(
    exe_path: &Path,
    headless: bool,
    migrate_legacy: bool,
) -> Result<AutostartStatus, PlatformError> {
    use winreg::RegKey;
    use winreg::enums::*;

    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let (run_key, _) = hkcu.create_subkey(WINDOWS_RUN_SUBKEY)?;
    if migrate_legacy {
        let _ = run_key.delete_value(WINDOWS_LEGACY_VALUE_NAME);
    }
    let cmd = format_windows_run_command(exe_path, headless);
    run_key.set_value(WINDOWS_VALUE_NAME, &cmd)?;
    Ok(autostart_status())
}

#[cfg(not(target_os = "windows"))]
pub fn install_autostart(
    _exe_path: &Path,
    _headless: bool,
    _migrate_legacy: bool,
) -> Result<AutostartStatus, PlatformError> {
    Err(PlatformError::Unsupported(
        "Windows registry autostart is only supported on Windows".into(),
    ))
}

#[cfg(target_os = "windows")]
pub fn uninstall_autostart(include_legacy: bool) -> Result<Vec<String>, PlatformError> {
    use winreg::RegKey;
    use winreg::enums::*;

    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let mut removed = Vec::new();
    if let Ok(run_key) = hkcu.open_subkey_with_flags(WINDOWS_RUN_SUBKEY, KEY_SET_VALUE) {
        if run_key.delete_value(WINDOWS_VALUE_NAME).is_ok() {
            removed.push(format!("HKCU\\{WINDOWS_RUN_SUBKEY}\\{WINDOWS_VALUE_NAME}"));
        }
        if include_legacy && run_key.delete_value(WINDOWS_LEGACY_VALUE_NAME).is_ok() {
            removed.push(format!(
                "HKCU\\{WINDOWS_RUN_SUBKEY}\\{WINDOWS_LEGACY_VALUE_NAME}"
            ));
        }
    }
    Ok(removed)
}

#[cfg(not(target_os = "windows"))]
pub fn uninstall_autostart(_include_legacy: bool) -> Result<Vec<String>, PlatformError> {
    Err(PlatformError::Unsupported(
        "Windows registry autostart is only supported on Windows".into(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_run_command_and_legacy_detection() {
        let exe = Path::new(r"C:\Program Files\MX DPI Manager\mxdpi.exe");
        assert_eq!(
            format_windows_run_command(exe, true),
            r#""C:\Program Files\MX DPI Manager\mxdpi.exe" daemon"#
        );
        assert_eq!(
            format_windows_run_command(exe, false),
            r#""C:\Program Files\MX DPI Manager\mxdpi.exe" tray"#
        );
        assert!(is_legacy_windows_command(
            r#""C:\Python312\pythonw.exe" "C:\mx\mx_dpi.py" daemon"#
        ));
        assert!(!is_legacy_windows_command(
            r#""C:\Program Files\MX DPI Manager\mxdpi-tray.exe""#
        ));
    }
}
