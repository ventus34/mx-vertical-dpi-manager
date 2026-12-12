//! Linux autostart (`~/.config/autostart/mxdpi.desktop` for tray, `~/.config/systemd/user/mxdpi.service` for headless).

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::{fs, io};

use tracing::warn;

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
    contents.lines().map(str::trim).any(|line| {
        line == "Description=MX Vertical Lightweight DPI Daemon"
            || line
                .strip_prefix("ExecStart=")
                .is_some_and(|command| command.contains("mx_dpi.py"))
    })
}

fn systemctl_command() -> Command {
    Command::new("systemctl")
}

fn run_systemctl(command: &dyn Fn() -> Command, args: &[&str]) -> Result<Output, PlatformError> {
    let invocation = format!("systemctl --user {}", args.join(" "));
    let output = command()
        .arg("--user")
        .args(args)
        .output()
        .map_err(|error| PlatformError::Command(format!("{invocation} failed. {error}")))?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    // A disabled unit normally gives a nonzero exit code for this query.
    let disabled = args == ["is-enabled", LINUX_SYSTEMD_UNIT] && stdout.trim() == "disabled";
    if !output.status.success() && !disabled {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = if stderr.trim().is_empty() {
            stdout.trim()
        } else {
            stderr.trim()
        };
        return Err(PlatformError::Command(format!(
            "{invocation} returned {}. {}",
            output.status, detail
        )));
    }
    Ok(output)
}

fn read_unit(path: &Path) -> io::Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(contents) => Ok(Some(contents)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn unit_enablement(systemctl: &dyn Fn() -> Command) -> Result<String, PlatformError> {
    run_systemctl(systemctl, &["is-enabled", LINUX_SYSTEMD_UNIT])
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn unit_is_active(systemctl: &dyn Fn() -> Command) -> bool {
    run_systemctl(systemctl, &["is-active", "--quiet", LINUX_SYSTEMD_UNIT]).is_ok()
}

pub fn autostart_status() -> AutostartStatus {
    autostart_status_at(&user_home_dir(), &systemctl_command)
}

fn autostart_status_at(home: &Path, systemctl: &dyn Fn() -> Command) -> AutostartStatus {
    let unit = systemd_unit_path_for(home);
    let desktop = desktop_autostart_path_for(home);
    let contents = read_unit(&unit).ok().flatten();
    let mut legacy_entries = Vec::new();
    if contents.as_deref().is_some_and(is_legacy_python_systemd) {
        legacy_entries.push(format!("{} (legacy Python unit)", unit.display()));
    }
    let current_unit = contents.is_some() && legacy_entries.is_empty();
    let desktop_installed = desktop.exists();
    let unit_installed = current_unit && unit_enablement(systemctl).is_ok_and(|s| s == "enabled");
    let running = current_unit && unit_is_active(systemctl);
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
        installed: unit_installed || desktop_installed,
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
    install_autostart_at(
        &user_home_dir(),
        exe_path,
        headless,
        migrate_legacy,
        &systemctl_command,
    )
}

fn install_autostart_at(
    home: &Path,
    exe_path: &Path,
    headless: bool,
    migrate_legacy: bool,
    systemctl: &dyn Fn() -> Command,
) -> Result<AutostartStatus, PlatformError> {
    let unit = systemd_unit_path_for(home);
    let desktop = desktop_autostart_path_for(home);
    let previous_unit = read_unit(&unit)?;
    let legacy = previous_unit
        .as_deref()
        .is_some_and(is_legacy_python_systemd);
    if headless {
        if legacy && !migrate_legacy {
            return Err(PlatformError::Command(format!(
                "legacy startup service at {}. Use --migrate-legacy to replace it",
                unit.display()
            )));
        }
        install_systemd_unit(&unit, &desktop, exe_path, systemctl, previous_unit, legacy)?;
    } else {
        if previous_unit.is_some() && (!legacy || migrate_legacy) {
            run_systemctl(systemctl, &["disable", "--now", LINUX_SYSTEMD_UNIT])?;
            fs::remove_file(&unit)?;
            run_systemctl(systemctl, &["daemon-reload"])?;
        }
        if let Some(parent) = desktop.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&desktop, render_desktop_entry(exe_path))?;
    }

    Ok(autostart_status_at(home, systemctl))
}

fn install_systemd_unit(
    unit: &Path,
    desktop: &Path,
    exe_path: &Path,
    systemctl: &dyn Fn() -> Command,
    previous_unit: Option<String>,
    migrate_legacy: bool,
) -> Result<(), PlatformError> {
    if let Some(parent) = unit.parent() {
        fs::create_dir_all(parent)?;
    }
    let previous_enablement = previous_unit
        .as_ref()
        .and_then(|_| unit_enablement(systemctl).ok());
    let was_running = migrate_legacy && unit_is_active(systemctl);
    let mut wrote_unit = false;
    let mut tried_enable = false;
    let result = (|| {
        if migrate_legacy {
            run_systemctl(systemctl, &["disable", "--now", LINUX_SYSTEMD_UNIT])?;
        }
        wrote_unit = true;
        fs::write(unit, render_systemd_unit(exe_path))?;
        run_systemctl(systemctl, &["daemon-reload"])?;
        tried_enable = true;
        run_systemctl(systemctl, &["enable", LINUX_SYSTEMD_UNIT])?;
        let enablement = unit_enablement(systemctl)?;
        if enablement != "enabled" {
            return Err(PlatformError::Command(format!(
                "{LINUX_SYSTEMD_UNIT} is not enabled for login. Reported state is {enablement}"
            )));
        }
        remove_if_present(desktop)?;
        Ok(())
    })();

    if result.is_err() {
        if tried_enable
            && (previous_unit.is_none()
                || migrate_legacy
                || matches!(
                    previous_enablement.as_deref(),
                    Some("disabled" | "enabled-runtime")
                ))
        {
            report_rollback_error(run_systemctl(systemctl, &["disable", LINUX_SYSTEMD_UNIT]));
        }
        if wrote_unit {
            report_rollback_error(match previous_unit {
                Some(contents) => fs::write(unit, contents),
                None => remove_if_present(unit),
            });
            report_rollback_error(run_systemctl(systemctl, &["daemon-reload"]));
        }
        if migrate_legacy {
            match previous_enablement.as_deref() {
                Some("enabled") => {
                    report_rollback_error(run_systemctl(
                        systemctl,
                        &["enable", LINUX_SYSTEMD_UNIT],
                    ));
                }
                Some("enabled-runtime") => {
                    report_rollback_error(run_systemctl(
                        systemctl,
                        &["enable", "--runtime", LINUX_SYSTEMD_UNIT],
                    ));
                }
                _ => {}
            }
            if was_running {
                report_rollback_error(run_systemctl(systemctl, &["start", LINUX_SYSTEMD_UNIT]));
            }
        }
    }
    result
}

fn remove_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

fn report_rollback_error<T>(result: Result<T, impl std::fmt::Display>) {
    if let Err(error) = result {
        warn!(%error, "could not restore Linux autostart after failed installation");
    }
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
        assert!(!is_legacy_python_systemd(&render_systemd_unit(Path::new(
            "/home/python-user/mxdpi"
        ))));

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

    #[cfg(unix)]
    mod install {
        use super::*;
        use std::time::{SystemTime, UNIX_EPOCH};

        const LEGACY: &str = "ExecStart=/usr/bin/python3 /opt/mx_dpi.py daemon";
        const EXE: &str = "/opt/mxdpi";

        struct TestDirectory(PathBuf);

        impl TestDirectory {
            fn new(test_case: &str) -> Self {
                let timestamp = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_nanos();
                let path = std::env::temp_dir().join(format!(
                    "mxdpi_systemd_{test_case}_{}_{timestamp}",
                    std::process::id()
                ));
                fs::create_dir(&path).unwrap();
                Self(path)
            }

            fn mock_systemctl(&self, script: &str) -> impl Fn() -> Command + use<> {
                let name = self.0.join("systemctl");
                let script = script.to_owned();
                // Run the fixture through the shell without creating an executable file.
                move || {
                    let mut command = Command::new("/bin/sh");
                    command.arg("-c").arg(&script).arg(&name);
                    command
                }
            }
        }

        impl Drop for TestDirectory {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }

        #[test]
        fn replacing_a_legacy_service_requires_explicit_migration() {
            let directory = TestDirectory::new("migration");
            let unit = systemd_unit_path_for(&directory.0);
            fs::create_dir_all(unit.parent().unwrap()).unwrap();
            fs::write(&unit, LEGACY).unwrap();
            let systemctl = directory.mock_systemctl(
                r#"
case "$2" in
    daemon-reload|disable|enable|is-active) exit 0 ;;
    is-enabled) printf 'enabled\n' ;;
    *) exit 1 ;;
esac"#,
            );
            let run_install = |migrate| {
                install_autostart_at(&directory.0, Path::new(EXE), true, migrate, &systemctl)
            };

            assert!(
                run_install(false)
                    .unwrap_err()
                    .to_string()
                    .contains("--migrate-legacy")
            );
            assert_eq!(fs::read_to_string(&unit).unwrap(), LEGACY);

            let status = run_install(true).unwrap();
            assert!(status.installed && status.legacy_entries.is_empty());
            assert_eq!(
                fs::read_to_string(&unit).unwrap(),
                render_systemd_unit(Path::new(EXE))
            );
        }

        #[test]
        fn failed_systemd_install_keeps_the_existing_tray_autostart() {
            for (failing_step, expected_error) in [
                ("daemon-reload", "daemon-reload"),
                ("enable", "enable"),
                ("is-enabled", "static"),
            ] {
                let directory = TestDirectory::new(failing_step);
                let systemctl = directory.mock_systemctl(&format!(
                    r#"
if [ "$2" = "{failing_step}" ]; then
    if [ "$2" = "is-enabled" ]; then
        printf 'static\n'
        exit 0
    fi
    echo 'simulated failure' >&2
    exit 1
fi
exit 0"#
                ));
                let desktop = desktop_autostart_path_for(&directory.0);
                fs::create_dir_all(desktop.parent().unwrap()).unwrap();
                fs::write(&desktop, "existing tray entry").unwrap();

                let error =
                    install_autostart_at(&directory.0, Path::new(EXE), true, false, &systemctl)
                        .unwrap_err();
                assert!(error.to_string().contains(expected_error), "{error}");
                assert!(!systemd_unit_path_for(&directory.0).exists());
                assert_eq!(fs::read_to_string(&desktop).unwrap(), "existing tray entry");
            }
        }

        #[test]
        fn failed_migration_restores_the_original_unit() {
            let directory = TestDirectory::new("rollback");
            let unit = systemd_unit_path_for(&directory.0);
            fs::create_dir_all(unit.parent().unwrap()).unwrap();
            fs::write(&unit, LEGACY).unwrap();
            let systemctl = directory.mock_systemctl(
                r#"
case "$2" in
    daemon-reload|disable|start|is-active) exit 0 ;;
    is-enabled) printf 'enabled\n' ;;
    enable)
        if [ -f "${0%/*}/failed-once" ]; then exit 0; fi
        touch "${0%/*}/failed-once"
        exit 1 ;;
    *) exit 1 ;;
esac"#,
            );
            assert!(
                install_autostart_at(&directory.0, Path::new(EXE), true, true, &systemctl).is_err()
            );
            assert_eq!(fs::read_to_string(&unit).unwrap(), LEGACY);
        }
    }
}
