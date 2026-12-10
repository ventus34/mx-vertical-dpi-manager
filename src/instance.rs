//! OS-enforced single-instance locks for the HID engine and optional settings window.

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::Write;
use std::path::{Path, PathBuf};

use thiserror::Error;

#[derive(Debug, Error)]
pub enum InstanceError {
    #[error("another MX DPI Manager engine instance is already running (lock: {0})")]
    AlreadyRunning(PathBuf),

    #[error("settings window is already open (lock: {0})")]
    SettingsAlreadyOpen(PathBuf),

    #[error("failed to acquire instance lock at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

/// Exclusive OS file lock held by the single active HID engine (daemon, tray, or one-shot CLI).
/// Automatically released by the kernel on normal exit or crash.
pub struct InstanceLock {
    _file: File,
    path: PathBuf,
}

impl InstanceLock {
    pub fn try_acquire(state_dir: &Path) -> Result<Self, InstanceError> {
        let lock_path = state_dir.join("mxdpi.lock");
        acquire_exclusive_lock(&lock_path, false).map(|file| Self {
            _file: file,
            path: lock_path,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// Exclusive OS file lock preventing duplicate on-demand settings windows.
pub struct SettingsWindowLock {
    _file: File,
    path: PathBuf,
}

impl SettingsWindowLock {
    pub fn try_acquire(state_dir: &Path) -> Result<Self, InstanceError> {
        let lock_path = state_dir.join("settings.lock");
        acquire_exclusive_lock(&lock_path, true).map(|file| Self {
            _file: file,
            path: lock_path,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

fn acquire_exclusive_lock(lock_path: &Path, is_settings: bool) -> Result<File, InstanceError> {
    if let Some(parent) = lock_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|source| InstanceError::Io {
            path: lock_path.to_path_buf(),
            source,
        })?;
    }

    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(lock_path)
        .map_err(|source| InstanceError::Io {
            path: lock_path.to_path_buf(),
            source,
        })?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = file.set_permissions(fs::Permissions::from_mode(0o600));
    }

    match file.try_lock() {
        Ok(()) => {
            let _ = file.set_len(0);
            let _ = writeln!(file, "{}", std::process::id());
            let _ = file.flush();
            Ok(file)
        }
        Err(TryLockError::WouldBlock) => {
            if is_settings {
                Err(InstanceError::SettingsAlreadyOpen(lock_path.to_path_buf()))
            } else {
                Err(InstanceError::AlreadyRunning(lock_path.to_path_buf()))
            }
        }
        Err(TryLockError::Error(source)) => Err(InstanceError::Io {
            path: lock_path.to_path_buf(),
            source,
        }),
    }
}

/// Probe whether an engine lock is currently held without keeping it.
pub fn is_engine_locked(state_dir: &Path) -> bool {
    let lock_path = state_dir.join("mxdpi.lock");
    if !lock_path.exists() {
        return false;
    }
    let Ok(file) = OpenOptions::new().read(true).write(true).open(&lock_path) else {
        return false;
    };
    match file.try_lock() {
        Ok(()) => {
            let _ = file.unlock();
            false
        }
        Err(TryLockError::WouldBlock) => true,
        Err(TryLockError::Error(_)) => false,
    }
}
