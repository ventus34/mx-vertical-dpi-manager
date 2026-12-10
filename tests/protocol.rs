use std::time::Duration;

use mx_dpi_manager::hidpp::packet::{
    CID_TOP_BUTTON_DPI, FEATURE_ADJUSTABLE_DPI, FEATURE_REPROG_CONTROLS_V4, FEATURE_ROOT,
    HIDPP10_ERROR_SUB_ID, HIDPP20_ERROR_FEATURE_IDX, HidppReport, IncomingPacket, REPORT_LONG,
    REPORT_SHORT,
};
use mx_dpi_manager::hidpp::transport::TransportDispatcher;
use mx_dpi_manager::hidpp::transport::mock::{FakeClock, MockTransport};
use mx_dpi_manager::hidpp::{Hidpp20ErrorCode, HidppError};

fn make_long_reply(dev_idx: u8, feat_idx: u8, fn_id: u8, sw_id: u8, params: &[u8]) -> Vec<u8> {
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

#[test]
fn report_encode_and_parse_validation() {
    // Reject oversize params (>16 bytes) instead of silently truncating
    let err = HidppReport::encode_long(0x01, 0x07, 0x03, 0x01, &[0xAA; 17]).unwrap_err();
    assert!(matches!(err, HidppError::ParamsTooLong { len: 17 }));

    // Reject invalid sw_id 0 or >15 and invalid function_id >15
    assert!(matches!(
        HidppReport::encode_long(0x01, 0x00, 0x00, 0x00, &[]),
        Err(HidppError::InvalidSoftwareId(0))
    ));
    assert!(matches!(
        HidppReport::encode_long(0x01, 0x00, 0x10, 0x01, &[]),
        Err(HidppError::InvalidFunctionId(0x10))
    ));

    // Empty, truncated short/long, unknown report ID, and oversize buffer
    assert!(matches!(
        HidppReport::parse(&[]),
        Err(HidppError::EmptyReport)
    ));
    assert!(matches!(
        HidppReport::parse(&[0x99, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06]),
        Err(HidppError::UnsupportedReportId(0x99))
    ));
    assert!(matches!(
        HidppReport::parse(&[REPORT_SHORT, 0x01, 0x02, 0x03]),
        Err(HidppError::TruncatedReport {
            report_id: REPORT_SHORT,
            actual: 4,
            expected: 7
        })
    ));
    assert!(matches!(
        HidppReport::parse(&[REPORT_LONG; 19]),
        Err(HidppError::TruncatedReport {
            report_id: REPORT_LONG,
            actual: 19,
            expected: 20
        })
    ));
    assert!(matches!(
        HidppReport::parse(&[REPORT_LONG; 65]),
        Err(HidppError::OversizeReport {
            actual: 65,
            max: 64
        })
    ));

    // Valid short report (7 bytes) decodes notification when sw_id == 0
    let short_notif = [REPORT_SHORT, 0x02, 0x0A, 0x00, 0x00, 0xFD, 0x00];
    let rep = HidppReport::parse(&short_notif).unwrap();
    match rep.decode() {
        IncomingPacket::Notification {
            device_index,
            feature_index,
            event_id,
            params,
            param_len,
        } => {
            assert_eq!(device_index, 0x02);
            assert_eq!(feature_index, 0x0A);
            assert_eq!(event_id, 0x00);
            assert_eq!(param_len, 3);
            assert_eq!(&params[..3], &[0x00, 0xFD, 0x00]);
        }
        other => panic!("unexpected packet: {other:?}"),
    }
}

#[test]
fn root_feature_discovery_packet_layout() {
    let clock = FakeClock::new();
    let mut mock = MockTransport::new("/dev/hidraw0", 0xC52B).with_clock(clock.clone());
    mock.set_responder(|req, reads| {
        let sw_id = req[3] & 0x0F;
        let feat_id = u16::from_be_bytes([req[4], req[5]]);
        assert_eq!(feat_id, FEATURE_ADJUSTABLE_DPI);
        reads.push_back(Ok(make_long_reply(
            0x01,
            0x00,
            0x00,
            sw_id,
            &[0x07, 0x00, 0x00],
        )));
    });

    let mut disp = TransportDispatcher::with_clock(mock, clock);
    let params = FEATURE_ADJUSTABLE_DPI.to_be_bytes();
    let resp = disp
        .send_request(
            0x01,
            FEATURE_ROOT as u8,
            0x00,
            &params,
            Duration::from_millis(400),
        )
        .unwrap();
    assert_eq!(resp.params[0], 0x07);
}

#[test]
fn set_dpi_and_button_divert_encoding() {
    let clock = FakeClock::new();
    let mut mock = MockTransport::new("/dev/hidraw0", 0xC52B).with_clock(clock.clone());
    mock.set_responder(|req, reads| {
        let sw_id = req[3] & 0x0F;
        let fn_id = req[3] >> 4;
        let feat = req[2];
        if feat == 0x07 && fn_id == 0x03 {
            // Echo applied DPI
            reads.push_back(Ok(make_long_reply(
                0x01,
                0x07,
                0x03,
                sw_id,
                &[0x00, req[5], req[6]],
            )));
        } else if feat == 0x0A && fn_id == 0x03 {
            reads.push_back(Ok(make_long_reply(0x01, 0x0A, 0x03, sw_id, &req[4..9])));
        }
    });

    let mut disp = TransportDispatcher::with_clock(mock, clock);

    // setSensorDpi(1800) on feat 0x07 fn 0x03
    let dpi_bytes = 1800u16.to_be_bytes();
    let resp = disp
        .send_request(
            0x01,
            0x07,
            0x03,
            &[0x00, dpi_bytes[0], dpi_bytes[1]],
            Duration::from_millis(400),
        )
        .unwrap();
    assert_eq!(u16::from_be_bytes([resp.params[1], resp.params[2]]), 1800);

    let last = disp.transport().written_output.last().unwrap();
    assert_eq!(last[0], REPORT_LONG);
    assert_eq!(last[1], 0x01);
    assert_eq!(last[2], 0x07);
    assert_eq!(last[3] >> 4, 0x03);
    assert_eq!(last[4], 0x00);
    assert_eq!(u16::from_be_bytes([last[5], last[6]]), 1800);

    // setCidReporting(0x00FD, divert=true => flags 0x03 = divert | dvalid, remap = 0x0000)
    let cid_bytes = CID_TOP_BUTTON_DPI.to_be_bytes();
    let _ = disp
        .send_request(
            0x01,
            0x0A,
            0x03,
            &[cid_bytes[0], cid_bytes[1], 0x03, 0x00, 0x00],
            Duration::from_millis(400),
        )
        .unwrap();
    let last_divert = disp.transport().written_output.last().unwrap();
    assert_eq!(last_divert[2], 0x0A);
    assert_eq!(last_divert[3] >> 4, 0x03);
    assert_eq!(
        u16::from_be_bytes([last_divert[4], last_divert[5]]),
        CID_TOP_BUTTON_DPI
    );
    assert_eq!(last_divert[6], 0x03);
    assert_eq!(&last_divert[7..9], &[0x00, 0x00]);
    assert_ne!(FEATURE_REPROG_CONTROLS_V4, 0);
}

#[test]
fn preserves_interleaved_events_and_checks_function_and_slot() {
    let clock = FakeClock::new();
    let mut mock = MockTransport::new("/dev/hidraw0", 0xC52B).with_clock(clock.clone());

    mock.set_responder(|req, reads| {
        let sw_id = req[3] & 0x0F;
        // 1. Unsolicited button press event on slot 0x01 (sw_id = 0)
        reads.push_back(Ok(make_long_reply(
            0x01,
            0x0A,
            0x00,
            0x00,
            &[0x00, 0xFD, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00],
        )));
        // 2. Unsolicited notification on unrelated slot 0x02 (e.g. keyboard)
        reads.push_back(Ok(make_long_reply(0x02, 0x04, 0x00, 0x00, &[0x55])));
        // 3. Stale/mismatched function ID reply (fn 0x01 instead of 0x02) -> must be ignored
        reads.push_back(Ok(make_long_reply(0x01, 0x07, 0x01, sw_id, &[0x99])));
        // 4. Wrong device index with matching sw_id -> must be ignored
        reads.push_back(Ok(make_long_reply(0x02, 0x07, 0x02, sw_id, &[0x88])));
        // 5. Actual matching response for dev 0x01, feat 0x07, fn 0x02, sw_id
        reads.push_back(Ok(make_long_reply(
            0x01,
            0x07,
            0x02,
            sw_id,
            &[0x00, 0x06, 0x40, 0x03, 0xE8],
        )));
    });

    let mut disp = TransportDispatcher::with_clock(mock, clock);
    let resp = disp
        .send_request(0x01, 0x07, 0x02, &[0x00], Duration::from_millis(400))
        .unwrap();
    assert_eq!(u16::from_be_bytes([resp.params[1], resp.params[2]]), 1600);

    // Both unsolicited events must have been queued, not dropped!
    let events = disp.drain_events();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].device_index, 0x01);
    assert_eq!(events[0].feature_index, 0x0A);
    assert_eq!(&events[0].as_slice()[0..2], &[0x00, 0xFD]);
    assert_eq!(events[1].device_index, 0x02);
    assert_eq!(events[1].feature_index, 0x04);
}

#[test]
fn correlates_hidpp20_and_hidpp10_errors() {
    // HID++ 2.0 error report (0xFF)
    let clock = FakeClock::new();
    let mut mock = MockTransport::new("/dev/hidraw0", 0xC08A).with_clock(clock.clone());
    mock.set_responder(|req, reads| {
        let sw_id = req[3] & 0x0F;
        let fn_id = req[3] >> 4;
        // Different sw_id error should be ignored; matching error should correlate
        let mut wrong = vec![0u8; 20];
        wrong[0] = REPORT_LONG;
        wrong[1] = 0xFF;
        wrong[2] = HIDPP20_ERROR_FEATURE_IDX;
        wrong[3] = 0x07;
        wrong[4] = (fn_id << 4) | ((sw_id % 15) + 1);
        wrong[5] = 0x08;
        reads.push_back(Ok(wrong));

        let mut err_pkt = vec![0u8; 20];
        err_pkt[0] = REPORT_LONG;
        err_pkt[1] = 0xFF;
        err_pkt[2] = HIDPP20_ERROR_FEATURE_IDX;
        err_pkt[3] = 0x07;
        err_pkt[4] = (fn_id << 4) | sw_id;
        err_pkt[5] = 0x03; // OutOfRange
        reads.push_back(Ok(err_pkt));
    });

    let mut disp = TransportDispatcher::with_clock(mock, clock);
    let err = disp
        .send_request(
            0xFF,
            0x07,
            0x03,
            &[0x00, 0x00, 0x01],
            Duration::from_millis(200),
        )
        .unwrap_err();
    assert!(matches!(
        err,
        HidppError::ProtocolV2 {
            feature_index: 0x07,
            function_id: 0x03,
            code: Hidpp20ErrorCode::OutOfRange
        }
    ));

    // HID++ 1.0 error report (0x8F)
    let clock2 = FakeClock::new();
    let mut mock2 = MockTransport::new("/dev/hidraw0", 0xC52B).with_clock(clock2.clone());
    mock2.set_responder(|_req, reads| {
        reads.push_back(Ok(vec![
            REPORT_SHORT,
            0x01,
            HIDPP10_ERROR_SUB_ID,
            0x00,
            0x00,
            0x08, // ERR_UNKNOWN_DEVICE
            0x00,
        ]));
    });
    let mut disp2 = TransportDispatcher::with_clock(mock2, clock2);
    let err2 = disp2
        .send_request(0x01, 0x00, 0x00, &[0x00, 0x05], Duration::from_millis(200))
        .unwrap_err();
    assert!(matches!(
        err2,
        HidppError::ProtocolV1 {
            sub_id: 0x00,
            code: 0x08
        }
    ));
}

#[test]
fn software_id_wraps_and_output_falls_back_to_feature_report() {
    let clock = FakeClock::new();
    let mut mock = MockTransport::new("/dev/hidraw0", 0xB020).with_clock(clock.clone());
    mock.fail_output_write = true;
    mock.set_responder(|req, reads| {
        let sw_id = req[3] & 0x0F;
        let fn_id = req[3] >> 4;
        assert_ne!(sw_id, 0);
        reads.push_back(Ok(make_long_reply(0xFF, 0x00, fn_id, sw_id, &[0x05])));
    });

    let mut disp = TransportDispatcher::with_clock(mock, clock);
    let mut seen_sw_ids = Vec::new();
    for _ in 0..17 {
        let _ = disp
            .send_request(0xFF, 0x00, 0x00, &[0x22, 0x01], Duration::from_millis(200))
            .unwrap();
        let req = disp.transport().written_feature.last().unwrap();
        seen_sw_ids.push(req[3] & 0x0F);
    }

    assert_eq!(disp.transport().written_output.len(), 0);
    assert_eq!(disp.transport().written_feature.len(), 17);
    assert_eq!(
        seen_sw_ids,
        vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 1, 2]
    );
}

#[test]
fn request_times_out_on_monotonic_clock() {
    let clock = FakeClock::new();
    let mock = MockTransport::new("/dev/hidraw0", 0xC52B).with_clock(clock.clone());
    let mut disp = TransportDispatcher::with_clock(mock, clock);

    let err = disp
        .send_request(0x01, 0x07, 0x02, &[0x00], Duration::from_millis(250))
        .unwrap_err();
    assert!(matches!(
        err,
        HidppError::Timeout {
            device_index: 0x01,
            feature_index: 0x07,
            function_id: 0x02
        }
    ));
}
