use std::collections::{HashMap, VecDeque};

use mx_dpi_manager::hidpp::HidppError;
use mx_dpi_manager::hidpp::device::{ConnectionKind, LogicalDevice};
use mx_dpi_manager::hidpp::discovery::mock::MockEnumerator;
use mx_dpi_manager::hidpp::discovery::{
    TransportPool, deduplicate_candidate_transports, discover_devices, is_candidate_hid_interface,
};
use mx_dpi_manager::hidpp::features::battery::{
    BatteryChargeStatus, BatteryLevel, parse_battery_status, parse_unified_battery,
};
use mx_dpi_manager::hidpp::features::controls::{
    ControlInfo, DivertedButtonTracker, FLAG_DIVERTABLE, select_divertable_top_buttons,
};
use mx_dpi_manager::hidpp::features::dpi::{
    SetDpiOutcome, parse_dpi_list_payload, read_dpi, read_supported_dpi, write_dpi,
};
use mx_dpi_manager::hidpp::packet::{
    CID_TOP_BUTTON_ALT, CID_TOP_BUTTON_DPI, FEATURE_ADJUSTABLE_DPI, FEATURE_DEVICE_NAME,
    FEATURE_EXTENDED_ADJUSTABLE_DPI, FEATURE_FEATURE_SET, FEATURE_REPROG_CONTROLS_V4,
    FEATURE_UNIFIED_BATTERY, REPORT_LONG,
};
use mx_dpi_manager::hidpp::transport::mock::{FakeClock, MockTransport};
use mx_dpi_manager::hidpp::transport::{HidTransport, TransportDispatcher, TransportId};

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

fn error_v2(dev_idx: u8, feat_idx: u8, fn_id: u8, sw_id: u8, code: u8) -> Vec<u8> {
    let mut pkt = vec![0u8; 20];
    pkt[0] = REPORT_LONG;
    pkt[1] = dev_idx;
    pkt[2] = 0xFF;
    pkt[3] = feat_idx;
    pkt[4] = ((fn_id & 0x0F) << 4) | (sw_id & 0x0F);
    pkt[5] = code;
    pkt
}

#[test]
fn cleanup_releases_buttons_after_a_partial_diversion_failure() {
    let clock = FakeClock::new();
    let mut transport = MockTransport::new("mock-buttons", 0xB020).with_clock(clock.clone());
    let mut device = LogicalDevice::new(
        transport.id().clone(),
        0xFF,
        "Mock MX mouse".into(),
        ConnectionKind::Bluetooth,
        true,
        HashMap::from([(FEATURE_REPROG_CONTROLS_V4, 5)]),
    );
    for (index, cid) in [CID_TOP_BUTTON_DPI, CID_TOP_BUTTON_ALT]
        .into_iter()
        .enumerate()
    {
        device.controls.push(ControlInfo {
            index: index as u8,
            cid,
            task_id: 0,
            flags: FLAG_DIVERTABLE,
            pos: 0,
            group: 0,
            group_mask: 0,
        });
    }

    transport.set_responder(|req, reads| {
        let cid = u16::from_be_bytes([req[4], req[5]]);
        if cid == CID_TOP_BUTTON_ALT && req[6] == 0x03 {
            return; // Simulate a lost acknowledgement for the second write.
        }
        reads.push_back(Ok(reply(req[1], 5, 3, req[3] & 0x0F, &req[4..9])));
    });
    let mut dispatcher = TransportDispatcher::with_clock(transport, clock);
    assert!(matches!(
        device.set_top_buttons_diverted(&mut dispatcher, true),
        Err(HidppError::Timeout { .. })
    ));
    assert_eq!(device.diverted_cids, [CID_TOP_BUTTON_DPI]);

    device.release_diverted_controls(&mut dispatcher);
    assert!(device.diverted_cids.is_empty());
    let writes: Vec<_> = dispatcher
        .transport()
        .written_output
        .iter()
        .map(|report| (u16::from_be_bytes([report[4], report[5]]), report[6]))
        .collect();
    assert_eq!(
        writes,
        [
            (CID_TOP_BUTTON_DPI, 0x03),
            (CID_TOP_BUTTON_ALT, 0x03),
            (CID_TOP_BUTTON_DPI, 0x02),
            (CID_TOP_BUTTON_ALT, 0x02),
        ]
    );
}

#[derive(Clone)]
struct SimDevice {
    name: &'static str,
    supports_dpi: bool,
    current_dpi: u16,
    default_dpi: u16,
    echo_dpi_on_set: bool,
    force_mismatch_dpi: Option<u16>,
    divertable_cids: Vec<u16>,
    diverted_flags: HashMap<u16, u8>,
}

fn attach_receiver_responder(
    mock: &mut MockTransport,
    devices: HashMap<u8, std::sync::Arc<std::sync::Mutex<SimDevice>>>,
) {
    mock.set_responder(
        move |req, reads: &mut VecDeque<Result<Vec<u8>, HidppError>>| {
            let dev_idx = req[1];
            let feat_idx = req[2];
            let fn_id = req[3] >> 4;
            let sw_id = req[3] & 0x0F;

            let Some(dev_arc) = devices.get(&dev_idx) else {
                reads.push_back(Ok(error_v2(dev_idx, feat_idx, fn_id, sw_id, 0x01)));
                return;
            };
            let mut dev = dev_arc.lock().unwrap();

            match feat_idx {
                0x00 => {
                    // Root feature: map requested feature ID
                    let feat_id = u16::from_be_bytes([req[4], req[5]]);
                    let idx = match feat_id {
                        FEATURE_FEATURE_SET => 0x01,
                        FEATURE_DEVICE_NAME => 0x02,
                        FEATURE_UNIFIED_BATTERY => 0x03,
                        FEATURE_ADJUSTABLE_DPI if dev.supports_dpi => 0x04,
                        FEATURE_REPROG_CONTROLS_V4 if !dev.divertable_cids.is_empty() => 0x05,
                        _ => 0x00,
                    };
                    reads.push_back(Ok(reply(dev_idx, 0x00, fn_id, sw_id, &[idx])));
                }
                0x02 => {
                    // Device name
                    let bytes = dev.name.as_bytes();
                    if fn_id == 0x00 {
                        reads.push_back(Ok(reply(
                            dev_idx,
                            0x02,
                            0x00,
                            sw_id,
                            &[bytes.len() as u8],
                        )));
                    } else {
                        let offset = usize::from(req[4]).min(bytes.len());
                        reads.push_back(Ok(reply(dev_idx, 0x02, 0x01, sw_id, &bytes[offset..])));
                    }
                }
                0x03 => {
                    // Unified battery: 78% Good (0x04), Charging (0x01), external power = 1
                    reads.push_back(Ok(reply(
                        dev_idx,
                        0x03,
                        fn_id,
                        sw_id,
                        &[78, 0x04, 0x01, 0x01],
                    )));
                }
                0x04 => {
                    // Adjustable DPI
                    match fn_id {
                        0x01 => {
                            // getSensorDpiList: sensorIdx=0, start=400, step=50 (0xE032), end=4000
                            reads.push_back(Ok(reply(
                                dev_idx,
                                0x04,
                                0x01,
                                sw_id,
                                &[0x00, 0x01, 0x90, 0xE0, 0x32, 0x0F, 0xA0, 0x00, 0x00],
                            )));
                        }
                        0x02 => {
                            let c = dev.current_dpi.to_be_bytes();
                            let d = dev.default_dpi.to_be_bytes();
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
                            dev.current_dpi = dev.force_mismatch_dpi.unwrap_or(req_dpi);
                            let echo = if dev.echo_dpi_on_set { req_dpi } else { 0 };
                            let e = echo.to_be_bytes();
                            reads.push_back(Ok(reply(
                                dev_idx,
                                0x04,
                                0x03,
                                sw_id,
                                &[0x00, e[0], e[1]],
                            )));
                        }
                        _ => {}
                    }
                }
                0x05 => {
                    // Reprog controls V4
                    match fn_id {
                        0x00 => {
                            reads.push_back(Ok(reply(
                                dev_idx,
                                0x05,
                                0x00,
                                sw_id,
                                &[dev.divertable_cids.len() as u8],
                            )));
                        }
                        0x01 => {
                            let idx = usize::from(req[4]);
                            let cid = dev.divertable_cids[idx];
                            let cid_b = cid.to_be_bytes();
                            // flags1=0x20 (FLAG_DIVERTABLE)
                            reads.push_back(Ok(reply(
                                dev_idx,
                                0x05,
                                0x01,
                                sw_id,
                                &[cid_b[0], cid_b[1], 0x00, 0x50, 0x20, 0x00, 0x00, 0x00, 0x00],
                            )));
                        }
                        0x03 => {
                            let cid = u16::from_be_bytes([req[4], req[5]]);
                            let flags = req[6];
                            dev.diverted_flags.insert(cid, flags);
                            reads.push_back(Ok(reply(dev_idx, 0x05, 0x03, sw_id, &req[4..9])));
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        },
    );
}

#[test]
fn shares_receiver_transport_safely_and_ranks_dpi_device_first() {
    let clock = FakeClock::new();
    let enumerator = MockEnumerator::new();

    let rx_id = TransportId {
        path: "usb://rx-1".into(),
        vendor_id: 0x046D,
        product_id: 0xC52B,
        serial_number: Some("RX1".into()),
        interface_number: 2,
        usage_page: 0xFF00,
        usage: 1,
        product_string: Some("USB Receiver".into()),
    };

    let kbd = std::sync::Arc::new(std::sync::Mutex::new(SimDevice {
        name: "MX Keys",
        supports_dpi: false,
        current_dpi: 0,
        default_dpi: 0,
        echo_dpi_on_set: false,
        force_mismatch_dpi: None,
        divertable_cids: vec![],
        diverted_flags: HashMap::new(),
    }));
    let mouse = std::sync::Arc::new(std::sync::Mutex::new(SimDevice {
        name: "MX Vertical",
        supports_dpi: true,
        current_dpi: 1000,
        default_dpi: 1000,
        echo_dpi_on_set: false, // MX Vertical returns 0x0000 on set_dpi ACK
        force_mismatch_dpi: None,
        divertable_cids: vec![CID_TOP_BUTTON_DPI],
        diverted_flags: HashMap::new(),
    }));

    let rx_id_clone = rx_id.clone();
    let kbd_c = kbd.clone();
    let mouse_c = mouse.clone();
    let clk_c = clock.clone();
    enumerator.register_transport(rx_id.clone(), move || {
        let mut m = MockTransport::new(rx_id_clone.path.clone(), 0xC52B)
            .with_id(rx_id_clone.clone())
            .with_clock(clk_c.clone());
        let mut map = HashMap::new();
        map.insert(1, kbd_c.clone());
        map.insert(2, mouse_c.clone());
        attach_receiver_responder(&mut m, map);
        Ok(m)
    });

    let mut pool = TransportPool::with_clock(clock);
    let mut devices = discover_devices(&mut pool, &enumerator).unwrap();
    assert_eq!(devices.len(), 2);
    assert_eq!(pool.len(), 1);

    // Mouse (DPI-capable, slot 2) must be sorted ahead of keyboard (slot 1)!
    assert_eq!(devices[0].name, "MX Vertical");
    assert_eq!(devices[0].device_index, 2);
    assert_eq!(devices[1].name, "MX Keys");
    assert_eq!(devices[1].device_index, 1);

    // Dropping the keyboard logical device must NOT close the shared receiver transport
    let mut mouse_dev = devices.remove(0);
    drop(devices);
    assert_eq!(pool.len(), 1);

    let disp = pool.get_mut(&mouse_dev.transport_id).unwrap();
    let outcome = mouse_dev.set_dpi(disp, 1600).unwrap();
    assert_eq!(outcome, SetDpiOutcome::Confirmed { dpi: 1600 });

    let diverted = mouse_dev.set_top_buttons_diverted(disp, true).unwrap();
    assert_eq!(diverted, vec![CID_TOP_BUTTON_DPI]);
    assert_eq!(
        mouse
            .lock()
            .unwrap()
            .diverted_flags
            .get(&CID_TOP_BUTTON_DPI),
        Some(&0x03) // divert | dvalid
    );

    mouse_dev.release_diverted_controls(disp);
    assert_eq!(
        mouse
            .lock()
            .unwrap()
            .diverted_flags
            .get(&CID_TOP_BUTTON_DPI),
        Some(&0x02) // dvalid only (undivert)
    );
}

#[test]
fn separates_two_receivers_with_identical_pid() {
    let clock = FakeClock::new();
    let enumerator = MockEnumerator::new();

    for (idx, (path, serial, name)) in [
        ("usb://rx-a", "SER-A", "MX Vertical A"),
        ("usb://rx-b", "SER-B", "MX Vertical B"),
    ]
    .into_iter()
    .enumerate()
    {
        let id = TransportId {
            path: path.into(),
            vendor_id: 0x046D,
            product_id: 0xC52B,
            serial_number: Some(serial.into()),
            interface_number: 2,
            usage_page: 0xFF00,
            usage: 1,
            product_string: Some("USB Receiver".into()),
        };
        let mouse = std::sync::Arc::new(std::sync::Mutex::new(SimDevice {
            name,
            supports_dpi: true,
            current_dpi: 1000 + (idx as u16) * 200,
            default_dpi: 1000,
            echo_dpi_on_set: true,
            force_mismatch_dpi: None,
            divertable_cids: vec![],
            diverted_flags: HashMap::new(),
        }));
        let id_c = id.clone();
        let clk_c = clock.clone();
        enumerator.register_transport(id, move || {
            let mut m = MockTransport::new(id_c.path.clone(), 0xC52B)
                .with_id(id_c.clone())
                .with_clock(clk_c.clone());
            let mut map = HashMap::new();
            map.insert(1, mouse.clone());
            attach_receiver_responder(&mut m, map);
            Ok(m)
        });
    }

    let mut pool = TransportPool::with_clock(clock);
    let devices = discover_devices(&mut pool, &enumerator).unwrap();
    assert_eq!(devices.len(), 2);
    assert_eq!(pool.len(), 2);
    assert_eq!(devices[0].name, "MX Vertical A");
    assert_eq!(devices[1].name, "MX Vertical B");
}

#[test]
fn detects_dpi_mismatch_on_readback() {
    let clock = FakeClock::new();
    let enumerator = MockEnumerator::new();
    let id = TransportId {
        path: "bt://mx".into(),
        vendor_id: 0x046D,
        product_id: 0xB020,
        serial_number: None,
        interface_number: 0,
        usage_page: 0xFF43,
        usage: 1,
        product_string: Some("MX Vertical".into()),
    };
    let mouse = std::sync::Arc::new(std::sync::Mutex::new(SimDevice {
        name: "MX Vertical",
        supports_dpi: true,
        current_dpi: 1000,
        default_dpi: 1000,
        echo_dpi_on_set: false,
        force_mismatch_dpi: Some(1000),
        divertable_cids: vec![],
        diverted_flags: HashMap::new(),
    }));
    let id_c = id.clone();
    let clk_c = clock.clone();
    enumerator.register_transport(id, move || {
        let mut m = MockTransport::new(id_c.path.clone(), 0xB020)
            .with_id(id_c.clone())
            .with_clock(clk_c.clone());
        let mut map = HashMap::new();
        map.insert(0xFF, mouse.clone());
        attach_receiver_responder(&mut m, map);
        Ok(m)
    });

    let mut pool = TransportPool::with_clock(clock);
    let mut devices = discover_devices(&mut pool, &enumerator).unwrap();
    let dev = &mut devices[0];
    let disp = pool.get_mut(&dev.transport_id).unwrap();
    let outcome = dev.set_dpi(disp, 1800).unwrap();
    assert_eq!(
        outcome,
        SetDpiOutcome::Mismatch {
            requested: 1800,
            observed: 1000
        }
    );
}

#[test]
fn dpi_list_parser_validates_ranges_and_bounds() {
    // Valid range: sensorIdx=0, 400..=4000 step 50 (0xE032)
    let valid = [0x00, 0x01, 0x90, 0xE0, 0x32, 0x0F, 0xA0, 0x00, 0x00];
    let caps = parse_dpi_list_payload(&valid).unwrap();
    assert_eq!(caps.min(), Some(400));
    assert_eq!(caps.max(), Some(4000));
    assert_eq!(caps.step_hint(), 50);
    assert_eq!(caps.values.len(), 73);
    assert!(caps.contains(1400));

    // Discrete list
    let discrete = [0x00, 0x03, 0x20, 0x03, 0xE8, 0x06, 0x40, 0x00, 0x00];
    let d_caps = parse_dpi_list_payload(&discrete).unwrap();
    assert_eq!(d_caps.values, vec![800, 1000, 1600]);

    // Step == 0 rejected
    let zero_step = [0x00, 0x01, 0x90, 0xE0, 0x00, 0x0F, 0xA0];
    assert!(parse_dpi_list_payload(&zero_step).is_err());

    // Step without start value rejected
    let no_start = [0x00, 0xE0, 0x32, 0x0F, 0xA0];
    assert!(parse_dpi_list_payload(&no_start).is_err());

    // Excessive count (1..=65000 step 1) rejected
    let huge = [0x00, 0x00, 0x01, 0xE0, 0x01, 0xFD, 0xE8];
    assert!(parse_dpi_list_payload(&huge).is_err());

    // Truncated payload rejected
    assert!(parse_dpi_list_payload(&[0x00, 0x01]).is_err());
}

#[test]
fn unified_and_legacy_battery_decoding() {
    // Unified battery 0x1004: SoC=85%, level_mask=0x04 (Good), status=0x01 (Charging), ext=1
    let unified = parse_unified_battery(&[85, 0x04, 0x01, 0x01]).unwrap();
    assert_eq!(unified.percentage, Some(85));
    assert_eq!(unified.level, Some(BatteryLevel::Good));
    assert_eq!(unified.status, BatteryChargeStatus::Charging);
    assert_eq!(unified.external_power, Some(true));

    // Coarse-only unified battery when SoC=0 and level_mask=0x02 (Low)
    let coarse = parse_unified_battery(&[0, 0x02, 0x00, 0x00]).unwrap();
    assert_eq!(coarse.percentage, None);
    assert_eq!(coarse.level, Some(BatteryLevel::Low));
    assert_eq!(coarse.status, BatteryChargeStatus::Discharging);

    // Legacy 0x1000: discharge=60%, next=50%, status=0 (Discharging)
    let legacy = parse_battery_status(&[60, 50, 0]).unwrap();
    assert_eq!(legacy.percentage, Some(60));
    assert_eq!(legacy.status, BatteryChargeStatus::Discharging);
}

#[test]
fn control_selection_and_button_press_release_transitions() {
    let controls = vec![
        ControlInfo {
            index: 0,
            cid: 0x0050, // left click (not divertable)
            task_id: 0x0038,
            flags: 0x0001,
            pos: 0,
            group: 0,
            group_mask: 0,
        },
        ControlInfo {
            index: 1,
            cid: CID_TOP_BUTTON_DPI,
            task_id: 0x0053,
            flags: FLAG_DIVERTABLE,
            pos: 0,
            group: 0,
            group_mask: 0,
        },
        ControlInfo {
            index: 2,
            cid: CID_TOP_BUTTON_ALT,
            task_id: 0x0054,
            flags: 0x0000, // present but NOT divertable
            pos: 0,
            group: 0,
            group_mask: 0,
        },
    ];
    assert_eq!(
        select_divertable_top_buttons(&controls),
        vec![CID_TOP_BUTTON_DPI]
    );

    let mut tracker = DivertedButtonTracker::default();
    // Press 0x00FD -> rising edge reported once
    assert_eq!(
        tracker.process_event(0x00, &[0x00, 0xFD, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]),
        vec![CID_TOP_BUTTON_DPI]
    );
    // Held repeat (still 0x00FD) -> no new press
    assert!(
        tracker
            .process_event(0x00, &[0x00, 0xFD, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00])
            .is_empty()
    );
    // Simultaneous press of 0x00D7 while 0x00FD held -> only 0x00D7 new
    assert_eq!(
        tracker.process_event(0x00, &[0x00, 0xFD, 0x00, 0xD7, 0x00, 0x00, 0x00, 0x00]),
        vec![CID_TOP_BUTTON_ALT]
    );
    // Release all -> empty
    assert!(tracker.process_event(0x00, &[0u8; 8]).is_empty());
    // Press 0x00FD again -> rising edge triggers once more
    assert_eq!(
        tracker.process_event(0x00, &[0x00, 0xFD, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]),
        vec![CID_TOP_BUTTON_DPI]
    );
}

#[test]
fn deduplicates_identical_os_paths_across_usages() {
    let mk = |path: &str, usage: u16| TransportId {
        path: path.into(),
        vendor_id: 0x046D,
        product_id: 0xC52B,
        serial_number: None,
        interface_number: 2,
        usage_page: 0xFF00,
        usage,
        product_string: Some("USB Receiver".into()),
    };

    let raw = vec![
        mk("DevSrvsID:4295732375", 0x0001),
        mk("DevSrvsID:4295732375", 0x0002),
        mk("DevSrvsID:4295732375", 0x0004),
        mk("DevSrvsID:4295739999", 0x0001),
    ];

    let deduped = deduplicate_candidate_transports(raw);
    assert_eq!(deduped.len(), 2);
    assert_eq!(deduped[0].path, "DevSrvsID:4295732375");
    assert_eq!(deduped[0].usage, 0x0002);
    assert_eq!(deduped[1].path, "DevSrvsID:4295739999");
    assert_eq!(deduped[1].usage, 0x0001);
}

#[test]
fn candidate_hid_interface_filters_generic_desktop_everywhere() {
    assert!(!is_candidate_hid_interface(0x0001, false));
    assert!(!is_candidate_hid_interface(0x0001, true));
    assert!(is_candidate_hid_interface(0xFF00, false));
    assert!(is_candidate_hid_interface(0xFF43, false));
    assert!(is_candidate_hid_interface(0xFFA0, false));
    assert!(is_candidate_hid_interface(0x0000, false));
}

#[test]
fn extended_adjustable_dpi_reads_and_preserves_lod() {
    let clock = FakeClock::new();
    let mut mock = MockTransport::new("usb://ext", 0xC548).with_clock(clock.clone());
    let state = std::sync::Arc::new(std::sync::Mutex::new((1600u16, 1200u16, 0x02u8, 0u8)));
    let state_c = state.clone();

    mock.set_responder(move |req, reads| {
        let dev_idx = req[1];
        let feat_idx = req[2];
        let fn_id = req[3] >> 4;
        let sw_id = req[3] & 0x0F;
        let mut st = state_c.lock().unwrap();

        match feat_idx {
            0x00 => {
                let fid = u16::from_be_bytes([req[4], req[5]]);
                let idx = if fid == FEATURE_EXTENDED_ADJUSTABLE_DPI {
                    0x06
                } else {
                    0x00
                };
                reads.push_back(Ok(reply(dev_idx, 0x00, fn_id, sw_id, &[idx])));
            }
            0x06 => match fn_id {
                0x02 => {
                    reads.push_back(Ok(reply(
                        dev_idx,
                        0x06,
                        0x02,
                        sw_id,
                        &[
                            0x00, 0x00, 0x00, 0x01, 0x90, 0xE0, 0x32, 0x0F, 0xA0, 0x00, 0x00,
                        ],
                    )));
                }
                0x05 => {
                    let x = st.0.to_be_bytes();
                    let y = st.1.to_be_bytes();
                    let default_x = 800u16.to_be_bytes();
                    let default_y = if st.1 == 0 {
                        [0; 2]
                    } else {
                        900u16.to_be_bytes()
                    };
                    reads.push_back(Ok(reply(
                        dev_idx,
                        0x06,
                        0x05,
                        sw_id,
                        &[
                            0,
                            x[0],
                            x[1],
                            default_x[0],
                            default_x[1],
                            y[0],
                            y[1],
                            default_y[0],
                            default_y[1],
                            st.2,
                        ],
                    )));
                }
                0x06 => {
                    let new_x = u16::from_be_bytes([req[5], req[6]]);
                    let new_y = u16::from_be_bytes([req[7], req[8]]);
                    let new_lod = req[9];
                    st.0 = new_x;
                    st.1 = new_y;
                    st.3 = new_lod;
                    let xb = new_x.to_be_bytes();
                    reads.push_back(Ok(reply(dev_idx, 0x06, 0x06, sw_id, &[0x00, xb[0], xb[1]])));
                }
                _ => {}
            },
            _ => {}
        }
    });

    let mut disp = TransportDispatcher::with_clock(mock, clock);
    let mut cache = HashMap::new();

    let caps = read_supported_dpi(&mut disp, 0x01, &mut cache)
        .unwrap()
        .unwrap();
    assert_eq!(caps.min(), Some(400));
    assert_eq!(caps.max(), Some(4000));

    let reading = read_dpi(&mut disp, 0x01, &mut cache).unwrap().unwrap();
    assert_eq!(reading.current, 1600);
    assert_eq!(reading.default, 800);

    let outcome = write_dpi(&mut disp, 0x01, &mut cache, 2000).unwrap();
    assert_eq!(outcome, SetDpiOutcome::Confirmed { dpi: 2000 });
    assert_eq!(*state.lock().unwrap(), (2000, 2000, 0x02, 0x02));

    // A sensor with no independent Y axis expects zero in the Y field.
    state.lock().unwrap().1 = 0;
    let outcome = write_dpi(&mut disp, 0x01, &mut cache, 1800).unwrap();
    assert_eq!(outcome, SetDpiOutcome::Confirmed { dpi: 1800 });
    assert_eq!(*state.lock().unwrap(), (1800, 0, 0x02, 0x02));
}

#[test]
fn extended_dpi_write_requires_a_successful_lod_read() {
    let clock = FakeClock::new();
    let mock = MockTransport::new("usb://extended-read-timeout", 0xC548).with_clock(clock.clone());
    let mut dispatcher = TransportDispatcher::with_clock(mock, clock);
    let mut cache = HashMap::from([
        (FEATURE_ADJUSTABLE_DPI, 0),
        (FEATURE_EXTENDED_ADJUSTABLE_DPI, 6),
    ]);
    let result = write_dpi(&mut dispatcher, 0x01, &mut cache, 1800);

    assert!(matches!(
        result,
        Err(HidppError::Timeout {
            function_id: 0x05,
            ..
        })
    ));
    assert_eq!(dispatcher.transport().written_output.len(), 1);
}
