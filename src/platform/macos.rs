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

pub fn uninstall_autostart(include_legacy: bool) -> Result<Vec<String>, PlatformError> {
    let home = user_home_dir();
    let mut removed = Vec::new();

    let plist = plist_path_for(&home);
    if plist.exists() {
        let _ = Command::new("launchctl")
            .args(["unload", &plist.to_string_lossy()])
            .output();
        fs::remove_file(&plist)?;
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
