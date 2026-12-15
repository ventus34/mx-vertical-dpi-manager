use std::collections::{HashMap, VecDeque};
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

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
    FEATURE_REPROG_CONTROLS_V4, FEATURE_UNIFIED_BATTERY, HIDPP10_ERROR_SUB_ID,
    HIDPP20_ERROR_FEATURE_IDX, REPORT_LONG, REPORT_SHORT,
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
    dpi_feature_index: Option<u8>,
    dpi_read_offline: bool,
    dpi_list_timeouts: usize,
    dpi_list_requests: usize,
    divert_flags: u8,
    divert_writes: usize,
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
        let dpi_feature_index = s.dpi_feature_index.unwrap_or(0x04);

        if feat_idx == 0x04 && feat_idx != dpi_feature_index {
            reads.push_back(Ok(reply(
                dev_idx,
                HIDPP20_ERROR_FEATURE_IDX,
                feat_idx >> 4,
                feat_idx & 0x0F,
                &[req[3], 0x06], // InvalidFeatureIndex
            )));
            return;
        }

        match feat_idx {
            0x00 => {
                let fid = u16::from_be_bytes([req[4], req[5]]);
                let idx = match fid {
                    FEATURE_FEATURE_SET => 0x01,
                    FEATURE_DEVICE_NAME => 0x02,
                    FEATURE_UNIFIED_BATTERY => 0x03,
                    FEATURE_ADJUSTABLE_DPI => dpi_feature_index,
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
            idx if idx == dpi_feature_index => match fn_id {
                0x01 => {
                    s.dpi_list_requests += 1;
                    if s.dpi_list_timeouts > 0 {
                        s.dpi_list_timeouts -= 1;
                        return;
                    }
                    reads.push_back(Ok(reply(
                        dev_idx,
                        idx,
                        0x01,
                        sw_id,
                        &[0x00, 0x01, 0x90, 0xE0, 0x32, 0x0F, 0xA0, 0x00, 0x00],
                    )));
                }
                0x02 => {
                    if s.dpi_read_offline {
                        return;
                    }
                    let reported = s.force_readback_dpi.unwrap_or(s.current_dpi);
                    let c = reported.to_be_bytes();
                    let d = s.default_dpi.to_be_bytes();
                    reads.push_back(Ok(reply(
                        dev_idx,
                        idx,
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
                        idx,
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
                0x02 => reads.push_back(Ok(reply(
                    dev_idx,
                    0x05,
                    0x02,
                    sw_id,
                    &[req[4], req[5], s.divert_flags & 0x01],
                ))),
                0x03 => {
                    s.divert_flags = req[6];
                    s.divert_writes += 1;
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
        .send(CommandRequest::new(Command::Refresh, Some(ack_tx)))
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
        .send(CommandRequest::new(
            Command::SetDpi {
                dpi: 2400,
                persist: true,
            },
            Some(set_tx),
        ))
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
        .send(CommandRequest::new(
            Command::SetDpi {
                dpi: 1800,
                persist: true,
            },
            Some(set_tx2),
        ))
        .unwrap();
    assert!(worker.step_nonblocking());
    let _ = set_rx2.recv().unwrap();

    // Consecutive tray requests without replies coalesce to the last selection.
    hw.lock().unwrap().set_dpi_calls.clear();
    for dpi in [1000, 1200, 1600] {
        cmd_tx
            .send(CommandRequest::new(
                Command::SetDpi { dpi, persist: true },
                None,
            ))
            .unwrap();
    }
    assert!(worker.step_nonblocking());
    assert_eq!(hw.lock().unwrap().set_dpi_calls, vec![1600]);

    // 7. Disconnect -> Reconnecting -> Reconnect restores 1600
    hw.lock()
        .unwrap()
        .pending_events
        .push_back(Err(HidppError::Disconnected("usb unplugged".into())));
    let (r_tx, r_rx) = mpsc::channel();
    cmd_tx
        .send(CommandRequest::new(Command::Refresh, Some(r_tx)))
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
        .send(CommandRequest::new(Command::Shutdown, Some(q_tx)))
        .unwrap();
    assert!(!worker.step_nonblocking());
    let _ = q_rx.recv().unwrap();
    assert_eq!(hw.lock().unwrap().divert_flags, 0x02);
}

#[test]
fn protocol_v1_offline_triggers_reconnect_and_rediverts_at_matching_dpi() {
    let tmp = TempDir::new("v1_offline");
    let cfg_path = tmp.path("config.json");
    let clock = FakeClock::new();
    let shared_enum = SharedEnumerator::default();

    let id = TransportId {
        path: "usb://rx-v1".into(),
        vendor_id: 0x046D,
        product_id: 0xC52B,
        serial_number: Some("RXV1".into()),
        interface_number: 2,
        usage_page: 0xFF00,
        usage: 2,
        product_string: Some("Unifying Receiver".into()),
    };
    let hw = Arc::new(Mutex::new(HardwareSim {
        current_dpi: 1400,
        default_dpi: 1000,
        ..Default::default()
    }));

    let offline = Arc::new(Mutex::new(false));
    let id_c = id.clone();
    let clk_c = clock.clone();
    let hw_c = hw.clone();
    let offline_c = offline.clone();
    shared_enum.register(id, move || {
        let mut m = MockTransport::new(id_c.path.clone(), id_c.product_id)
            .with_id(id_c.clone())
            .with_clock(clk_c.clone());
        let hw_inner = hw_c.clone();
        let off_inner = offline_c.clone();
        m.set_responder(move |req, reads| {
            let dev_idx = req[1];
            let feat_idx = req[2];
            let fn_id = req[3] >> 4;
            let sw_id = req[3] & 0x0F;
            if *off_inner.lock().unwrap() {
                reads.push_back(Ok(vec![
                    REPORT_SHORT,
                    dev_idx,
                    HIDPP10_ERROR_SUB_ID,
                    feat_idx,
                    req[3],
                    0x04, // ERR_RESOURCE_ERROR
                    0x00,
                ]));
                return;
            }
            let mut s = hw_inner.lock().unwrap();
            match feat_idx {
                0x00 => {
                    let fid = u16::from_be_bytes([req[4], req[5]]);
                    let idx = match fid {
                        FEATURE_DEVICE_NAME => 0x02,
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
                0x04 => match fn_id {
                    0x01 => reads.push_back(Ok(reply(
                        dev_idx,
                        0x04,
                        0x01,
                        sw_id,
                        &[0x00, 0x01, 0x90, 0xE0, 0x32, 0x0F, 0xA0, 0x00, 0x00],
                    ))),
                    0x02 => {
                        let c = s.current_dpi.to_be_bytes();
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
                        s.current_dpi = u16::from_be_bytes([req[5], req[6]]);
                        reads.push_back(Ok(reply(dev_idx, 0x04, 0x03, sw_id, &[0x00, 0x00, 0x00])));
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
                    0x02 => reads.push_back(Ok(reply(
                        dev_idx,
                        0x05,
                        0x02,
                        sw_id,
                        &[req[4], req[5], s.divert_flags & 0x01],
                    ))),
                    0x03 => {
                        s.divert_flags = req[6];
                        reads.push_back(Ok(reply(dev_idx, 0x05, 0x03, sw_id, &req[4..9])));
                    }
                    _ => {}
                },
                _ => {}
            }
        });
        Ok(m)
    });

    let (_cmd_tx, cmd_rx) = mpsc::channel();
    let mut worker = HidWorker::new(
        shared_enum,
        clock.clone(),
        ConfigStore::open_at(cfg_path),
        cmd_rx,
        None,
        WorkerOptions::default(),
    );

    assert!(worker.step_nonblocking());
    assert_eq!(
        worker.snapshot().connection_state,
        ConnectionState::Connected
    );
    assert_eq!(hw.lock().unwrap().divert_flags, 0x03);

    // Mouse sleeps on receiver slot -> ProtocolV1 error -> must enter Reconnecting
    *offline.lock().unwrap() = true;
    clock.advance(Duration::from_secs(3));
    assert!(worker.step_nonblocking());
    assert_eq!(
        worker.snapshot().connection_state,
        ConnectionState::Reconnecting
    );

    // Mouse wakes up with DPI still 1400, but volatile divert_flags cleared
    *offline.lock().unwrap() = false;
    hw.lock().unwrap().divert_flags = 0x00;
    clock.advance(Duration::from_secs(2));
    assert!(worker.step_nonblocking());
    assert_eq!(
        worker.snapshot().connection_state,
        ConnectionState::Connected
    );
    assert_eq!(hw.lock().unwrap().divert_flags, 0x03);
    assert!(worker.snapshot().last_error.is_none());
}

#[test]
fn unverified_ack_cycles_and_cli_overrides_survive_dpi_persist() {
    let tmp = TempDir::new("cli_overrides");
    let cfg_path = tmp.path("config.json");
    let clock = FakeClock::new();
    let shared_enum = SharedEnumerator::default();

    let id = TransportId {
        path: "bt://unverified".into(),
        vendor_id: 0x046D,
        product_id: 0xB020,
        serial_number: None,
        interface_number: 0,
        usage_page: 0xFF43,
        usage: 1,
        product_string: Some("MX Vertical".into()),
    };
    let readback_broken = Arc::new(Mutex::new(false));
    let id_c = id.clone();
    let clk_c = clock.clone();
    let rb_c = readback_broken.clone();
    shared_enum.register(id, move || {
        let mut m = MockTransport::new(id_c.path.clone(), id_c.product_id)
            .with_id(id_c.clone())
            .with_clock(clk_c.clone());
        let rb = rb_c.clone();
        let dpi_val = Arc::new(Mutex::new(1000u16));
        m.set_responder(move |req, reads| {
            let dev_idx = req[1];
            let feat_idx = req[2];
            let fn_id = req[3] >> 4;
            let sw_id = req[3] & 0x0F;
            match feat_idx {
                0x00 => {
                    let fid = u16::from_be_bytes([req[4], req[5]]);
                    let idx = match fid {
                        FEATURE_DEVICE_NAME => 0x02,
                        FEATURE_ADJUSTABLE_DPI => 0x04,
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
                0x04 => match fn_id {
                    0x01 => reads.push_back(Ok(reply(
                        dev_idx,
                        0x04,
                        0x01,
                        sw_id,
                        &[0x00, 0x01, 0x90, 0xE0, 0x32, 0x0F, 0xA0, 0x00, 0x00],
                    ))),
                    0x02 => {
                        if *rb.lock().unwrap() {
                            let mut err_pkt = vec![0u8; 20];
                            err_pkt[0] = REPORT_LONG;
                            err_pkt[1] = dev_idx;
                            err_pkt[2] = 0xFF;
                            err_pkt[3] = 0x04;
                            err_pkt[4] = (fn_id << 4) | sw_id;
                            err_pkt[5] = 0x07; // InvalidFunctionId -> UnverifiedAck on set_dpi
                            reads.push_back(Ok(err_pkt));
                        } else {
                            let c = dpi_val.lock().unwrap().to_be_bytes();
                            let d = 1000u16.to_be_bytes();
                            reads.push_back(Ok(reply(
                                dev_idx,
                                0x04,
                                0x02,
                                sw_id,
                                &[0x00, c[0], c[1], d[0], d[1]],
                            )));
                        }
                    }
                    0x03 => {
                        *dpi_val.lock().unwrap() = u16::from_be_bytes([req[5], req[6]]);
                        reads.push_back(Ok(reply(dev_idx, 0x04, 0x03, sw_id, &[0x00, 0x00, 0x00])));
                    }
                    _ => {}
                },
                _ => {}
            }
        });
        Ok(m)
    });

    let (cmd_tx, cmd_rx) = mpsc::channel();
    let mut worker = HidWorker::new(
        shared_enum,
        clock,
        ConfigStore::open_at(cfg_path.clone()),
        cmd_rx,
        None,
        WorkerOptions {
            override_presets: Some(vec![800, 1600, 2400]),
            override_button_cycle: Some(false),
            ..WorkerOptions::default()
        },
    );

    assert!(worker.step_nonblocking());
    assert_eq!(worker.active_config().presets, vec![800, 1600, 2400]);
    assert!(!worker.active_config().top_button_cycle);

    // Enable broken read-back so set_dpi produces UnverifiedAck
    *readback_broken.lock().unwrap() = true;

    let (tx1, rx1) = mpsc::channel();
    cmd_tx
        .send(CommandRequest::new(Command::CyclePreset, Some(tx1)))
        .unwrap();
    assert!(worker.step_nonblocking());
    match rx1.recv().unwrap() {
        CommandOutcome::DpiApplied { outcome, snapshot } => {
            assert_eq!(outcome, SetDpiOutcome::UnverifiedAck);
            assert_eq!(snapshot.desired_dpi, 1600);
        }
        other => panic!("unexpected outcome: {other:?}"),
    }

    // Second CyclePreset must advance 1600 -> 2400 instead of repeating 1600!
    let (tx2, rx2) = mpsc::channel();
    cmd_tx
        .send(CommandRequest::new(Command::CyclePreset, Some(tx2)))
        .unwrap();
    assert!(worker.step_nonblocking());
    match rx2.recv().unwrap() {
        CommandOutcome::DpiApplied { outcome, snapshot } => {
            assert_eq!(outcome, SetDpiOutcome::UnverifiedAck);
            assert_eq!(snapshot.desired_dpi, 2400);
        }
        other => panic!("unexpected outcome: {other:?}"),
    }

    // CLI session overrides (--presets, --no-button) must survive persisted DPI updates
    assert_eq!(worker.active_config().presets, vec![800, 1600, 2400]);
    assert!(!worker.active_config().top_button_cycle);
    let disk_cfg = ConfigStore::open_at(cfg_path);
    assert_eq!(disk_cfg.get().current_dpi, 2400);
    assert_eq!(disk_cfg.get().presets, vec![1000, 1400, 1800, 2400]);
    assert!(disk_cfg.get().top_button_cycle);
}

type TestWorker = HidWorker<MockEnumerator, MockTransport, FakeClock>;

struct ConnectedWorker {
    temp: TempDir,
    clock: FakeClock,
    worker: TestWorker,
    commands: mpsc::Sender<CommandRequest>,
    hardware: Arc<Mutex<HardwareSim>>,
}

impl ConnectedWorker {
    fn new(case: &str, options: WorkerOptions) -> Self {
        Self::with_hardware(case, options, HardwareSim::default())
    }

    fn with_hardware(case: &str, options: WorkerOptions, hardware: HardwareSim) -> Self {
        let temp = TempDir::new(case);
        let clock = FakeClock::new();
        let enumerator = MockEnumerator::new();
        let hardware = Arc::new(Mutex::new(HardwareSim {
            current_dpi: 1400,
            default_dpi: 1000,
            ..hardware
        }));
        let id = TransportId {
            path: "bt://mock-mx-vertical".into(),
            vendor_id: 0x046D,
            product_id: 0xB020,
            serial_number: None,
            interface_number: 0,
            usage_page: 0xFF43,
            usage: 1,
            product_string: Some("MX Vertical".into()),
        };
        let sim_clock = clock.clone();
        let sim_hardware = hardware.clone();
        enumerator.register_transport(id.clone(), move || {
            Ok(make_mouse_transport(
                id.clone(),
                sim_clock.clone(),
                sim_hardware.clone(),
            ))
        });
        let (commands, rx) = mpsc::channel();
        let config = ConfigStore::open_at(temp.path("config.json"));
        let mut worker = HidWorker::new(enumerator, clock.clone(), config, rx, None, options);
        assert!(worker.step_nonblocking());
        assert_eq!(
            worker.snapshot().connection_state,
            ConnectionState::Connected
        );
        Self {
            temp,
            clock,
            worker,
            commands,
            hardware,
        }
    }

    fn command(&mut self, command: Command) -> CommandOutcome {
        let (reply, response) = mpsc::channel();
        self.commands
            .send(CommandRequest::new(command, Some(reply)))
            .unwrap();
        assert!(self.worker.step_nonblocking());
        response.try_recv().unwrap()
    }

    fn saved_config(&self) -> ConfigStore {
        ConfigStore::open_at(self.temp.path("config.json"))
    }
}

#[test]
fn rediscovery_recovers_a_changed_dpi_feature_index() {
    let mut device = ConnectedWorker::new("changed_feature_index", WorkerOptions::default());
    {
        let mut hw = device.hardware.lock().unwrap();
        hw.dpi_feature_index = Some(0x06);
        hw.current_dpi = 1000;
    }

    device.clock.advance(Duration::from_secs(3));
    assert!(device.worker.step_nonblocking());
    assert_eq!(
        device.worker.snapshot().connection_state,
        ConnectionState::Reconnecting
    );
    assert_eq!(
        device.worker.snapshot().dpi_sync_state,
        DpiSyncState::Unknown
    );
    assert!(device.worker.snapshot().device.is_none());

    device.clock.advance(Duration::from_secs(2));
    assert!(device.worker.step_nonblocking());
    assert_eq!(
        device.worker.snapshot().connection_state,
        ConnectionState::Connected
    );
    assert_eq!(
        device.worker.snapshot().dpi_sync_state,
        DpiSyncState::Confirmed
    );
    assert_eq!(device.hardware.lock().unwrap().current_dpi, 1400);
}

#[test]
fn reconnect_releases_previous_diversion_when_cycling_was_disabled_offline() {
    let mut device = ConnectedWorker::new("release_after_timeout", WorkerOptions::default());
    assert_eq!(device.hardware.lock().unwrap().divert_flags & 1, 1);
    device.hardware.lock().unwrap().dpi_read_offline = true;
    device.clock.advance(Duration::from_secs(3));
    assert!(device.worker.step_nonblocking());
    assert_eq!(
        device.worker.snapshot().connection_state,
        ConnectionState::Reconnecting
    );
    assert!(matches!(
        device.command(Command::SetButtonCycle(false)),
        CommandOutcome::Ack(_)
    ));

    device.hardware.lock().unwrap().dpi_read_offline = false;
    device.clock.advance(Duration::from_secs(2));
    assert!(device.worker.step_nonblocking());
    assert_eq!(
        device.worker.snapshot().connection_state,
        ConnectionState::Connected
    );
    assert!(!device.worker.snapshot().config.top_button_cycle);
    assert_eq!(device.hardware.lock().unwrap().divert_flags & 1, 0);

    device
        .commands
        .send(CommandRequest::new(Command::Shutdown, None))
        .unwrap();
    assert!(!device.worker.step_nonblocking());
    assert_eq!(device.hardware.lock().unwrap().divert_flags & 1, 0);
}

#[test]
fn rediscovery_tries_another_mouse_when_the_first_dpi_read_fails() {
    use mx_dpi_manager::hidpp::transport::HidTransport;

    let temp = TempDir::new("second_mouse");
    let clock = FakeClock::new();
    let enumerator = MockEnumerator::new();
    for (name, dpi_read_offline) in [("bt://mouse-a", true), ("bt://mouse-b", false)] {
        let id = MockTransport::new(name, 0xB020).id().clone();
        let clock = clock.clone();
        let hardware = Arc::new(Mutex::new(HardwareSim {
            current_dpi: 1400,
            default_dpi: 1000,
            dpi_read_offline,
            ..HardwareSim::default()
        }));
        enumerator.register_transport(id.clone(), move || {
            Ok(make_mouse_transport(
                id.clone(),
                clock.clone(),
                hardware.clone(),
            ))
        });
    }
    let (_commands, rx) = mpsc::channel();
    let mut worker = HidWorker::new(
        enumerator,
        clock,
        ConfigStore::open_at(temp.path("config.json")),
        rx,
        None,
        WorkerOptions::default(),
    );

    assert!(worker.step_nonblocking());
    assert_eq!(
        worker.snapshot().connection_state,
        ConnectionState::Connected
    );
    assert_eq!(
        worker.snapshot().device.as_ref().unwrap().transport_path,
        "bt://mouse-b"
    );
}

#[test]
fn retries_a_failed_dpi_capability_read_before_automatic_writes() {
    let mut device = ConnectedWorker::with_hardware(
        "dpi_capabilities_timeout",
        WorkerOptions {
            override_dpi: Some(1425),
            ..WorkerOptions::default()
        },
        HardwareSim {
            dpi_list_timeouts: 2,
            reject_dpi: Some(1425),
            ..HardwareSim::default()
        },
    );
    assert!(
        device
            .worker
            .snapshot()
            .device
            .as_ref()
            .unwrap()
            .supported_dpi
            .is_none()
    );
    assert!(device.hardware.lock().unwrap().set_dpi_calls.is_empty());

    device.clock.advance(Duration::from_secs(3));
    assert!(device.worker.step_nonblocking());
    let snap = device.worker.snapshot();
    assert!(snap.device.as_ref().unwrap().supported_dpi.is_some());
    assert!(
        matches!(&snap.dpi_sync_state, DpiSyncState::Error(message) if message.contains("DPI 1425 is not supported"))
    );
    let hw = device.hardware.lock().unwrap();
    assert_eq!(hw.dpi_list_requests, 3);
    assert!(hw.set_dpi_calls.is_empty());
}

#[test]
fn deferred_dpi_applies_once_even_with_automatic_restoration_disabled() {
    for persist in [false, true] {
        let mut device = ConnectedWorker::new("deferred_dpi", WorkerOptions::default());
        assert!(matches!(
            device.command(Command::SetAutoRestore(false)),
            CommandOutcome::Ack(_)
        ));
        device.hardware.lock().unwrap().dpi_read_offline = true;
        device.clock.advance(Duration::from_secs(3));
        assert!(device.worker.step_nonblocking());
        assert_eq!(
            device.worker.snapshot().connection_state,
            ConnectionState::Reconnecting
        );

        let result = device.command(Command::SetDpi { dpi: 1800, persist });
        assert!(
            matches!(result, CommandOutcome::DpiDeferred(snapshot) if snapshot.desired_dpi == 1800)
        );
        assert_eq!(
            device.saved_config().get().current_dpi,
            if persist { 1800 } else { 1400 }
        );
        assert!(device.hardware.lock().unwrap().set_dpi_calls.is_empty());

        device.hardware.lock().unwrap().dpi_read_offline = false;
        device.clock.advance(Duration::from_secs(2));
        assert!(device.worker.step_nonblocking());
        assert_eq!(device.hardware.lock().unwrap().current_dpi, 1800);
        device.hardware.lock().unwrap().current_dpi = 1000;
        device.clock.advance(Duration::from_secs(3));
        assert!(device.worker.step_nonblocking());
        assert_eq!(device.hardware.lock().unwrap().set_dpi_calls, [1800]);
    }
}

#[test]
fn reports_and_clears_a_tray_configuration_save_error() {
    let temp = TempDir::new("tray_save_error");
    let config_file = temp.path("config.json");
    let (commands, rx) = mpsc::channel();
    let (events, updates) = mpsc::channel();
    let mut worker = HidWorker::new(
        MockEnumerator::new(),
        FakeClock::new(),
        ConfigStore::open_at(config_file.clone()),
        rx,
        Some(events),
        WorkerOptions::default(),
    );
    assert!(worker.step_nonblocking());
    updates.try_iter().for_each(drop);
    fs::create_dir(&config_file).unwrap();
    commands
        .send(CommandRequest::new(Command::SetAutoRestore(false), None))
        .unwrap();
    assert!(worker.step_nonblocking());
    assert!(updates.try_iter().any(|event| matches!(
        event,
        EngineEvent::SnapshotChanged(snapshot)
            if snapshot.config.auto_restore && snapshot.last_error.is_some()
    )));

    fs::remove_dir(config_file).unwrap();
    commands
        .send(CommandRequest::new(Command::SetAutoRestore(false), None))
        .unwrap();
    assert!(worker.step_nonblocking());
    assert!(updates.try_iter().any(|event| matches!(
        event,
        EngineEvent::SnapshotChanged(snapshot)
            if !snapshot.config.auto_restore && snapshot.last_error.is_none()
    )));
}

#[test]
fn expired_command_has_no_hardware_or_config_effects() {
    let mut device = ConnectedWorker::new("expired_dpi", WorkerOptions::default());
    let (reply, result) = mpsc::channel();
    device
        .commands
        .send(CommandRequest {
            command: Command::SetDpi {
                dpi: 1800,
                persist: true,
            },
            reply: Some(reply),
            deadline: Some(Instant::now()),
        })
        .unwrap();

    assert!(device.worker.step_nonblocking());
    assert!(
        matches!(result.try_recv(), Ok(CommandOutcome::Error(message)) if message.contains("expired"))
    );
    assert_eq!(device.saved_config().get().current_dpi, 1400);
    assert!(device.hardware.lock().unwrap().set_dpi_calls.is_empty());
    assert_eq!(device.worker.snapshot().desired_dpi, 1400);
}

#[test]
fn queued_dpi_requests_keep_their_own_replies_and_persistence() {
    let mut device = ConnectedWorker::new("queued_dpi_replies", WorkerOptions::default());
    let requests = [(1800, true), (2400, false)];
    let mut replies = Vec::new();
    for (dpi, persist) in requests {
        let (reply, response) = mpsc::channel();
        device
            .commands
            .send(CommandRequest::new(
                Command::SetDpi { dpi, persist },
                Some(reply),
            ))
            .unwrap();
        replies.push(response);
    }

    assert!(device.worker.step_nonblocking());
    for ((dpi, _), reply) in requests.into_iter().zip(replies) {
        let CommandOutcome::DpiApplied { outcome, snapshot } = reply.try_recv().unwrap() else {
            panic!("expected confirmation for {dpi} DPI");
        };
        assert_eq!(outcome, SetDpiOutcome::Confirmed { dpi });
        assert_eq!(snapshot.desired_dpi, dpi);
    }
    assert_eq!(device.hardware.lock().unwrap().set_dpi_calls, [1800, 2400]);
    assert_eq!(device.saved_config().get().current_dpi, 1800);
}

#[test]
fn polling_restores_button_diversion_at_unchanged_dpi_with_auto_restore_off() {
    let mut device = ConnectedWorker::new("wake_at_same_dpi", WorkerOptions::default());
    assert!(matches!(
        device.command(Command::SetAutoRestore(false)),
        CommandOutcome::Ack(_)
    ));
    device.hardware.lock().unwrap().divert_flags = 0;
    for _ in 0..2 {
        device.clock.advance(Duration::from_secs(3));
        assert!(device.worker.step_nonblocking());
    }
    let hardware = device.hardware.lock().unwrap();
    assert_eq!(hardware.current_dpi, 1400);
    assert!(hardware.set_dpi_calls.is_empty());
    assert_eq!(hardware.divert_flags, 0x03);
    assert_eq!(
        hardware.divert_writes, 2,
        "one write on connect and one after reset"
    );
}

#[test]
fn unsupported_saved_dpi_is_never_written_automatically() {
    let mut device = ConnectedWorker::new(
        "unsupported_saved_dpi",
        WorkerOptions {
            override_dpi: Some(1425),
            ..WorkerOptions::default()
        },
    );
    for _ in 0..2 {
        device.clock.advance(Duration::from_secs(3));
        assert!(device.worker.step_nonblocking());
    }
    assert!(matches!(
        &device.worker.snapshot().dpi_sync_state,
        DpiSyncState::Error(message) if message.contains("DPI 1425 is not supported")
    ));
    assert!(device.hardware.lock().unwrap().set_dpi_calls.is_empty());
    assert_eq!(device.saved_config().get().current_dpi, 1425);

    assert!(matches!(
        device.command(Command::SetDpi {
            dpi: 1800,
            persist: true
        }),
        CommandOutcome::DpiApplied {
            outcome: SetDpiOutcome::Confirmed { dpi: 1800 },
            ..
        }
    ));
    assert_eq!(device.saved_config().get().current_dpi, 1800);
}

#[test]
fn cycling_skips_presets_outside_the_sensor_step() {
    let mut device = ConnectedWorker::new("skip_unsupported_preset", WorkerOptions::default());
    assert!(matches!(
        device.command(Command::UpdatePresets(vec![1400, 1425, 1800])),
        CommandOutcome::Ack(_)
    ));
    device.hardware.lock().unwrap().reject_dpi = Some(1425);

    let first = device.command(Command::CyclePreset);
    let second = device.command(Command::CyclePreset);
    assert!(matches!(
        first,
        CommandOutcome::DpiApplied {
            outcome: SetDpiOutcome::Confirmed { dpi: 1800 },
            ..
        }
    ));
    assert!(matches!(
        second,
        CommandOutcome::DpiApplied {
            outcome: SetDpiOutcome::Confirmed { dpi: 1400 },
            ..
        }
    ));
    assert_eq!(device.hardware.lock().unwrap().set_dpi_calls, [1800, 1400]);
    assert_eq!(device.saved_config().get().presets, [1400, 1425, 1800]);
}

#[test]
fn dpi_save_failure_reports_partial_success_and_can_be_retried() {
    let mut device = ConnectedWorker::new("retry_dpi_save", WorkerOptions::default());
    let config_file = device.temp.path("config.json");
    fs::create_dir(&config_file).unwrap();
    let set = Command::SetDpi {
        dpi: 1800,
        persist: true,
    };

    let CommandOutcome::Error(error) = device.command(set.clone()) else {
        panic!("expected a persistence error");
    };
    assert!(error.contains("Device accepted 1800 DPI"));
    assert_eq!(device.hardware.lock().unwrap().current_dpi, 1800);
    assert_eq!(device.saved_config().get().current_dpi, 1400);
    assert!(matches!(
        device.command(Command::Refresh),
        CommandOutcome::Ack(_)
    ));
    assert_eq!(
        device.worker.snapshot().last_error.as_deref(),
        Some(error.as_str())
    );
    assert_eq!(
        device.worker.snapshot().dpi_sync_state,
        DpiSyncState::Confirmed
    );

    fs::remove_dir(config_file).unwrap();
    assert!(matches!(
        device.command(set),
        CommandOutcome::DpiApplied { .. }
    ));
    assert_eq!(device.saved_config().get().current_dpi, 1800);
    assert!(device.worker.snapshot().last_error.is_none());
}

#[test]
fn preference_changes_keep_unrelated_cli_overrides_session_only() {
    let mut device = ConnectedWorker::new(
        "session_only_overrides",
        WorkerOptions {
            override_presets: Some(vec![800, 1600]),
            override_button_cycle: Some(false),
            override_interval_secs: Some(12),
            ..WorkerOptions::default()
        },
    );
    assert!(matches!(
        device.command(Command::SetShowNotifications(false)),
        CommandOutcome::Ack(_)
    ));
    assert!(matches!(
        device.command(Command::SetAutoRestore(false)),
        CommandOutcome::Ack(_)
    ));

    let saved = device.saved_config();
    assert_eq!(saved.get().presets, [1000, 1400, 1800, 2400]);
    assert!(saved.get().top_button_cycle);
    assert_eq!(saved.get().check_interval, 3);
    assert!(!saved.get().show_notifications);
    assert!(!saved.get().auto_restore);
    let effective = device.worker.active_config();
    assert_eq!(effective.presets, [800, 1600]);
    assert!(!effective.top_button_cycle);
    assert_eq!(effective.check_interval, 12);

    assert!(matches!(
        device.command(Command::UpdatePresets(vec![1000, 2000])),
        CommandOutcome::Ack(_)
    ));
    assert_eq!(device.worker.active_config().presets, [1000, 2000]);
    assert!(!device.worker.active_config().top_button_cycle);
    assert!(device.saved_config().get().top_button_cycle);
    assert!(matches!(
        device.command(Command::SetButtonCycle(true)),
        CommandOutcome::Ack(_)
    ));
    assert!(device.worker.active_config().top_button_cycle);
    assert_eq!(device.saved_config().get().check_interval, 3);
}

#[test]
fn each_distinct_button_press_in_a_poll_advances_the_cycle() {
    let mut device = ConnectedWorker::new("multiple_button_presses", WorkerOptions::default());
    let [high, low] = CID_TOP_BUTTON_DPI.to_be_bytes();
    {
        let mut hardware = device.hardware.lock().unwrap();
        for buttons in [[high, low], [0, 0], [high, low]] {
            hardware
                .pending_events
                .push_back(Ok(reply(0xFF, 0x05, 0, 0, &buttons)));
        }
    }
    assert!(matches!(
        device.command(Command::Refresh),
        CommandOutcome::Ack(_)
    ));
    assert!(device.worker.step_nonblocking());
    assert_eq!(device.hardware.lock().unwrap().set_dpi_calls, [1800, 2400]);
    assert_eq!(device.saved_config().get().current_dpi, 2400);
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
