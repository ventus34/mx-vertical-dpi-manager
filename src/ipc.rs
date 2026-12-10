//! Minimal local IPC (Unix domain socket on Unix, user-scoped named pipe on Windows)
//! allowing CLI commands and the on-demand settings UI to communicate with the single running engine.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use thiserror::Error;
use tracing::warn;

use crate::controller::commands::{Command, CommandOutcome, CommandRequest};
use crate::controller::state::EngineSnapshot;
use crate::hidpp::features::dpi::SetDpiOutcome;

const IPC_TIMEOUT: Duration = Duration::from_secs(6);
const MAX_IPC_LINE_BYTES: u64 = 16 * 1024;

#[derive(Debug, Error)]
pub enum IpcError {
    #[error("no running MX DPI Manager engine found")]
    NotRunning,

    #[error("IPC I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("IPC protocol error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("IPC request timed out")]
    Timeout,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum IpcRequest {
    Status,
    SetDpi { dpi: u16, persist: bool },
    CyclePreset,
    UpdatePresets(Vec<u16>),
    SetButtonCycle(bool),
    SetAutoRestore(bool),
    SetShowNotifications(bool),
    Refresh,
    Reconnect,
    OpenSettings,
    Shutdown,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum IpcResponse {
    Snapshot(Box<EngineSnapshot>),
    DpiApplied {
        outcome: SetDpiOutcome,
        snapshot: Box<EngineSnapshot>,
    },
    Ok,
    Error(String),
}

pub type OpenSettingsCallback = Arc<dyn Fn() -> Result<(), String> + Send + Sync>;

fn read_bounded_line<R: Read>(reader: R) -> std::io::Result<Option<String>> {
    let mut limited = BufReader::new(reader.take(MAX_IPC_LINE_BYTES));
    let mut line = String::new();
    let n = limited.read_line(&mut line)?;
    if n == 0 {
        return Ok(None);
    }
    if (n as u64) >= MAX_IPC_LINE_BYTES && !line.ends_with('\n') {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "IPC message exceeds maximum line size",
        ));
    }
    if line.trim().is_empty() {
        return Ok(None);
    }
    Ok(Some(line))
}

fn sanitize_user_segment() -> String {
    let user = std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .unwrap_or_else(|_| "user".into());
    let clean: String = user
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .collect();
    if clean.is_empty() {
        "user".to_string()
    } else {
        clean
    }
}

/// Compute the local socket path on Unix, keeping length safely within `sun_path` limits.
pub fn unix_socket_path(state_dir: &Path) -> PathBuf {
    let candidate = state_dir.join("mxdpi.sock");

    // Unix `sockaddr_un.sun_path` is 104 bytes on macOS / 108 on Linux.
    if candidate.as_os_str().len() <= 96 {
        return candidate;
    }

    let mut hash: u64 = 0xcbf29ce484222325;
    for b in state_dir.to_string_lossy().as_bytes() {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x100000001b3);
    }

    let sock_name = format!("mxdpi-{hash:016x}.sock");
    if let Some(runtime_dir) = std::env::var_os("XDG_RUNTIME_DIR")
        && !runtime_dir.is_empty()
    {
        let xdg_candidate = PathBuf::from(runtime_dir).join(&sock_name);
        if xdg_candidate.as_os_str().len() <= 96 {
            return xdg_candidate;
        }
    }

    PathBuf::from("/tmp")
        .join(format!("mxdpi-{}", sanitize_user_segment()))
        .join(sock_name)
}

fn dispatch_ipc_request(
    req: IpcRequest,
    cmd_tx: &Sender<CommandRequest>,
    on_open_settings: Option<&OpenSettingsCallback>,
) -> IpcResponse {
    if let IpcRequest::OpenSettings = req {
        return match on_open_settings {
            Some(cb) => match cb() {
                Ok(()) => IpcResponse::Ok,
                Err(e) => IpcResponse::Error(e),
            },
            None => IpcResponse::Error(
                "settings window is only available when running in tray mode".into(),
            ),
        };
    }

    let command = match req {
        IpcRequest::Status => Command::GetSnapshot,
        IpcRequest::SetDpi { dpi, persist } => Command::SetDpi { dpi, persist },
        IpcRequest::CyclePreset => Command::CyclePreset,
        IpcRequest::UpdatePresets(p) => Command::UpdatePresets(p),
        IpcRequest::SetButtonCycle(b) => Command::SetButtonCycle(b),
        IpcRequest::SetAutoRestore(b) => Command::SetAutoRestore(b),
        IpcRequest::SetShowNotifications(b) => Command::SetShowNotifications(b),
        IpcRequest::Refresh => Command::Refresh,
        IpcRequest::Reconnect => Command::Reconnect,
        IpcRequest::Shutdown => Command::Shutdown,
        IpcRequest::OpenSettings => unreachable!(),
    };

    let (reply_tx, reply_rx) = mpsc::channel();
    if cmd_tx
        .send(CommandRequest {
            command,
            reply: Some(reply_tx),
        })
        .is_err()
    {
        return IpcResponse::Error("engine worker is not accepting commands".into());
    }

    match reply_rx.recv_timeout(IPC_TIMEOUT) {
        Ok(CommandOutcome::Ack(snap)) => IpcResponse::Snapshot(Box::new(snap)),
        Ok(CommandOutcome::DpiApplied { outcome, snapshot }) => IpcResponse::DpiApplied {
            outcome,
            snapshot: Box::new(snapshot),
        },
        Ok(CommandOutcome::Error(msg)) => IpcResponse::Error(msg),
        Err(_) => IpcResponse::Error("engine command timed out".into()),
    }
}

#[cfg(unix)]
mod platform_ipc {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::{UnixListener, UnixStream};

    use tracing::debug;

    use super::*;

    pub struct ServerGuard {
        stop: Arc<AtomicBool>,
        socket_path: PathBuf,
        join: Option<JoinHandle<()>>,
    }

    impl ServerGuard {
        pub fn start(
            state_dir: &Path,
            cmd_tx: Sender<CommandRequest>,
            on_open_settings: Option<OpenSettingsCallback>,
        ) -> Result<Self, IpcError> {
            let socket_path = unix_socket_path(state_dir);
            if let Some(parent) = socket_path.parent()
                && !parent.as_os_str().is_empty()
            {
                fs::create_dir_all(parent)?;
                if parent.parent() == Some(Path::new("/tmp"))
                    && parent
                        .file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.starts_with("mxdpi-"))
                {
                    let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
                }
            }
            if socket_path.exists() {
                let _ = fs::remove_file(&socket_path);
            }

            let listener = UnixListener::bind(&socket_path)?;
            let _ = fs::set_permissions(&socket_path, fs::Permissions::from_mode(0o600));
            listener.set_nonblocking(true)?;

            let stop = Arc::new(AtomicBool::new(false));
            let stop_c = stop.clone();
            let sock_c = socket_path.clone();

            let join = thread::Builder::new()
                .name("mxdpi-ipc".into())
                .spawn(move || {
                    while !stop_c.load(Ordering::Relaxed) {
                        match listener.accept() {
                            Ok((stream, _)) => {
                                handle_unix_stream(stream, &cmd_tx, on_open_settings.as_ref());
                            }
                            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                                thread::sleep(Duration::from_millis(40));
                            }
                            Err(e) => {
                                warn!(path = %sock_c.display(), error = %e, "IPC accept error");
                                thread::sleep(Duration::from_millis(100));
                            }
                        }
                    }
                })?;

            Ok(Self {
                stop,
                socket_path,
                join: Some(join),
            })
        }

        pub fn stop(mut self) {
            self.stop_inner();
        }

        fn stop_inner(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(handle) = self.join.take() {
                let _ = handle.join();
            }
            if self.socket_path.exists() {
                let _ = fs::remove_file(&self.socket_path);
            }
        }
    }

    impl Drop for ServerGuard {
        fn drop(&mut self) {
            self.stop_inner();
        }
    }

    fn handle_unix_stream(
        mut stream: UnixStream,
        cmd_tx: &Sender<CommandRequest>,
        on_open_settings: Option<&OpenSettingsCallback>,
    ) {
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_read_timeout(Some(IPC_TIMEOUT));
        let _ = stream.set_write_timeout(Some(IPC_TIMEOUT));

        let resp = match read_bounded_line(&stream) {
            Ok(Some(line)) => match serde_json::from_str::<IpcRequest>(&line) {
                Ok(req) => dispatch_ipc_request(req, cmd_tx, on_open_settings),
                Err(e) => IpcResponse::Error(format!("invalid IPC request: {e}")),
            },
            Ok(None) => return,
            Err(e) => IpcResponse::Error(format!("invalid IPC request: {e}")),
        };

        if let Ok(mut json) = serde_json::to_string(&resp) {
            json.push('\n');
            if let Err(e) = stream.write_all(json.as_bytes()) {
                debug!(error = %e, "failed writing IPC response");
            }
        }
    }

    pub fn send_request(state_dir: &Path, req: &IpcRequest) -> Result<IpcResponse, IpcError> {
        let socket_path = unix_socket_path(state_dir);
        if !socket_path.exists() {
            return Err(IpcError::NotRunning);
        }

        let mut stream = match UnixStream::connect(&socket_path) {
            Ok(s) => s,
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound
                ) =>
            {
                return Err(IpcError::NotRunning);
            }
            Err(e) => return Err(IpcError::Io(e)),
        };

        stream.set_read_timeout(Some(IPC_TIMEOUT))?;
        stream.set_write_timeout(Some(IPC_TIMEOUT))?;

        let mut json = serde_json::to_string(req)?;
        json.push('\n');
        stream.write_all(json.as_bytes())?;
        stream.flush()?;

        let line = match read_bounded_line(stream) {
            Ok(Some(l)) => l,
            Ok(None) => return Err(IpcError::NotRunning),
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                ) =>
            {
                return Err(IpcError::Timeout);
            }
            Err(e) => return Err(IpcError::Io(e)),
        };
        Ok(serde_json::from_str(&line)?)
    }
}

#[cfg(windows)]
mod platform_ipc {
    use std::sync::atomic::AtomicUsize;

    use interprocess::local_socket::prelude::*;
    use interprocess::local_socket::{GenericNamespaced, ListenerOptions, Name};

    use super::*;

    const MAX_CONCURRENT_IPC_HANDLERS: usize = 8;

    struct ActiveHandlerGuard(Arc<AtomicUsize>);

    impl Drop for ActiveHandlerGuard {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::AcqRel);
        }
    }

    fn pipe_name(state_dir: &Path) -> Result<Name<'static>, IpcError> {
        let user = std::env::var("USERNAME").unwrap_or_else(|_| "user".into());
        let mut hash: u64 = 0xcbf29ce484222325;
        for b in state_dir.to_string_lossy().as_bytes() {
            hash ^= u64::from(*b);
            hash = hash.wrapping_mul(0x100000001b3);
        }
        let clean_user: String = user
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
            .collect();
        let raw = format!("mxdpi-{clean_user}-{hash:08x}.sock");
        raw.to_ns_name::<GenericNamespaced>()
            .map_err(|e| IpcError::Io(std::io::Error::new(std::io::ErrorKind::InvalidInput, e)))
    }

    fn handle_windows_stream(
        mut stream: LocalSocketStream,
        cmd_tx: &Sender<CommandRequest>,
        on_open_settings: Option<&OpenSettingsCallback>,
    ) {
        let resp = match read_bounded_line(&stream) {
            Ok(Some(line)) => match serde_json::from_str::<IpcRequest>(&line) {
                Ok(req) => dispatch_ipc_request(req, cmd_tx, on_open_settings),
                Err(e) => IpcResponse::Error(format!("invalid IPC request: {e}")),
            },
            Ok(None) => return,
            Err(e) => IpcResponse::Error(format!("invalid IPC request: {e}")),
        };
        if let Ok(mut json) = serde_json::to_string(&resp) {
            json.push('\n');
            let _ = stream.write_all(json.as_bytes());
            let _ = stream.flush();
        }
    }

    pub struct ServerGuard {
        stop: Arc<AtomicBool>,
        state_dir: PathBuf,
        join: Option<JoinHandle<()>>,
    }

    impl ServerGuard {
        pub fn start(
            state_dir: &Path,
            cmd_tx: Sender<CommandRequest>,
            on_open_settings: Option<OpenSettingsCallback>,
        ) -> Result<Self, IpcError> {
            let name = pipe_name(state_dir)?;
            let listener = ListenerOptions::new().name(name).create_sync()?;
            listener
                .set_nonblocking(interprocess::local_socket::ListenerNonblockingMode::Accept)?;

            let stop = Arc::new(AtomicBool::new(false));
            let stop_c = stop.clone();
            let active_handlers = Arc::new(AtomicUsize::new(0));

            let join = thread::Builder::new()
                .name("mxdpi-ipc".into())
                .spawn(move || {
                    while !stop_c.load(Ordering::Relaxed) {
                        match listener.accept() {
                            Ok(stream) => {
                                if stop_c.load(Ordering::Relaxed) {
                                    break;
                                }
                                if active_handlers
                                    .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                                        (n < MAX_CONCURRENT_IPC_HANDLERS).then_some(n + 1)
                                    })
                                    .is_err()
                                {
                                    warn!(
                                        "Windows IPC concurrency limit reached; dropping connection"
                                    );
                                    drop(stream);
                                    continue;
                                }
                                let guard = ActiveHandlerGuard(active_handlers.clone());
                                let cmd_tx_c = cmd_tx.clone();
                                let on_open_c = on_open_settings.clone();
                                let _ = thread::Builder::new().name("mxdpi-ipc-req".into()).spawn(
                                    move || {
                                        let _guard = guard;
                                        handle_windows_stream(
                                            stream,
                                            &cmd_tx_c,
                                            on_open_c.as_ref(),
                                        );
                                    },
                                );
                            }
                            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                                thread::sleep(Duration::from_millis(40));
                            }
                            Err(e) => {
                                warn!(error = %e, "Windows IPC accept error");
                                thread::sleep(Duration::from_millis(100));
                            }
                        }
                    }
                })?;

            Ok(Self {
                stop,
                state_dir: state_dir.to_path_buf(),
                join: Some(join),
            })
        }

        pub fn stop(mut self) {
            self.stop_inner();
        }

        fn stop_inner(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            // Wake nonblocking/blocking accept if needed by making a dummy connect
            if let Ok(name) = pipe_name(&self.state_dir) {
                let _ = LocalSocketStream::connect(name);
            }
            if let Some(handle) = self.join.take() {
                let _ = handle.join();
            }
        }
    }

    impl Drop for ServerGuard {
        fn drop(&mut self) {
            self.stop_inner();
        }
    }

    pub fn send_request(state_dir: &Path, req: &IpcRequest) -> Result<IpcResponse, IpcError> {
        let name = pipe_name(state_dir)?;
        let mut stream = match LocalSocketStream::connect(name) {
            Ok(s) => s,
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                ) =>
            {
                return Err(IpcError::NotRunning);
            }
            Err(e) => return Err(IpcError::Io(e)),
        };

        let mut json = serde_json::to_string(req)?;
        json.push('\n');
        stream.write_all(json.as_bytes())?;
        stream.flush()?;

        let line = match read_bounded_line(stream) {
            Ok(Some(l)) => l,
            Ok(None) => return Err(IpcError::NotRunning),
            Err(e) => return Err(IpcError::Io(e)),
        };
        Ok(serde_json::from_str(&line)?)
    }
}

/// Active local IPC server handle; cleans up socket/thread on drop.
pub struct IpcServer {
    inner: platform_ipc::ServerGuard,
}

impl IpcServer {
    pub fn start(
        state_dir: &Path,
        cmd_tx: Sender<CommandRequest>,
        on_open_settings: Option<OpenSettingsCallback>,
    ) -> Result<Self, IpcError> {
        Ok(Self {
            inner: platform_ipc::ServerGuard::start(state_dir, cmd_tx, on_open_settings)?,
        })
    }

    pub fn stop(self) {
        self.inner.stop();
    }
}

/// Send a single request to the currently running MX DPI Manager engine.
pub fn send_ipc_request(state_dir: &Path, req: &IpcRequest) -> Result<IpcResponse, IpcError> {
    platform_ipc::send_request(state_dir, req)
}
