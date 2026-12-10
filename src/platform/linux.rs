//! Linux autostart (`~/.config/autostart/mxdpi.desktop` for tray, `~/.config/systemd/user/mxdpi.service` for headless).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::config::user_home_dir;
use crate::platform::{AutostartStatus, PlatformError};

pub const LINUX_SYSTEMD_UNIT: &str = "mxdpi.service";
pub const LINUX_DESKTOP_FILE: &str = "mxdpi.desktop";

pub fn systemd_unit_path_for(home: &Path) -> PathBuf {
    home.join(".config")
        .join("systemd")
        .join("user")
        .join(LINUX_SYSTEMD_UNIT)
}

pub fn desktop_autostart_path_for(home: &Path) -> PathBuf {
    home.join(".config")
        .join("autostart")
        .join(LINUX_DESKTOP_FILE)
}

pub fn render_systemd_unit(exe_path: &Path) -> String {
    let exe = exe_path.to_string_lossy();
    format!(
        "[Unit]
Description=MX DPI Manager (Headless HID++ Daemon)
After=default.target

[Service]
ExecStart=\"{exe}\" daemon
Restart=on-failure
RestartSec=5

[Install]
WantedBy=default.target
"
    )
}

pub fn render_desktop_entry(exe_path: &Path) -> String {
    let exe = exe_path.to_string_lossy();
    format!(
        "[Desktop Entry]
Type=Application
Name=MX DPI Manager
Comment=Lightweight DPI manager for Logitech MX mice
Exec=\"{exe}\" tray
Terminal=false
X-GNOME-Autostart-enabled=true
"
    )
}

pub fn is_legacy_python_systemd(contents: &str) -> bool {
    contents.contains("mx_dpi.py") || contents.contains("python")
}

pub fn autostart_status() -> AutostartStatus {
    let home = user_home_dir();
    let unit = systemd_unit_path_for(&home);
    let desktop = desktop_autostart_path_for(&home);

    let mut legacy_entries = Vec::new();
    if unit.exists()
        && let Ok(contents) = fs::read_to_string(&unit)
        && is_legacy_python_systemd(&contents)
    {
        legacy_entries.push(format!("{} (legacy Python unit)", unit.display()));
    }

    let unit_installed = unit.exists() && legacy_entries.is_empty();
    let desktop_installed = desktop.exists();
    let installed = unit_installed || desktop_installed;

    let running = if unit_installed {
        Command::new("systemctl")
            .args(["--user", "is-active", LINUX_SYSTEMD_UNIT])
            .output()
            .ok()
            .is_some_and(|o| String::from_utf8_lossy(&o.stdout).trim() == "active")
    } else {
        false
    };

    let entry_path = if desktop_installed {
        Some(desktop)
    } else {
        Some(unit)
    };

    AutostartStatus {
        adapter_name: if desktop_installed {
            "XDG Desktop Autostart".into()
        } else {
            "systemd --user".into()
        },
        installed,
        running,
        entry_path,
        legacy_entries,
    }
}

pub fn install_autostart(
    exe_path: &Path,
    headless: bool,
    migrate_legacy: bool,
) -> Result<AutostartStatus, PlatformError> {
    let home = user_home_dir();
    let unit = systemd_unit_path_for(&home);
    let desktop = desktop_autostart_path_for(&home);

    if migrate_legacy
        && unit.exists()
        && let Ok(contents) = fs::read_to_string(&unit)
        && is_legacy_python_systemd(&contents)
    {
        let _ = Command::new("systemctl")
            .args(["--user", "disable", "--now", LINUX_SYSTEMD_UNIT])
            .output();
        let _ = fs::remove_file(&unit);
    }

    if headless {
        if desktop.exists() {
            let _ = fs::remove_file(&desktop);
        }
        if let Some(parent) = unit.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&unit, render_systemd_unit(exe_path))?;
        let _ = Command::new("systemctl")
            .args(["--user", "daemon-reload"])
            .output();
        let _ = Command::new("systemctl")
            .args(["--user", "enable", LINUX_SYSTEMD_UNIT])
            .output();
    } else {
        if unit.exists()
            && let Ok(contents) = fs::read_to_string(&unit)
            && !is_legacy_python_systemd(&contents)
        {
            let _ = Command::new("systemctl")
                .args(["--user", "disable", "--now", LINUX_SYSTEMD_UNIT])
                .output();
            let _ = fs::remove_file(&unit);
            let _ = Command::new("systemctl")
                .args(["--user", "daemon-reload"])
                .output();
        }
        if let Some(parent) = desktop.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&desktop, render_desktop_entry(exe_path))?;
    }

    Ok(autostart_status())
}

pub fn uninstall_autostart(include_legacy: bool) -> Result<Vec<String>, PlatformError> {
    let home = user_home_dir();
    let mut removed = Vec::new();
    let desktop = desktop_autostart_path_for(&home);
    if desktop.exists() {
        fs::remove_file(&desktop)?;
        removed.push(desktop.display().to_string());
    }

    let unit = systemd_unit_path_for(&home);
    if unit.exists() {
        let is_legacy = fs::read_to_string(&unit)
            .map(|c| is_legacy_python_systemd(&c))
            .unwrap_or(false);
        if !is_legacy || include_legacy {
            let _ = Command::new("systemctl")
                .args(["--user", "disable", "--now", LINUX_SYSTEMD_UNIT])
                .output();
            fs::remove_file(&unit)?;
            let _ = Command::new("systemctl")
                .args(["--user", "daemon-reload"])
                .output();
            removed.push(unit.display().to_string());
        }
    }

    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linux_units_and_legacy_detection() {
        let exe = Path::new("/usr/local/bin/mxdpi");
        let unit = render_systemd_unit(exe);
        assert!(unit.contains("ExecStart=\"/usr/local/bin/mxdpi\" daemon"));
        assert!(!is_legacy_python_systemd(&unit));

        let desktop = render_desktop_entry(exe);
        assert!(desktop.contains("Exec=\"/usr/local/bin/mxdpi\" tray"));

        assert!(is_legacy_python_systemd(
            "ExecStart=/usr/bin/python3 /opt/mx_dpi.py daemon"
        ));

        let home = Path::new("/home/alice");
        assert_eq!(
            systemd_unit_path_for(home),
            PathBuf::from("/home/alice/.config/systemd/user/mxdpi.service")
        );
        assert_eq!(
            desktop_autostart_path_for(home),
            PathBuf::from("/home/alice/.config/autostart/mxdpi.desktop")
        );
    }
}
