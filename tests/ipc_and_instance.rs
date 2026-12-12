use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use mx_dpi_manager::config::ConfigStore;
use mx_dpi_manager::controller::state::ConnectionState;
use mx_dpi_manager::controller::worker::{HidWorker, WorkerOptions};
use mx_dpi_manager::hidpp::HidppError;
use mx_dpi_manager::hidpp::discovery::TransportEnumerator;
use mx_dpi_manager::hidpp::features::dpi::SetDpiOutcome;
use mx_dpi_manager::hidpp::packet::{
    CID_TOP_BUTTON_DPI, FEATURE_ADJUSTABLE_DPI, FEATURE_DEVICE_NAME, FEATURE_FEATURE_SET,
    FEATURE_REPROG_CONTROLS_V4, FEATURE_UNIFIED_BATTERY, REPORT_LONG,
};
use mx_dpi_manager::hidpp::transport::mock::MockTransport;
use mx_dpi_manager::hidpp::transport::{SystemClock, TransportId};
use mx_dpi_manager::instance::{InstanceError, InstanceLock, SettingsWindowLock, is_engine_locked};
use mx_dpi_manager::ipc::{IpcError, IpcRequest, IpcResponse, IpcServer, send_ipc_request};

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base = if cfg!(unix) {
            PathBuf::from("/tmp")
        } else {
            std::env::temp_dir()
        };
        let dir = base.join(format!("mxdpi_ipc_{name}_{}_{}", std::process::id(), nanos));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &PathBuf {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn instance_lock_prevents_concurrent_acquisition_and_releases_on_drop() {
    let tmp = TempDir::new("locks");
    assert!(!is_engine_locked(tmp.path()));

    let lock1 = InstanceLock::try_acquire(tmp.path()).unwrap();
    assert!(is_engine_locked(tmp.path()));

    let err = InstanceLock::try_acquire(tmp.path()).err().unwrap();
    assert!(matches!(err, InstanceError::AlreadyRunning(_)));

    // Settings window lock is independent of engine lock
    let s1 = SettingsWindowLock::try_acquire(tmp.path()).unwrap();
    let s_err = SettingsWindowLock::try_acquire(tmp.path()).err().unwrap();
    assert!(matches!(s_err, InstanceError::SettingsAlreadyOpen(_)));

    drop(s1);
    assert!(SettingsWindowLock::try_acquire(tmp.path()).is_ok());

    drop(lock1);
    assert!(!is_engine_locked(tmp.path()));
    assert!(InstanceLock::try_acquire(tmp.path()).is_ok());
}

fn reply(dev_idx: u8, feat_idx: u8, fn_id: u8, sw_id: u8, params: &[u8]) -> Vec<u8> {
    let mut pkt = vec![0u8; 20];
    pkt[0] = REPORT_LONG;
    pkt[1] = dev_idx;
    pkt[2] = feat_idx;
    pkt[3] = ((fn_id & 0x0F) << 4) | (sw_id & 0x0F);
    for (i, &b) in params.iter().take(16).enumerate() {
        pkt[4 + i] = b;
    }
    pkt
}

#[derive(Clone)]
struct SingleMockEnumerator {
    id: TransportId,
    dpi: Arc<Mutex<u16>>,
}

impl TransportEnumerator<MockTransport> for SingleMockEnumerator {
    fn enumerate_candidates(&self) -> Result<Vec<TransportId>, HidppError> {
        Ok(vec![self.id.clone()])
    }

    fn open_transport(&self, id: &TransportId) -> Result<MockTransport, HidppError> {
        let mut m = MockTransport::new(id.path.clone(), id.product_id).with_id(id.clone());
        let dpi_arc = self.dpi.clone();
        let mut diverted = false;
        m.set_responder(move |req, reads| {
            let dev_idx = req[1];
            let feat_idx = req[2];
            let fn_id = req[3] >> 4;
            let sw_id = req[3] & 0x0F;
            let mut dpi = dpi_arc.lock().unwrap();
            match feat_idx {
                0x00 => {
                    let fid = u16::from_be_bytes([req[4], req[5]]);
                    let idx = match fid {
                        FEATURE_FEATURE_SET => 0x01,
                        FEATURE_DEVICE_NAME => 0x02,
                        FEATURE_UNIFIED_BATTERY => 0x03,
                        FEATURE_ADJUSTABLE_DPI => 0x04,
                        FEATURE_REPROG_CONTROLS_V4 => 0x05,
                        _ => 0x00,
                    };
                    reads.push_back(Ok(reply(dev_idx, 0x00, fn_id, sw_id, &[idx])));
                }
                0x02 => {
                    let name = b"MX Vertical";
                    if fn_id == 0x00 {
                        reads.push_back(Ok(reply(dev_idx, 0x02, 0x00, sw_id, &[name.len() as u8])));
                    } else {
                        let off = usize::from(req[4]).min(name.len());
                        reads.push_back(Ok(reply(dev_idx, 0x02, 0x01, sw_id, &name[off..])));
                    }
                }
                0x03 => {
                    reads.push_back(Ok(reply(
                        dev_idx,
                        0x03,
                        fn_id,
                        sw_id,
                        &[80, 0x04, 0x00, 0x00],
                    )));
                }
                0x04 => match fn_id {
                    0x01 => reads.push_back(Ok(reply(
                        dev_idx,
                        0x04,
                        0x01,
                        sw_id,
                        &[0x00, 0x01, 0x90, 0xE0, 0x32, 0x0F, 0xA0, 0x00, 0x00],
                    ))),
                    0x02 => {
                        let c = dpi.to_be_bytes();
                        let d = 1000u16.to_be_bytes();
                        reads.push_back(Ok(reply(
                            dev_idx,
                            0x04,
                            0x02,
                            sw_id,
                            &[0x00, c[0], c[1], d[0], d[1]],
                        )));
                    }
                    0x03 => {
                        *dpi = u16::from_be_bytes([req[5], req[6]]);
                        let c = dpi.to_be_bytes();
                        reads.push_back(Ok(reply(dev_idx, 0x04, 0x03, sw_id, &[0x00, c[0], c[1]])));
                    }
                    _ => {}
                },
                0x05 => match fn_id {
                    0x00 => reads.push_back(Ok(reply(dev_idx, 0x05, 0x00, sw_id, &[1]))),
                    0x01 => {
                        let cid = CID_TOP_BUTTON_DPI.to_be_bytes();
                        reads.push_back(Ok(reply(
                            dev_idx,
                            0x05,
                            0x01,
                            sw_id,
                            &[cid[0], cid[1], 0x00, 0x53, 0x20, 0x00, 0x00, 0x00, 0x00],
                        )));
                    }
                    0x02 => reads.push_back(Ok(reply(
                        dev_idx,
                        0x05,
                        0x02,
                        sw_id,
                        &[req[4], req[5], u8::from(diverted)],
                    ))),
                    0x03 => {
                        diverted = req[6] & 0x01 != 0;
                        reads.push_back(Ok(reply(dev_idx, 0x05, 0x03, sw_id, &req[4..9])));
                    }
                    _ => {}
                },
                _ => {}
            }
        });
        Ok(m)
    }
}

#[test]
fn ipc_client_talks_to_running_mock_engine_and_shuts_down() {
    let tmp = TempDir::new("server");
    assert!(matches!(
        send_ipc_request(tmp.path(), &IpcRequest::Status),
        Err(IpcError::NotRunning)
    ));

    let _lock = InstanceLock::try_acquire(tmp.path()).unwrap();
    let config_path = tmp.path().join("config.json");
    let cfg_store = ConfigStore::open_at(config_path.clone());
    let (cmd_tx, cmd_rx) = mpsc::channel();
    let ipc = IpcServer::start(tmp.path(), cmd_tx, None).unwrap();

    let id = TransportId {
        path: "usb://mock-rx".into(),
        vendor_id: 0x046D,
        product_id: 0xC52B,
        serial_number: Some("IPC1".into()),
        interface_number: 2,
        usage_page: 0xFF00,
        usage: 1,
        product_string: Some("Unifying Receiver".into()),
    };
    let dpi_state = Arc::new(Mutex::new(1000u16));
    let enumerator = SingleMockEnumerator {
        id,
        dpi: dpi_state.clone(),
    };

    let mut worker = HidWorker::new(
        enumerator,
        SystemClock,
        cfg_store,
        cmd_rx,
        None,
        WorkerOptions {
            poll_timeout: Duration::from_millis(5),
            ..WorkerOptions::default()
        },
    );

    let join = thread::spawn(move || worker.run());

    // Wait briefly until engine connects
    let mut connected = false;
    let mut last_resp = None;
    for _ in 0..40 {
        let r = send_ipc_request(tmp.path(), &IpcRequest::Status);
        if let Ok(IpcResponse::Snapshot(ref snap)) = r
            && snap.connection_state == ConnectionState::Connected
        {
            connected = true;
            break;
        }
        last_resp = Some(r);
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        connected,
        "mock worker did not reach Connected state; last_resp={last_resp:?}, sock={:?}",
        mx_dpi_manager::ipc::unix_socket_path(tmp.path())
    );

    let saved = send_ipc_request(tmp.path(), &IpcRequest::SaveStartupDpi(1600)).unwrap();
    let IpcResponse::Snapshot(snapshot) = saved else {
        panic!("unexpected startup DPI response {saved:?}");
    };
    assert_eq!(snapshot.config.current_dpi, 1600);
    assert_eq!(snapshot.desired_dpi, 1400);
    assert_eq!(*dpi_state.lock().unwrap(), 1400);

    let preference =
        send_ipc_request(tmp.path(), &IpcRequest::SetShowNotifications(false)).unwrap();
    assert!(matches!(preference, IpcResponse::Snapshot(_)));
    let saved = ConfigStore::open_at(config_path);
    assert_eq!(saved.get().current_dpi, 1600);
    assert!(!saved.get().show_notifications);

    // Set DPI via IPC
    match send_ipc_request(
        tmp.path(),
        &IpcRequest::SetDpi {
            dpi: 1800,
            persist: true,
        },
    )
    .unwrap()
    {
        IpcResponse::DpiApplied { outcome, snapshot } => {
            assert_eq!(outcome, SetDpiOutcome::Confirmed { dpi: 1800 });
            assert_eq!(snapshot.desired_dpi, 1800);
        }
        other => panic!("unexpected IPC response: {other:?}"),
    }
    assert_eq!(*dpi_state.lock().unwrap(), 1800);

    // Cycle preset via IPC: 1800 -> 2400
    match send_ipc_request(tmp.path(), &IpcRequest::CyclePreset).unwrap() {
        IpcResponse::DpiApplied { outcome, snapshot } => {
            assert_eq!(outcome, SetDpiOutcome::Confirmed { dpi: 2400 });
            assert_eq!(snapshot.desired_dpi, 2400);
        }
        other => panic!("unexpected IPC response: {other:?}"),
    }

    // Reconnect via IPC
    match send_ipc_request(tmp.path(), &IpcRequest::Reconnect).unwrap() {
        IpcResponse::Snapshot(snap) => {
            assert_eq!(snap.connection_state, ConnectionState::Connected);
        }
        other => panic!("unexpected IPC response: {other:?}"),
    }

    // Shutdown via IPC
    let _ = send_ipc_request(tmp.path(), &IpcRequest::Shutdown).unwrap();
    join.join().unwrap();
    ipc.stop();

    let _ = HashMap::<u16, u8>::new();
}

#[test]
fn unix_socket_path_respects_state_dir_and_rejects_oversized_ipc_line() {
    let tmp = TempDir::new("sock_bounds");
    #[cfg(unix)]
    {
        assert_eq!(
            mx_dpi_manager::ipc::unix_socket_path(tmp.path()),
            tmp.path().join("mxdpi.sock")
        );
        let very_long = tmp
            .path()
            .join("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        let hashed = mx_dpi_manager::ipc::unix_socket_path(&very_long);
        assert!(hashed.as_os_str().len() <= 96);
    }

    let _lock = InstanceLock::try_acquire(tmp.path()).unwrap();
    let (cmd_tx, _cmd_rx) = mpsc::channel();
    let ipc = IpcServer::start(tmp.path(), cmd_tx, None).unwrap();

    #[cfg(unix)]
    {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixStream;

        let sock = mx_dpi_manager::ipc::unix_socket_path(tmp.path());
        let mut stream = UnixStream::connect(&sock).unwrap();
        let mut huge = vec![b'a'; 17 * 1024];
        huge.push(b'\n');
        if let Err(e) = stream.write_all(&huge) {
            assert_eq!(e.kind(), std::io::ErrorKind::BrokenPipe);
        }
        let _ = stream.flush();

        let mut line = String::new();
        let mut reader = BufReader::new(stream);
        reader.read_line(&mut line).unwrap();
        let resp: IpcResponse = serde_json::from_str(&line).unwrap();
        match resp {
            IpcResponse::Error(msg) => {
                assert!(msg.contains("maximum line size"), "unexpected msg: {msg}");
            }
            other => panic!("expected Error response, got {other:?}"),
        }
    }

    ipc.stop();
}
