use std::collections::{HashMap, VecDeque};
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use mx_dpi_manager::config::ConfigStore;
use mx_dpi_manager::controller::commands::{Command, CommandOutcome, CommandRequest};
use mx_dpi_manager::controller::events::EngineEvent;
use mx_dpi_manager::controller::state::{ConnectionState, DpiSyncState};
use mx_dpi_manager::controller::worker::{HidWorker, WorkerOptions};
use mx_dpi_manager::hidpp::HidppError;
use mx_dpi_manager::hidpp::discovery::mock::MockEnumerator;
use mx_dpi_manager::hidpp::features::dpi::SetDpiOutcome;
use mx_dpi_manager::hidpp::packet::{
    CID_TOP_BUTTON_DPI, FEATURE_ADJUSTABLE_DPI, FEATURE_DEVICE_NAME, FEATURE_FEATURE_SET,
    FEATURE_REPROG_CONTROLS_V4, FEATURE_UNIFIED_BATTERY, REPORT_LONG,
};
use mx_dpi_manager::hidpp::transport::TransportId;
use mx_dpi_manager::hidpp::transport::mock::{FakeClock, MockTransport};

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "mxdpi_reconnect_{name}_{}_{}",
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

#[derive(Default)]
struct HardwareSim {
    current_dpi: u16,
    default_dpi: u16,
    divert_flags: u8,
    reject_dpi: Option<u16>,
    force_readback_dpi: Option<u16>,
    set_dpi_calls: Vec<u16>,
    pending_events: VecDeque<Result<Vec<u8>, HidppError>>,
}

fn make_mouse_transport(
    id: TransportId,
    clock: FakeClock,
    hw: Arc<Mutex<HardwareSim>>,
) -> MockTransport {
    let mut m = MockTransport::new(id.path.clone(), id.product_id)
        .with_id(id)
        .with_clock(clock);
    m.set_responder(move |req, reads| {
        let dev_idx = req[1];
        let feat_idx = req[2];
        let fn_id = req[3] >> 4;
        let sw_id = req[3] & 0x0F;
        let mut s = hw.lock().unwrap();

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
                    &[90, 0x08, 0x00, 0x00],
                )));
            }
            0x04 => match fn_id {
                0x01 => {
                    reads.push_back(Ok(reply(
                        dev_idx,
                        0x04,
                        0x01,
                        sw_id,
                        &[0x00, 0x01, 0x90, 0xE0, 0x32, 0x0F, 0xA0, 0x00, 0x00],
                    )));
                }
                0x02 => {
                    let reported = s.force_readback_dpi.unwrap_or(s.current_dpi);
                    let c = reported.to_be_bytes();
                    let d = s.default_dpi.to_be_bytes();
                    reads.push_back(Ok(reply(
                        dev_idx,
                        0x04,
                        0x02,
                        sw_id,
                        &[0x00, c[0], c[1], d[0], d[1]],
                    )));
                }
                0x03 => {
                    let req_dpi = u16::from_be_bytes([req[5], req[6]]);
                    s.set_dpi_calls.push(req_dpi);
                    if s.reject_dpi != Some(req_dpi) {
                        s.current_dpi = req_dpi;
                    }
                    reads.push_back(Ok(reply(
                        dev_idx,
                        0x04,
                        0x03,
                        sw_id,
                        &[0x00, 0x00, 0x00], // MX Vertical returns 0x0000 on ACK
                    )));
                }
                _ => {}
            },
            0x05 => match fn_id {
                0x00 => reads.push_back(Ok(reply(dev_idx, 0x05, 0x00, sw_id, &[1]))),
                0x01 => {
                    let cid_b = CID_TOP_BUTTON_DPI.to_be_bytes();
                    reads.push_back(Ok(reply(
                        dev_idx,
                        0x05,
                        0x01,
                        sw_id,
                        &[cid_b[0], cid_b[1], 0x00, 0x53, 0x20, 0x00, 0x00, 0x00, 0x00],
                    )));
                }
                0x03 => {
                    s.divert_flags = req[6];
                    reads.push_back(Ok(reply(dev_idx, 0x05, 0x03, sw_id, &req[4..9])));
                }
                _ => {}
            },
            _ => {}
        }

        while let Some(evt) = s.pending_events.pop_front() {
            reads.push_back(evt);
        }
    });
    m
}

#[test]
fn engine_lifecycle_no_device_wake_reset_button_cycle_and_reconnect() {
    let tmp = TempDir::new("lifecycle");
    let cfg_path = tmp.path("config.json");
    let store = ConfigStore::open_at(cfg_path.clone());

    let clock = FakeClock::new();
    let enumerator = MockEnumerator::new();
    let (_cmd_tx, _cmd_rx) = mpsc::channel::<CommandRequest>();
    let (evt_tx, _evt_rx) = mpsc::channel();

    let mut worker = HidWorker::new(
        enumerator,
        clock.clone(),
        store,
        _cmd_rx,
        Some(evt_tx),
        WorkerOptions::default(),
    );

    // 1. Start with NO devices connected -> starts cleanly in Disconnected/Reconnecting
    assert!(worker.step_nonblocking());
    assert_eq!(
        worker.snapshot().connection_state,
        ConnectionState::Disconnected
    );
    assert!(worker.snapshot().device.is_none());

    // Advance past 1s backoff -> second attempt transitions to Reconnecting
    clock.advance(Duration::from_secs(2));
    assert!(worker.step_nonblocking());
    assert_eq!(
        worker.snapshot().connection_state,
        ConnectionState::Reconnecting
    );

    // 2. Now connect an MX Vertical at 1000 DPI (desired is 1400)
    let id = TransportId {
        path: "bt://mx-vertical".into(),
        vendor_id: 0x046D,
        product_id: 0xB020,
        serial_number: None,
        interface_number: 0,
        usage_page: 0xFF43,
        usage: 1,
        product_string: Some("MX Vertical".into()),
    };
    let hw = Arc::new(Mutex::new(HardwareSim {
        current_dpi: 1000,
        default_dpi: 1000,
        ..Default::default()
    }));

    // Re-create worker sharing an Arc<MockEnumerator>-like wrapper via interior mutability:
    // Actually we can build a shared-state enumerator or send Reconnect once registered.
    // Let's test via SharedMockEnumerator!
    drop(worker);
    let shared_enum = SharedEnumerator::default();
    let (cmd_tx, cmd_rx) = mpsc::channel();
    let (evt_tx, evt_rx) = mpsc::channel();
    let mut worker = HidWorker::new(
        shared_enum.clone(),
        clock.clone(),
        ConfigStore::open_at(cfg_path.clone()),
        cmd_rx,
        Some(evt_tx),
        WorkerOptions::default(),
    );

    assert!(worker.step_nonblocking());
    assert_eq!(
        worker.snapshot().connection_state,
        ConnectionState::Disconnected
    );

    let id_c = id.clone();
    let clk_c = clock.clone();
    let hw_c = hw.clone();
    shared_enum.register(id.clone(), move || {
        Ok(make_mouse_transport(
            id_c.clone(),
            clk_c.clone(),
            hw_c.clone(),
        ))
    });

    clock.advance(Duration::from_secs(2));
    assert!(worker.step_nonblocking());
    assert_eq!(
        worker.snapshot().connection_state,
        ConnectionState::Connected
    );
    assert_eq!(worker.snapshot().desired_dpi, 1400);
    assert_eq!(worker.snapshot().dpi_sync_state, DpiSyncState::Confirmed);
    assert_eq!(hw.lock().unwrap().current_dpi, 1400);
    assert_eq!(hw.lock().unwrap().divert_flags, 0x03); // divert | dvalid

    // Drain initial events
    while evt_rx.try_recv().is_ok() {}

    // 3. Simulate wake/sleep hardware reset back to 1000 DPI:
    // Reconciliation MUST restore 1400 DPI without advancing to 1800 or notifying user!
    hw.lock().unwrap().current_dpi = 1000;
    hw.lock().unwrap().divert_flags = 0x00;
    clock.advance(Duration::from_secs(3));
    assert!(worker.step_nonblocking());
    assert_eq!(hw.lock().unwrap().current_dpi, 1400);
    assert_eq!(worker.snapshot().desired_dpi, 1400);
    assert_eq!(hw.lock().unwrap().divert_flags, 0x03);

    while let Ok(evt) = evt_rx.try_recv() {
        if let EngineEvent::DpiChanged { notify_user, .. } = evt {
            assert!(
                !notify_user,
                "wake/reset reconciliation must not notify user"
            );
        }
    }

    // 4. Simulate diverted top button press, held repeat, and release:
    // Must advance strictly ONCE from 1400 -> 1800 and persist 1800!
    {
        let mut s = hw.lock().unwrap();
        // Press 0x00FD (feat_idx 0x05, event 0, sw 0)
        s.pending_events.push_back(Ok(reply(
            0xFF,
            0x05,
            0x00,
            0x00,
            &[0x00, 0xFD, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00],
        )));
        // Held repeat 0x00FD
        s.pending_events.push_back(Ok(reply(
            0xFF,
            0x05,
            0x00,
            0x00,
            &[0x00, 0xFD, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00],
        )));
        // Release all
        s.pending_events
            .push_back(Ok(reply(0xFF, 0x05, 0x00, 0x00, &[0u8; 8])));
    }
    // Trigger poll via Refresh or reconcile tick so responder pushes pending_events onto mock read queue
    let (ack_tx, ack_rx) = mpsc::channel();
    cmd_tx
        .send(CommandRequest {
            command: Command::Refresh,
            reply: Some(ack_tx),
        })
        .unwrap();
    assert!(worker.step_nonblocking()); // Refresh runs and queues events on read
    let _ = ack_rx.recv().unwrap();
    assert!(worker.step_nonblocking()); // poll_transport drains and cycles 1400 -> 1800

    let snap = worker.snapshot().clone();
    let (obs_dpi, obs_divert) = {
        let s = hw.lock().unwrap();
        (s.current_dpi, s.divert_flags)
    };
    assert_eq!(
        obs_dpi, 1800,
        "snapshot={snap:?}, divert_flags=0x{obs_divert:02X}"
    );
    assert_eq!(worker.snapshot().desired_dpi, 1800);
    let persisted = ConfigStore::open_at(cfg_path.clone());
    assert_eq!(persisted.get().current_dpi, 1800);

    let mut notified_1800 = false;
    while let Ok(evt) = evt_rx.try_recv() {
        if let EngineEvent::DpiChanged {
            dpi, notify_user, ..
        } = evt
            && dpi == 1800
            && notify_user
        {
            notified_1800 = true;
        }
    }
    assert!(notified_1800);

    // 5. Simulate SetDpi mismatch (hardware rejects 2400 and stays at 1800):
    // Must report Mismatch and NOT persist 2400 or emit notify_user!
    hw.lock().unwrap().reject_dpi = Some(2400);
    let (set_tx, set_rx) = mpsc::channel();
    cmd_tx
        .send(CommandRequest {
            command: Command::SetDpi {
                dpi: 2400,
                persist: true,
            },
            reply: Some(set_tx),
        })
        .unwrap();
    assert!(worker.step_nonblocking());
    match set_rx.recv().unwrap() {
        CommandOutcome::DpiApplied { outcome, .. } => {
            assert_eq!(
                outcome,
                SetDpiOutcome::Mismatch {
                    requested: 2400,
                    observed: 1800
                }
            );
        }
        other => panic!("unexpected outcome: {other:?}"),
    }
    assert_eq!(
        ConfigStore::open_at(cfg_path.clone()).get().current_dpi,
        1800
    );
    hw.lock().unwrap().reject_dpi = None;

    // Restore desired_dpi back to 1800 cleanly
    let (set_tx2, set_rx2) = mpsc::channel();
    cmd_tx
        .send(CommandRequest {
            command: Command::SetDpi {
                dpi: 1800,
                persist: true,
            },
            reply: Some(set_tx2),
        })
        .unwrap();
    assert!(worker.step_nonblocking());
    let _ = set_rx2.recv().unwrap();

    // 6. Coalescing: queue 1000, 1200, 1600 -> only 1600 is sent to hardware!
    hw.lock().unwrap().set_dpi_calls.clear();
    let mut rxs = Vec::new();
    for dpi in [1000, 1200, 1600] {
        let (tx, rx) = mpsc::channel();
        rxs.push(rx);
        cmd_tx
            .send(CommandRequest {
                command: Command::SetDpi { dpi, persist: true },
                reply: Some(tx),
            })
            .unwrap();
    }
    assert!(worker.step_nonblocking());
    for rx in rxs {
        let _ = rx.recv().unwrap();
    }
    assert_eq!(hw.lock().unwrap().set_dpi_calls, vec![1600]);

    // 7. Disconnect -> Reconnecting -> Reconnect restores 1600
    hw.lock()
        .unwrap()
        .pending_events
        .push_back(Err(HidppError::Disconnected("usb unplugged".into())));
    let (r_tx, r_rx) = mpsc::channel();
    cmd_tx
        .send(CommandRequest {
            command: Command::Refresh,
            reply: Some(r_tx),
        })
        .unwrap();
    assert!(worker.step_nonblocking()); // queues disconnect error on mock transport, poll hits disconnect
    let _ = r_rx.recv();
    assert_eq!(
        worker.snapshot().connection_state,
        ConnectionState::Reconnecting
    );

    hw.lock().unwrap().current_dpi = 1000; // mouse power-cycled while disconnected
    clock.advance(Duration::from_secs(2));
    assert!(worker.step_nonblocking());
    assert_eq!(
        worker.snapshot().connection_state,
        ConnectionState::Connected
    );
    assert_eq!(hw.lock().unwrap().current_dpi, 1600);

    // 8. Clean Shutdown releases button diversion (`0x02`)
    let (q_tx, q_rx) = mpsc::channel();
    cmd_tx
        .send(CommandRequest {
            command: Command::Shutdown,
            reply: Some(q_tx),
        })
        .unwrap();
    assert!(!worker.step_nonblocking());
    let _ = q_rx.recv().unwrap();
    assert_eq!(hw.lock().unwrap().divert_flags, 0x02);
}

type TransportFactory = Box<dyn FnMut() -> Result<MockTransport, HidppError> + Send>;

#[derive(Clone, Default)]
struct SharedEnumerator {
    inner: Arc<MockEnumerator>,
    factories: Arc<Mutex<HashMap<TransportId, TransportFactory>>>,
}

impl SharedEnumerator {
    fn register<F>(&self, id: TransportId, factory: F)
    where
        F: FnMut() -> Result<MockTransport, HidppError> + Send + 'static,
    {
        self.factories
            .lock()
            .unwrap()
            .insert(id.clone(), Box::new(factory));
        let _ = &self.inner;
    }
}

impl mx_dpi_manager::hidpp::discovery::TransportEnumerator<MockTransport> for SharedEnumerator {
    fn enumerate_candidates(&self) -> Result<Vec<TransportId>, HidppError> {
        Ok(self.factories.lock().unwrap().keys().cloned().collect())
    }

    fn open_transport(&self, id: &TransportId) -> Result<MockTransport, HidppError> {
        let mut guard = self.factories.lock().unwrap();
        let f = guard
            .get_mut(id)
            .ok_or_else(|| HidppError::Disconnected("not registered".into()))?;
        f()
    }
}
