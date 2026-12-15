//! macOS LaunchAgent (`com.local.mxdpi`) autostart and legacy (`com.logitech.mxdpi`) migration.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use tracing::warn;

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
    autostart_status_at(&user_home_dir(), &launchctl_command)
}

fn autostart_status_at(home: &Path, launchctl: &dyn Fn() -> Command) -> AutostartStatus {
    let plist = plist_path_for(home);
    let legacy = legacy_plist_path_for(home);

    let installed = plist.is_file();
    let mut legacy_entries = Vec::new();
    if legacy.exists() {
        legacy_entries.push(legacy.display().to_string());
    }

    let running =
        installed && agent_is_loaded(launchctl, MACOS_LAUNCH_AGENT_LABEL).unwrap_or(false);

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
    install_autostart_at(
        &user_home_dir(),
        exe_path,
        headless,
        migrate_legacy,
        &launchctl_command,
    )
}

fn install_autostart_at(
    home: &Path,
    exe_path: &Path,
    headless: bool,
    migrate_legacy: bool,
    launchctl: &dyn Fn() -> Command,
) -> Result<AutostartStatus, PlatformError> {
    let plist = plist_path_for(home);
    let legacy = legacy_plist_path_for(home);
    let migrate = migrate_legacy && legacy.try_exists()?;
    let previous = if migrate {
        match fs::read(&plist) {
            Ok(bytes) => Some(bytes),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        }
    } else {
        None
    };
    let content = render_launch_agent_plist(exe_path, headless);
    write_plist(&plist, content.as_bytes())?;

    if migrate && let Err(error) = remove_legacy_agent(&legacy, launchctl) {
        let rollback = match previous {
            Some(contents) => write_plist(&plist, &contents),
            None => remove_autostart_plist(home).map_err(io::Error::other),
        };
        if let Err(rollback) = rollback {
            return Err(PlatformError::Command(format!(
                "{error}. Could not restore the previous LaunchAgent entry. {rollback}"
            )));
        }
        return Err(error);
    }

    Ok(autostart_status_at(home, launchctl))
}

fn write_plist(path: &Path, contents: &[u8]) -> io::Result<()> {
    let parent = path
        .parent()
        .expect("LaunchAgent plist has a parent directory");
    fs::create_dir_all(parent)?;
    let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
    temporary.write_all(contents)?;
    temporary.as_file().sync_all()?;
    temporary.persist(path).map_err(|error| error.error)?;
    Ok(())
}

fn launchctl_command() -> Command {
    Command::new("launchctl")
}

fn run_launchctl(
    command: &dyn Fn() -> Command,
    action: &str,
    path: Option<&Path>,
) -> Result<Output, PlatformError> {
    let mut command = command();
    command.arg(action);
    if let Some(path) = path {
        command.arg(path);
    }
    let output = command
        .output()
        .map_err(|error| PlatformError::Command(format!("launchctl {action} failed. {error}")))?;
    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stderr);
        return Err(PlatformError::Command(format!(
            "launchctl {action} returned {}. {}",
            output.status,
            detail.trim()
        )));
    }
    Ok(output)
}

fn agent_is_loaded(command: &dyn Fn() -> Command, label: &str) -> Result<bool, PlatformError> {
    let output = run_launchctl(command, "list", None)?;
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .any(|line| line.split_whitespace().last() == Some(label)))
}

fn remove_legacy_agent(path: &Path, launchctl: &dyn Fn() -> Command) -> Result<(), PlatformError> {
    let loaded = agent_is_loaded(launchctl, MACOS_LEGACY_AGENT_LABEL)?;
    if loaded {
        run_launchctl(launchctl, "unload", Some(path))?;
    }
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => {
            if loaded && let Err(restart_error) = run_launchctl(launchctl, "load", Some(path)) {
                warn!(%restart_error, "could not reload legacy LaunchAgent during rollback");
            }
            Err(error.into())
        }
    }
}

#[cfg(target_os = "macos")]
pub(crate) fn start_installed_agent() -> Result<(), PlatformError> {
    run_launchctl(
        &launchctl_command,
        "load",
        Some(&plist_path_for(&user_home_dir())),
    )?;
    Ok(())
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

    #[cfg(unix)]
    #[test]
    fn migration_restores_the_previous_entry_if_legacy_unload_fails() {
        let home = tempfile::tempdir().unwrap();
        let plist = plist_path_for(home.path());
        let legacy = legacy_plist_path_for(home.path());
        fs::create_dir_all(plist.parent().unwrap()).unwrap();
        fs::write(&plist, "previous entry").unwrap();
        fs::write(&legacy, "legacy entry").unwrap();
        let launchctl = || {
            let mut command = Command::new("/bin/sh");
            command.args([
                "-c",
                "case \"$1\" in
                 list) printf '42 0 com.logitech.mxdpi\n' ;;
                 unload) echo 'unload failed' >&2; exit 1 ;;
                 *) exit 1 ;;
                 esac",
                "launchctl",
            ]);
            command
        };

        assert!(
            install_autostart_at(
                home.path(),
                Path::new("/tmp/mxdpi"),
                false,
                true,
                &launchctl
            )
            .is_err()
        );
        assert_eq!(fs::read_to_string(plist).unwrap(), "previous entry");
        assert_eq!(fs::read_to_string(legacy).unwrap(), "legacy entry");
    }

    #[cfg(unix)]
    #[test]
    fn migration_removes_the_legacy_entry_after_writing_the_replacement() {
        let home = tempfile::tempdir().unwrap();
        let plist = plist_path_for(home.path());
        let legacy = legacy_plist_path_for(home.path());
        fs::create_dir_all(plist.parent().unwrap()).unwrap();
        fs::write(&legacy, "legacy entry").unwrap();
        let launchctl = || {
            let mut command = Command::new("/bin/sh");
            command
                .args([
                    "-c",
                    "case \"$2\" in
                     list) printf '42 0 com.logitech.mxdpi\n' ;;
                     unload) test -f \"$1\" && test -f \"$3\" ;;
                     *) exit 1 ;;
                     esac",
                    "launchctl",
                ])
                .arg(&plist);
            command
        };

        let status =
            install_autostart_at(home.path(), Path::new("/tmp/mxdpi"), true, true, &launchctl)
                .unwrap();
        assert!(status.installed && status.legacy_entries.is_empty());
        assert!(
            fs::read_to_string(plist)
                .unwrap()
                .contains("<string>daemon</string>")
        );
        assert!(!legacy.exists());
    }
}
