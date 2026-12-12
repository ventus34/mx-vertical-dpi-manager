//! Configuration loading, legacy alias migration, validation, and atomic persistence.

use std::collections::HashSet;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use thiserror::Error;
use tracing::warn;

pub const SCHEMA_VERSION: u32 = 1;
pub const DEFAULT_DPI: u16 = 1400;
pub const DEFAULT_PRESETS: [u16; 4] = [1000, 1400, 1800, 2400];
pub const DEFAULT_CHECK_INTERVAL_SECS: u64 = 3;
pub const MIN_VALID_DPI: u16 = 100;
pub const MAX_VALID_DPI: u16 = 25_600;
pub const MIN_CHECK_INTERVAL_SECS: u64 = 1;
pub const MAX_CHECK_INTERVAL_SECS: u64 = 300;

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("invalid DPI value {0} (must be between {MIN_VALID_DPI} and {MAX_VALID_DPI})")]
    InvalidDpi(u16),

    #[error("preset list cannot be empty")]
    EmptyPresets,

    #[error("invalid preset value '{0}'")]
    InvalidPresetToken(String),

    #[error("I/O error accessing config: {0}")]
    Io(#[from] std::io::Error),

    #[error("cannot save unreadable config at {0}. Restore read access and restart MX DPI Manager")]
    UnreadableConfig(PathBuf),

    #[error("JSON serialization error: {0}")]
    Json(#[from] serde_json::Error),
}

/// Canonical application configuration (`~/.config/mxdpi/config.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppConfig {
    pub schema_version: u32,
    pub current_dpi: u16,
    pub presets: Vec<u16>,
    pub top_button_cycle: bool,
    pub show_notifications: bool,
    pub auto_restore: bool,
    pub check_interval: u64,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            current_dpi: DEFAULT_DPI,
            presets: DEFAULT_PRESETS.to_vec(),
            top_button_cycle: true,
            show_notifications: true,
            auto_restore: true,
            check_interval: DEFAULT_CHECK_INTERVAL_SECS,
        }
    }
}

/// Outcome metadata from loading configuration from disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigLoadStatus {
    Loaded,
    NotFoundUsingDefaults,
    ReadFailed,
    MigratedLegacy { backup_path: Option<PathBuf> },
    CorruptBackedUp { backup_path: PathBuf },
    CorruptBackupFailed,
}

#[derive(Debug, Clone)]
pub struct ConfigLoadResult {
    pub config: AppConfig,
    pub status: ConfigLoadStatus,
    pub warning: Option<String>,
}

/// Resolve the user's home directory across Unix and Windows without extra crates.
pub fn user_home_dir() -> PathBuf {
    if let Some(home) = std::env::var_os("HOME")
        && !home.is_empty()
    {
        return PathBuf::from(home);
    }
    if let Some(profile) = std::env::var_os("USERPROFILE")
        && !profile.is_empty()
    {
        return PathBuf::from(profile);
    }
    if let (Some(drive), Some(path)) = (std::env::var_os("HOMEDRIVE"), std::env::var_os("HOMEPATH"))
    {
        let mut combined = PathBuf::from(drive);
        combined.push(path);
        return combined;
    }
    PathBuf::from(".")
}

/// Base directory for runtime state, lock files, IPC socket, and default config.
/// Respects `MXDPI_STATE_DIR` (or `MXDPI_CONFIG`'s parent directory) when set.
pub fn default_state_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("MXDPI_STATE_DIR")
        && !dir.is_empty()
    {
        return PathBuf::from(dir);
    }
    if let Some(cfg) = std::env::var_os("MXDPI_CONFIG")
        && !cfg.is_empty()
    {
        let path = PathBuf::from(cfg);
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            return parent.to_path_buf();
        }
    }
    user_home_dir().join(".config").join("mxdpi")
}

/// Default configuration file path (`~/.config/mxdpi/config.json`, overridable via `MXDPI_CONFIG`).
pub fn default_config_path() -> PathBuf {
    if let Some(cfg) = std::env::var_os("MXDPI_CONFIG")
        && !cfg.is_empty()
    {
        return PathBuf::from(cfg);
    }
    default_state_dir().join("config.json")
}

/// Validate a standalone DPI value against broad sanity limits.
pub fn validate_dpi(dpi: u16) -> Result<u16, ConfigError> {
    if (MIN_VALID_DPI..=MAX_VALID_DPI).contains(&dpi) {
        Ok(dpi)
    } else {
        Err(ConfigError::InvalidDpi(dpi))
    }
}

/// Validate and deduplicate a preset list while preserving user-specified order.
pub fn validate_and_normalize_presets(raw: &[u16]) -> Result<Vec<u16>, ConfigError> {
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(raw.len());
    for &dpi in raw {
        validate_dpi(dpi)?;
        if seen.insert(dpi) {
            out.push(dpi);
        }
    }
    if out.is_empty() {
        return Err(ConfigError::EmptyPresets);
    }
    Ok(out)
}

/// Parse comma-separated DPI presets (e.g. `"1000, 1400, 1800, 2400"`).
pub fn parse_presets_csv(input: &str) -> Result<Vec<u16>, ConfigError> {
    let mut parsed = Vec::new();
    for part in input.split(',') {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            continue;
        }
        let val: u16 = trimmed
            .parse()
            .map_err(|_| ConfigError::InvalidPresetToken(trimmed.to_string()))?;
        parsed.push(val);
    }
    validate_and_normalize_presets(&parsed)
}

fn unix_timestamp_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn create_backup_copy(path: &Path, suffix: &str) -> Option<PathBuf> {
    let file_name = path.file_name()?.to_string_lossy();
    let backup_path = path.with_file_name(format!("{file_name}.{suffix}"));
    if fs::copy(path, &backup_path).is_ok() {
        Some(backup_path)
    } else {
        None
    }
}

/// Load configuration from `path`, supporting legacy aliases (`target_dpi`, `notify`)
/// while letting canonical keys win on conflict. Invalid JSON is backed up and never overwritten.
pub fn load_config_from(path: &Path) -> ConfigLoadResult {
    let raw_bytes = match fs::read(path) {
        Ok(b) => b,
        Err(e)
            if e.kind() == std::io::ErrorKind::NotFound
                && matches!(path.symlink_metadata(), Err(e) if e.kind() == std::io::ErrorKind::NotFound) =>
        {
            return ConfigLoadResult {
                config: AppConfig::default(),
                status: ConfigLoadStatus::NotFoundUsingDefaults,
                warning: None,
            };
        }
        Err(e) => {
            let msg = format!(
                "Failed to read {}. {e}. Using defaults with saving disabled",
                path.display()
            );
            warn!("{msg}");
            return ConfigLoadResult {
                config: AppConfig::default(),
                status: ConfigLoadStatus::ReadFailed,
                warning: Some(msg),
            };
        }
    };

    let value: serde_json::Value = match serde_json::from_slice::<serde_json::Value>(&raw_bytes) {
        Ok(v) if v.is_object() => v,
        Ok(_) | Err(_) => {
            let ts = unix_timestamp_secs();
            if let Some(backup_path) = create_backup_copy(path, &format!("corrupt.{ts}.bak")) {
                let msg = format!(
                    "Invalid JSON in {}; preserved recoverable backup at {}",
                    path.display(),
                    backup_path.display()
                );
                warn!("{msg}");
                return ConfigLoadResult {
                    config: AppConfig::default(),
                    status: ConfigLoadStatus::CorruptBackedUp { backup_path },
                    warning: Some(msg),
                };
            }
            let msg = format!(
                "Invalid JSON in {}; failed to create backup copy, so the original file will not be overwritten",
                path.display()
            );
            warn!("{msg}");
            return ConfigLoadResult {
                config: AppConfig::default(),
                status: ConfigLoadStatus::CorruptBackupFailed,
                warning: Some(msg),
            };
        }
    };

    let obj = value.as_object().expect("checked object above");
    let mut cfg = AppConfig::default();

    // Canonical `current_dpi` wins over legacy `target_dpi`
    let raw_dpi = obj
        .get("current_dpi")
        .and_then(|v| v.as_u64())
        .or_else(|| obj.get("target_dpi").and_then(|v| v.as_u64()));
    if let Some(d) = raw_dpi
        && let Ok(d16) = u16::try_from(d)
        && validate_dpi(d16).is_ok()
    {
        cfg.current_dpi = d16;
    }

    // Canonical `show_notifications` wins over legacy `notify`
    if let Some(n) = obj
        .get("show_notifications")
        .and_then(|v| v.as_bool())
        .or_else(|| obj.get("notify").and_then(|v| v.as_bool()))
    {
        cfg.show_notifications = n;
    }

    if let Some(b) = obj.get("top_button_cycle").and_then(|v| v.as_bool()) {
        cfg.top_button_cycle = b;
    }
    if let Some(b) = obj.get("auto_restore").and_then(|v| v.as_bool()) {
        cfg.auto_restore = b;
    }
    if let Some(interval) = obj.get("check_interval").and_then(|v| v.as_u64()) {
        cfg.check_interval = interval.clamp(MIN_CHECK_INTERVAL_SECS, MAX_CHECK_INTERVAL_SECS);
    }

    if let Some(arr) = obj.get("presets").and_then(|v| v.as_array()) {
        let candidates: Vec<u16> = arr
            .iter()
            .filter_map(|v| v.as_u64())
            .filter_map(|n| u16::try_from(n).ok())
            .filter(|&d| validate_dpi(d).is_ok())
            .collect();
        if let Ok(normalized) = validate_and_normalize_presets(&candidates) {
            cfg.presets = normalized;
        }
    }

    let is_legacy = !obj.contains_key("schema_version")
        || obj.contains_key("target_dpi")
        || obj.contains_key("notify");

    let status = if is_legacy {
        let existing_legacy = path.with_file_name(format!(
            "{}.legacy.bak",
            path.file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| "config.json".to_string())
        ));
        let backup_path = if existing_legacy.exists() {
            Some(existing_legacy)
        } else {
            create_backup_copy(path, "legacy.bak")
        };
        ConfigLoadStatus::MigratedLegacy { backup_path }
    } else {
        ConfigLoadStatus::Loaded
    };

    ConfigLoadResult {
        config: cfg,
        status,
        warning: None,
    }
}

/// Atomically persist configuration to `path` (`write temp` -> `sync_all` -> `rename`).
pub fn save_config_atomic(path: &Path, config: &AppConfig) -> Result<(), ConfigError> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }

    let mut json = serde_json::to_string_pretty(config)?;
    json.push('\n');

    let tmp_name = format!(
        "{}.tmp.{}",
        path.file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "config.json".to_string()),
        std::process::id()
    );
    let tmp_path = path.with_file_name(tmp_name);

    {
        let mut file = fs::File::create(&tmp_path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = file.set_permissions(fs::Permissions::from_mode(0o600));
        }
        file.write_all(json.as_bytes())?;
        file.sync_all()?;
    }

    fs::rename(&tmp_path, path)?;
    Ok(())
}

/// Authoritative configuration owner used by the engine and CLI.
#[derive(Debug, Clone)]
pub struct ConfigStore {
    path: PathBuf,
    config: AppConfig,
    last_persisted: Option<AppConfig>,
    load_status: ConfigLoadStatus,
    load_warning: Option<String>,
}

impl ConfigStore {
    pub fn open_default() -> Self {
        Self::open_at(default_config_path())
    }

    pub fn open_at(path: PathBuf) -> Self {
        let loaded = load_config_from(&path);
        let last_persisted = match &loaded.status {
            ConfigLoadStatus::Loaded => Some(loaded.config.clone()),
            _ => None,
        };
        Self {
            path,
            config: loaded.config,
            last_persisted,
            load_status: loaded.status,
            load_warning: loaded.warning,
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn get(&self) -> &AppConfig {
        &self.config
    }

    pub fn load_status(&self) -> &ConfigLoadStatus {
        &self.load_status
    }

    pub fn load_warning(&self) -> Option<&str> {
        self.load_warning.as_deref()
    }

    /// Update the in-memory config and atomically write to disk only if it changed.
    pub fn update_and_save(&mut self, next: AppConfig) -> Result<bool, ConfigError> {
        if self.load_status == ConfigLoadStatus::ReadFailed {
            return Err(ConfigError::UnreadableConfig(self.path.clone()));
        }
        if self.load_status == ConfigLoadStatus::CorruptBackupFailed {
            return Err(ConfigError::Io(std::io::Error::other(
                "refusing to overwrite corrupt config because backup failed",
            )));
        }
        validate_dpi(next.current_dpi)?;
        let mut normalized = next;
        normalized.schema_version = SCHEMA_VERSION;
        normalized.presets = validate_and_normalize_presets(&normalized.presets)?;
        normalized.check_interval = normalized
            .check_interval
            .clamp(MIN_CHECK_INTERVAL_SECS, MAX_CHECK_INTERVAL_SECS);

        if self.last_persisted.as_ref() == Some(&normalized) {
            self.config = normalized;
            return Ok(false);
        }

        save_config_atomic(&self.path, &normalized)?;
        self.config = normalized.clone();
        self.last_persisted = Some(normalized);
        self.load_warning = None;
        Ok(true)
    }

    pub fn set_current_dpi(&mut self, dpi: u16, persist: bool) -> Result<(), ConfigError> {
        validate_dpi(dpi)?;
        let mut next = self.config.clone();
        next.current_dpi = dpi;
        if persist {
            let _ = self.update_and_save(next)?;
        } else {
            self.config = next;
        }
        Ok(())
    }
}
