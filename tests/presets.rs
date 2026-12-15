use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use mx_dpi_manager::config::{
    AppConfig, ConfigError, ConfigLoadStatus, ConfigStore, DEFAULT_DPI, load_config_from,
    parse_presets_csv, validate_and_normalize_presets,
};
use mx_dpi_manager::controller::presets::next_preset;

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "mxdpi_test_{name}_{}_{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self, file: &str) -> PathBuf {
        self.0.join(file)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn config_legacy_aliases_and_canonical_wins() {
    let tmp = TempDir::new("legacy");
    let path = tmp.path("config.json");

    // Pure legacy Python/README config
    fs::write(
        &path,
        r#"{
  "target_dpi": 1800,
  "notify": false,
  "presets": [800, 1200, 1800]
}"#,
    )
    .unwrap();

    let res = load_config_from(&path);
    assert_eq!(res.config.current_dpi, 1800);
    assert!(!res.config.show_notifications);
    assert_eq!(res.config.presets, vec![800, 1200, 1800]);
    assert!(res.config.auto_restore);
    assert_eq!(res.config.check_interval, 3);
    assert!(matches!(
        res.status,
        ConfigLoadStatus::MigratedLegacy {
            backup_path: Some(_)
        }
    ));
    assert!(tmp.path("config.json.legacy.bak").exists());

    // Conflict: canonical keys must win over legacy aliases
    let conflict_path = tmp.path("conflict.json");
    fs::write(
        &conflict_path,
        r#"{
  "schema_version": 1,
  "current_dpi": 2400,
  "target_dpi": 1000,
  "show_notifications": true,
  "notify": false
}"#,
    )
    .unwrap();
    let res2 = load_config_from(&conflict_path);
    assert_eq!(res2.config.current_dpi, 2400);
    assert!(res2.config.show_notifications);
}

#[test]
fn corrupt_json_is_backed_up_and_never_overwritten() {
    let tmp = TempDir::new("corrupt");
    let path = tmp.path("config.json");
    let raw_corrupt = "{ this is not valid json !!!";
    fs::write(&path, raw_corrupt).unwrap();

    let res = load_config_from(&path);
    assert_eq!(res.config.current_dpi, DEFAULT_DPI);
    assert!(res.warning.is_some());
    match res.status {
        ConfigLoadStatus::CorruptBackedUp { backup_path } => {
            assert!(backup_path.exists());
            assert_eq!(fs::read_to_string(&backup_path).unwrap(), raw_corrupt);
        }
        other => panic!("expected CorruptBackedUp, got {other:?}"),
    }
    // Original file was NOT silently overwritten
    assert_eq!(fs::read_to_string(&path).unwrap(), raw_corrupt);
}

#[test]
fn failed_config_read_prevents_saving_defaults_over_an_existing_file() {
    let tmp = TempDir::new("unreadable_config");
    let path = tmp.path("config.json");
    fs::create_dir(&path).unwrap();
    let mut store = ConfigStore::open_at(path.clone());
    assert_eq!(*store.load_status(), ConfigLoadStatus::ReadFailed);
    assert!(store.load_warning().is_some());

    fs::remove_dir(&path).unwrap();
    let original = r#"{"schema_version":1,"current_dpi":1100,"presets":[1100,1500,1700]}"#;
    fs::write(&path, original).unwrap();
    assert!(matches!(
        store.set_current_dpi(1800, true),
        Err(ConfigError::UnreadableConfig(config_path)) if config_path == path
    ));
    assert_eq!(fs::read_to_string(&path).unwrap(), original);

    let mut reopened = ConfigStore::open_at(path);
    reopened.set_current_dpi(1800, true).unwrap();
    assert_eq!(reopened.get().presets, [1100, 1500, 1700]);
}

#[test]
fn diagnostics_json_sends_config_warnings_to_stderr() {
    let tmp = TempDir::new("diagnostics_json");
    let path = tmp.path("config.json");
    fs::write(&path, "{invalid").unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_mxdpi"))
        .args(["diagnostics", "--json"])
        .env("MXDPI_STATE_DIR", &tmp.0)
        .env("MXDPI_CONFIG", path)
        .env("RUST_LOG", "warn")
        .output()
        .unwrap();
    assert!(output.status.success());
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(
        report["config_warning"]
            .as_str()
            .unwrap()
            .contains("Invalid JSON")
    );
    assert!(String::from_utf8_lossy(&output.stderr).contains("Invalid JSON"));
}

#[cfg(target_os = "macos")]
fn isolated_macos_cli(tmp: &TempDir) -> Command {
    let mut cli = Command::new(env!("CARGO_BIN_EXE_mxdpi"));
    cli.env_clear()
        .env("HOME", &tmp.0)
        // Isolate login registration as well as the files written by the installer.
        .env("PATH", tmp.path("empty-path"))
        .env("MXDPI_STATE_DIR", tmp.path("state"));
    cli
}

#[cfg(target_os = "macos")]
#[test]
fn failed_migration_preserves_legacy_agent_and_startup_dpi() {
    use mx_dpi_manager::platform::macos::{legacy_plist_path_for, plist_path_for};

    let tmp = TempDir::new("migration_failure");
    let current = plist_path_for(&tmp.0);
    let legacy = legacy_plist_path_for(&tmp.0);
    let config_file = tmp.path("state/config.json");
    let original_config = br#"{"schema_version":1,"current_dpi":1100}"#;
    fs::create_dir_all(config_file.parent().unwrap()).unwrap();
    fs::write(&config_file, original_config).unwrap();
    // A directory at the destination prevents replacement of the LaunchAgent.
    fs::create_dir_all(&current).unwrap();
    fs::write(&legacy, "legacy agent").unwrap();

    let result = isolated_macos_cli(&tmp)
        .args(["install", "--headless", "--migrate-legacy", "--dpi", "1800"])
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(1));
    assert_eq!(fs::read_to_string(legacy).unwrap(), "legacy agent");
    assert_eq!(fs::read(config_file).unwrap(), original_config);
}

#[cfg(all(target_os = "macos", not(feature = "tray")))]
#[test]
fn headless_install_registers_daemon_on_macos() {
    use mx_dpi_manager::platform::macos::plist_path_for;

    let tmp = TempDir::new("headless_autostart");
    let result = isolated_macos_cli(&tmp)
        .args(["install", "--dpi", "1800"])
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    let plist = fs::read_to_string(plist_path_for(&tmp.0)).unwrap();
    assert!(plist.contains("<string>daemon</string>"));
    assert_eq!(
        ConfigStore::open_at(tmp.path("state/config.json"))
            .get()
            .current_dpi,
        1800
    );
}

#[test]
fn atomic_config_save_skips_unchanged_and_preserves_preset_order() {
    let tmp = TempDir::new("atomic");
    let path = tmp.path("config.json");
    let mut store = ConfigStore::open_at(path.clone());

    let cfg = AppConfig {
        presets: vec![2400, 1000, 1000, 1800],
        current_dpi: 1600,
        ..AppConfig::default()
    };

    assert!(store.update_and_save(cfg.clone()).unwrap());
    assert_eq!(store.get().presets, vec![2400, 1000, 1800]);
    assert!(path.exists());

    // Saving identical normalized config should avoid disk write
    assert!(!store.update_and_save(store.get().clone()).unwrap());

    assert_eq!(
        parse_presets_csv("1000, 1400, 1400, 1800").unwrap(),
        vec![1000, 1400, 1800]
    );
    assert!(parse_presets_csv(" , ").is_err());
    assert!(validate_and_normalize_presets(&[]).is_err());
}

#[test]
fn preset_cycling_rules_and_wraparound() {
    let presets = vec![1000, 1400, 1800, 2400];

    // Exact matches & wraparound
    assert_eq!(next_preset(&presets, 1000), Some(1400));
    assert_eq!(next_preset(&presets, 1400), Some(1800));
    assert_eq!(next_preset(&presets, 1800), Some(2400));
    assert_eq!(next_preset(&presets, 2400), Some(1000));

    // Manual DPI outside list -> next higher preset in list, or wrap to first
    assert_eq!(next_preset(&presets, 1200), Some(1400));
    assert_eq!(next_preset(&presets, 800), Some(1000));
    assert_eq!(next_preset(&presets, 3000), Some(1000));

    // Single-element preset list
    assert_eq!(next_preset(&[1600], 1600), Some(1600));
    assert_eq!(next_preset(&[1600], 1000), Some(1600));

    // Empty list
    assert_eq!(next_preset(&[], 1000), None);
}
