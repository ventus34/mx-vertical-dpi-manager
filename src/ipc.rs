//! Minimal local IPC (Unix domain socket on Unix, user-scoped named pipe on Windows)
//! allowing CLI commands and the on-demand settings UI to communicate with the single running engine.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{self, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime};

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

    #[error(
        "the running MX DPI Manager uses an older IPC protocol. Restart the background engine after updating"
    )]
    IncompatibleEngine,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum IpcRequest {
    Status,
    SetDpi { dpi: u16, persist: bool },
    SaveStartupDpi(u16),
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
    DpiDeferred(Box<EngineSnapshot>),
    Ok,
    Error(String),
}

pub type OpenSettingsCallback = Arc<dyn Fn() -> Result<(), String> + Send + Sync>;

#[derive(Deserialize, Serialize)]
#[serde(untagged)]
enum WireRequest {
    Timed {
        request: IpcRequest,
        expires_at: SystemTime,
    },
    Legacy(IpcRequest),
}

impl WireRequest {
    fn new(request: &IpcRequest, timeout: Duration) -> Self {
        Self::Timed {
            request: request.clone(),
            expires_at: SystemTime::now() + timeout,
        }
    }

    fn into_request(self, server_deadline: Instant) -> (IpcRequest, Instant) {
        match self {
            Self::Timed {
                request,
                expires_at,
            } => {
                // Both processes run on this host. Translate the wire deadline into
                // monotonic time and also enforce the server's own time budget.
                let now = Instant::now();
                let remaining = expires_at
                    .duration_since(SystemTime::now())
                    .unwrap_or_default();
                let deadline = now + remaining.min(server_deadline.saturating_duration_since(now));
                (request, deadline)
            }
            Self::Legacy(request) => (request, server_deadline),
        }
    }
}

fn validate_line(line: String) -> io::Result<Option<String>> {
    if (line.len() as u64) >= MAX_IPC_LINE_BYTES && !line.ends_with('\n') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "IPC message exceeds maximum line size",
        ));
    }
    Ok((!line.trim().is_empty()).then_some(line))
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
    request: WireRequest,
    cmd_tx: &Sender<CommandRequest>,
    on_open_settings: Option<&OpenSettingsCallback>,
    server_deadline: Instant,
) -> IpcResponse {
    let (req, deadline) = request.into_request(server_deadline);
    if Instant::now() >= deadline {
        return IpcResponse::Error("IPC request timed out".into());
    }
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
        IpcRequest::SaveStartupDpi(dpi) => Command::SaveStartupDpi(dpi),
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
            deadline: Some(deadline),
        })
        .is_err()
    {
        return IpcResponse::Error("engine worker is not accepting commands".into());
    }

    match reply_rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        Ok(CommandOutcome::Ack(snap)) => IpcResponse::Snapshot(Box::new(snap)),
        Ok(CommandOutcome::DpiApplied { outcome, snapshot }) => IpcResponse::DpiApplied {
            outcome,
            snapshot: Box::new(snapshot),
        },
        Ok(CommandOutcome::DpiDeferred(snapshot)) => IpcResponse::DpiDeferred(Box::new(snapshot)),
        Ok(CommandOutcome::Error(msg)) => IpcResponse::Error(msg),
        Err(mpsc::RecvTimeoutError::Timeout) => {
            IpcResponse::Error("engine command timed out".into())
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            IpcResponse::Error("engine worker stopped before answering".into())
        }
    }
}

#[cfg(unix)]
mod platform_ipc {
    use std::fs;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::sync::atomic::{AtomicBool, Ordering};

    use tracing::debug;

    use super::*;

    fn read_bounded_line(reader: impl Read) -> io::Result<Option<String>> {
        let mut limited = BufReader::new(reader.take(MAX_IPC_LINE_BYTES));
        let mut line = String::new();
        limited.read_line(&mut line)?;
        validate_line(line)
    }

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
        let deadline = Instant::now() + IPC_TIMEOUT;
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_read_timeout(Some(IPC_TIMEOUT));
        let _ = stream.set_write_timeout(Some(IPC_TIMEOUT));

        let resp = match read_bounded_line(&stream) {
            Ok(Some(line)) => match serde_json::from_str(&line) {
                Ok(req) => dispatch_ipc_request(req, cmd_tx, on_open_settings, deadline),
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
        let request = WireRequest::new(req, IPC_TIMEOUT);
        let deadline = Instant::now() + IPC_TIMEOUT;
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

        let mut json = serde_json::to_string(&request)?;
        json.push('\n');
        stream.set_write_timeout(Some(remaining_time(deadline)?))?;
        stream.write_all(json.as_bytes())?;
        stream.flush()?;

        stream.set_read_timeout(Some(remaining_time(deadline)?))?;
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

    fn remaining_time(deadline: Instant) -> Result<Duration, IpcError> {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            Err(IpcError::Timeout)
        } else {
            Ok(remaining)
        }
    }
}

#[cfg(windows)]
mod platform_ipc {
    use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeServer, ServerOptions};
    use tokio::runtime::{Builder, Runtime};
    use tokio::sync::oneshot;
    use tokio::task::{JoinSet, spawn_blocking};
    use tokio::time;
    use tracing::debug;
    use windows_sys::Win32::Foundation::ERROR_PIPE_BUSY;

    use super::*;

    const MAX_CONCURRENT_IPC_HANDLERS: usize = 8;

    fn pipe_path(state_dir: &Path) -> String {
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
        format!(r"\\.\pipe\mxdpi-{clean_user}-{hash:08x}.sock")
    }

    fn runtime() -> io::Result<Runtime> {
        Builder::new_current_thread().enable_all().build()
    }

    fn create_listener(path: &str, first_instance: bool) -> io::Result<NamedPipeServer> {
        ServerOptions::new()
            .first_pipe_instance(first_instance)
            .in_buffer_size(MAX_IPC_LINE_BYTES as u32)
            .out_buffer_size(MAX_IPC_LINE_BYTES as u32)
            .create(path)
    }

    async fn read_bounded_line(reader: impl AsyncRead + Unpin) -> io::Result<Option<String>> {
        let mut limited = BufReader::new(reader.take(MAX_IPC_LINE_BYTES));
        let mut line = String::new();
        limited.read_line(&mut line).await?;
        validate_line(line)
    }

    async fn handle_stream(
        mut stream: NamedPipeServer,
        cmd_tx: Sender<CommandRequest>,
        on_open_settings: Option<OpenSettingsCallback>,
        timeout: Duration,
    ) {
        let deadline = time::Instant::now() + timeout;
        let result = time::timeout_at(deadline, async {
            let response = match read_bounded_line(&mut stream).await {
                Ok(Some(line)) => match serde_json::from_str(&line) {
                    Ok(request) => spawn_blocking(move || {
                        dispatch_ipc_request(
                            request,
                            &cmd_tx,
                            on_open_settings.as_ref(),
                            deadline.into_std(),
                        )
                    })
                    .await
                    .map_err(io::Error::other)?,
                    Err(error) => IpcResponse::Error(format!("invalid IPC request: {error}")),
                },
                Ok(None) => return Ok(()),
                Err(error) => IpcResponse::Error(format!("invalid IPC request: {error}")),
            };
            let mut json = serde_json::to_string(&response)?;
            json.push('\n');
            stream.write_all(json.as_bytes()).await?;

            // Keep the response available until the client closes or the deadline expires.
            let _ = stream.read(&mut [0]).await;
            Ok::<(), IpcError>(())
        })
        .await;
        if let Ok(Err(error)) = result {
            debug!(%error, "Windows IPC exchange failed");
        }
    }

    pub struct ServerGuard {
        stop: Option<oneshot::Sender<()>>,
        join: Option<JoinHandle<()>>,
    }

    impl ServerGuard {
        pub fn start(
            state_dir: &Path,
            cmd_tx: Sender<CommandRequest>,
            on_open_settings: Option<OpenSettingsCallback>,
        ) -> Result<Self, IpcError> {
            let path = pipe_path(state_dir);
            let runtime = runtime()?;
            let listener = {
                let _guard = runtime.enter();
                create_listener(&path, true)?
            };
            let (stop, mut shutdown) = oneshot::channel();

            let join = thread::Builder::new()
                .name("mxdpi-ipc".into())
                .spawn(move || {
                    runtime.block_on(async move {
                        let mut listener = listener;
                        let mut handlers = JoinSet::new();
                        loop {
                            tokio::select! {
                                biased;
                                _ = &mut shutdown => break,
                                _ = handlers.join_next(), if !handlers.is_empty() => {}
                                result = listener.connect(), if handlers.len() < MAX_CONCURRENT_IPC_HANDLERS => {
                                    // Publish a fresh pipe instance before dispatching this connection.
                                    let next = match create_listener(&path, false) {
                                        Ok(next) => next,
                                        Err(error) => {
                                            warn!(%error, "failed to create Windows IPC listener");
                                            break;
                                        }
                                    };
                                    let stream = std::mem::replace(&mut listener, next);
                                    if let Err(error) = result {
                                        debug!(%error, "Windows IPC accept failed");
                                    } else {
                                        handlers.spawn(handle_stream(
                                            stream,
                                            cmd_tx.clone(),
                                            on_open_settings.clone(),
                                            IPC_TIMEOUT,
                                        ));
                                    }
                                }
                            }
                        }
                        drop(listener);
                        // Let a request that triggered shutdown receive its response.
                        while handlers.join_next().await.is_some() {}
                    });
                    runtime.shutdown_background();
                })?;

            Ok(Self {
                stop: Some(stop),
                join: Some(join),
            })
        }

        pub fn stop(mut self) {
            self.stop_inner();
        }

        fn stop_inner(&mut self) {
            if let Some(stop) = self.stop.take() {
                let _ = stop.send(());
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

    async fn exchange_request(path: &str, request: &WireRequest) -> Result<IpcResponse, IpcError> {
        let mut stream = loop {
            match ClientOptions::new().open(path) {
                Ok(stream) => break stream,
                Err(error) if error.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) => {
                    time::sleep(Duration::from_millis(20)).await;
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                    ) =>
                {
                    return Err(IpcError::NotRunning);
                }
                Err(error) => return Err(error.into()),
            }
        };
        let mut json = serde_json::to_string(request)?;
        json.push('\n');
        stream.write_all(json.as_bytes()).await?;

        let line = read_bounded_line(stream)
            .await?
            .ok_or(IpcError::NotRunning)?;
        Ok(serde_json::from_str(&line)?)
    }

    async fn request_with_timeout(
        path: &str,
        request: &IpcRequest,
        timeout: Duration,
    ) -> Result<IpcResponse, IpcError> {
        let request = WireRequest::new(request, timeout);
        time::timeout(timeout, exchange_request(path, &request))
            .await
            .map_err(|_| IpcError::Timeout)?
    }

    pub fn send_request(state_dir: &Path, request: &IpcRequest) -> Result<IpcResponse, IpcError> {
        let path = pipe_path(state_dir);
        runtime()?.block_on(request_with_timeout(&path, request, IPC_TIMEOUT))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn test_pipe_path(case: &str) -> String {
            pipe_path(&std::env::temp_dir().join(format!("mxdpi-{case}-{}", std::process::id())))
        }

        #[tokio::test]
        async fn client_timeout_includes_reading_the_response() {
            let path = test_pipe_path("response-timeout");
            let mut listener = create_listener(&path, true).unwrap();
            let server = tokio::spawn(async move {
                listener.connect().await.unwrap();
                let request = read_bounded_line(&mut listener).await.unwrap().unwrap();
                assert!(matches!(
                    serde_json::from_str(&request),
                    Ok(WireRequest::Timed {
                        request: IpcRequest::Status,
                        ..
                    })
                ));
                // Leave the connection open until the test client reaches its deadline.
                let _ = listener.read(&mut [0]).await;
            });

            let result =
                request_with_timeout(&path, &IpcRequest::Status, Duration::from_secs(1)).await;
            assert!(matches!(result, Err(IpcError::Timeout)));
            time::timeout(Duration::from_secs(3), server)
                .await
                .unwrap()
                .unwrap();
        }

        #[tokio::test]
        async fn server_releases_a_connection_after_its_read_deadline() {
            let path = test_pipe_path("request-timeout");
            let listener = create_listener(&path, true).unwrap();
            let mut client = ClientOptions::new().open(&path).unwrap();
            listener.connect().await.unwrap();
            client.write_all(b"\"Status\"").await.unwrap();
            let (commands, worker) = mpsc::channel();

            let handler = handle_stream(listener, commands, None, Duration::from_millis(50));
            time::timeout(Duration::from_secs(3), handler)
                .await
                .unwrap();
            assert!(matches!(
                worker.try_recv(),
                Err(mpsc::TryRecvError::Disconnected)
            ));
        }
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
    let response = platform_ipc::send_request(state_dir, req)?;
    // Older engines reject the timed envelope before dispatch because they
    // interpret its first field as the request's enum variant.
    if matches!(
        &response,
        IpcResponse::Error(message)
            if message.starts_with("invalid IPC request: unknown variant `request`, expected ")
    ) {
        return Err(IpcError::IncompatibleEngine);
    }
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_that_expired_before_dispatch_is_not_sent_to_the_worker() {
        let request = WireRequest::new(
            &IpcRequest::SetDpi {
                dpi: 1800,
                persist: true,
            },
            Duration::ZERO,
        );
        let (commands, worker) = mpsc::channel();
        assert!(matches!(
            dispatch_ipc_request(request, &commands, None, Instant::now() + IPC_TIMEOUT),
            IpcResponse::Error(message) if message.contains("timed out")
        ));
        assert!(matches!(worker.try_recv(), Err(mpsc::TryRecvError::Empty)));
    }

    #[test]
    fn wire_deadline_is_bounded_by_the_server_and_legacy_requests_still_parse() {
        let deadline = Instant::now() + Duration::from_secs(2);
        let request = WireRequest::new(&IpcRequest::Status, Duration::from_secs(60));
        let encoded = serde_json::to_string(&request).unwrap();
        let legacy_error = serde_json::from_str::<IpcRequest>(&encoded).unwrap_err();
        assert!(
            legacy_error
                .to_string()
                .starts_with("unknown variant `request`, expected ")
        );
        let request: WireRequest = serde_json::from_str(&encoded).unwrap();
        let (request, expires_at) = request.into_request(deadline);
        assert!(matches!(request, IpcRequest::Status));
        assert_eq!(expires_at, deadline);

        let request: WireRequest = serde_json::from_str("\"Status\"").unwrap();
        assert!(matches!(request, WireRequest::Legacy(IpcRequest::Status)));
    }

    #[cfg(unix)]
    #[test]
    fn a_timed_out_socket_request_cannot_change_dpi_after_the_worker_resumes() {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixStream;

        use crate::config::ConfigStore;
        use crate::controller::worker::{HidWorker, WorkerOptions};
        use crate::hidpp::discovery::mock::MockEnumerator;
        use crate::hidpp::transport::mock::FakeClock;

        let state = tempfile::tempdir_in("/tmp").unwrap();
        let config_path = state.path().join("config.json");
        let (commands, worker) = mpsc::channel();
        let _server = IpcServer::start(state.path(), commands, None).unwrap();
        let mut stream = UnixStream::connect(unix_socket_path(state.path())).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let request = WireRequest::new(
            &IpcRequest::SetDpi {
                dpi: 1800,
                persist: true,
            },
            Duration::from_secs(1),
        );
        writeln!(stream, "{}", serde_json::to_string(&request).unwrap()).unwrap();

        let mut line = String::new();
        BufReader::new(stream).read_line(&mut line).unwrap();
        assert!(matches!(
            serde_json::from_str(&line),
            Ok(IpcResponse::Error(message)) if message == "engine command timed out"
        ));

        let mut worker = HidWorker::new(
            MockEnumerator::new(),
            FakeClock::new(),
            ConfigStore::open_at(config_path.clone()),
            worker,
            None,
            WorkerOptions::default(),
        );
        assert!(worker.step_nonblocking());
        assert!(!config_path.exists());
        assert_eq!(worker.snapshot().desired_dpi, crate::config::DEFAULT_DPI);
    }
}
