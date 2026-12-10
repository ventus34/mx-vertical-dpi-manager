//! macOS LaunchAgent (`com.local.mxdpi`) autostart and legacy (`com.logitech.mxdpi`) migration.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::config::user_home_dir;
use crate::platform::{AutostartStatus, PlatformError};

pub const MACOS_LAUNCH_AGENT_LABEL: &str = "com.local.mxdpi";
pub const MACOS_LEGACY_AGENT_LABEL: &str = "com.logitech.mxdpi";

pub fn plist_path_for(home: &Path) -> PathBuf {
    home.join("Library")
        .join("LaunchAgents")
        .join(format!("{MACOS_LAUNCH_AGENT_LABEL}.plist"))
}

pub fn legacy_plist_path_for(home: &Path) -> PathBuf {
    home.join("Library")
        .join("LaunchAgents")
        .join(format!("{MACOS_LEGACY_AGENT_LABEL}.plist"))
}

fn xml_escape(input: &str) -> String {
    input
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

/// Render a user LaunchAgent plist starting either tray mode (`tray`) or headless `daemon`.
pub fn render_launch_agent_plist(exe_path: &Path, headless: bool) -> String {
    let exe_escaped = xml_escape(&exe_path.to_string_lossy());
    let mode_arg = if headless { "daemon" } else { "tray" };
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{MACOS_LAUNCH_AGENT_LABEL}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{exe_escaped}</string>
        <string>{mode_arg}</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <false/>
</dict>
</plist>
"#
    )
}

/// Detect whether a LaunchAgent plist appears to belong to the legacy Python implementation.
pub fn is_legacy_python_plist(contents: &str) -> bool {
    contents.contains("mx_dpi.py")
        || contents.contains("com.logitech.mxdpi")
        || contents.contains("python")
}

pub fn autostart_status() -> AutostartStatus {
    let home = user_home_dir();
    let plist = plist_path_for(&home);
    let legacy = legacy_plist_path_for(&home);

    let installed = plist.exists();
    let mut legacy_entries = Vec::new();
    if legacy.exists() {
        legacy_entries.push(legacy.display().to_string());
    }

    let running = if installed {
        Command::new("launchctl")
            .arg("list")
            .output()
            .ok()
            .is_some_and(|o| String::from_utf8_lossy(&o.stdout).contains(MACOS_LAUNCH_AGENT_LABEL))
    } else {
        false
    };

    AutostartStatus {
        adapter_name: "macOS LaunchAgent".into(),
        installed,
        running,
        entry_path: Some(plist),
        legacy_entries,
    }
}

pub fn install_autostart(
    exe_path: &Path,
    headless: bool,
    migrate_legacy: bool,
) -> Result<AutostartStatus, PlatformError> {
    let home = user_home_dir();
    let plist = plist_path_for(&home);
    if let Some(parent) = plist.parent() {
        fs::create_dir_all(parent)?;
    }

    let legacy = legacy_plist_path_for(&home);
    if migrate_legacy && legacy.exists() {
        let _ = Command::new("launchctl")
            .args(["unload", &legacy.to_string_lossy()])
            .output();
        let _ = fs::remove_file(&legacy);
    }

    let content = render_launch_agent_plist(exe_path, headless);
    fs::write(&plist, content)?;

    // Register with launchctl only if not already loaded (avoid disrupting active interactive session).
    let status = autostart_status();
    if !status.running && headless {
        let _ = Command::new("launchctl")
            .args(["load", &plist.to_string_lossy()])
            .output();
    }

    Ok(autostart_status())
}

/// Remove the plist for future logins. The current login session keeps its loaded agent.
pub(super) fn remove_autostart_plist(home: &Path) -> Result<(), PlatformError> {
    match fs::remove_file(plist_path_for(home)) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

pub fn uninstall_autostart(include_legacy: bool) -> Result<Vec<String>, PlatformError> {
    let home = user_home_dir();
    let mut removed = Vec::new();

    let plist = plist_path_for(&home);
    if plist.exists() {
        let _ = Command::new("launchctl")
            .args(["unload", &plist.to_string_lossy()])
            .output();
        remove_autostart_plist(&home)?;
        removed.push(plist.display().to_string());
    }

    if include_legacy {
        let legacy = legacy_plist_path_for(&home);
        if legacy.exists() {
            let _ = Command::new("launchctl")
                .args(["unload", &legacy.to_string_lossy()])
                .output();
            fs::remove_file(&legacy)?;
            removed.push(legacy.display().to_string());
        }
    }

    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn tmp_home(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let p = std::env::temp_dir().join(format!("mxdpi_mac_test_{name}_{nanos}"));
        fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn plist_rendering_and_legacy_detection() {
        let exe = Path::new("/Applications/MX DPI Manager.app/Contents/MacOS/mxdpi");
        let tray_plist = render_launch_agent_plist(exe, false);
        assert!(tray_plist.contains(MACOS_LAUNCH_AGENT_LABEL));
        assert!(tray_plist.contains("<string>tray</string>"));
        assert!(!is_legacy_python_plist(&tray_plist));

        let daemon_plist = render_launch_agent_plist(exe, true);
        assert!(daemon_plist.contains("<string>daemon</string>"));

        let escaped = render_launch_agent_plist(Path::new("/tmp/a&b<c>"), false);
        assert!(escaped.contains("/tmp/a&amp;b&lt;c&gt;"));

        let legacy_sample = "<string>com.logitech.mxdpi</string><string>/usr/bin/python3</string><string>mx_dpi.py</string>";
        assert!(is_legacy_python_plist(legacy_sample));

        let home = tmp_home("paths");
        assert!(plist_path_for(&home).ends_with("com.local.mxdpi.plist"));
        assert!(legacy_plist_path_for(&home).ends_with("com.logitech.mxdpi.plist"));
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn disabling_tray_autostart_removes_only_the_current_plist() {
        let home = tmp_home("disable_tray");
        let plist = plist_path_for(&home);
        let legacy = legacy_plist_path_for(&home);
        fs::create_dir_all(plist.parent().unwrap()).unwrap();
        fs::write(
            &plist,
            render_launch_agent_plist(Path::new("/tmp/mxdpi"), false),
        )
        .unwrap();
        fs::write(&legacy, "legacy plist").unwrap();

        remove_autostart_plist(&home).unwrap();
        remove_autostart_plist(&home).unwrap();
        assert!(!plist.exists());
        assert!(legacy.exists());
        let _ = fs::remove_dir_all(&home);
    }
}
