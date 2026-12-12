//! Feature `0x1B04` (`REPROG_CONTROLS_V4`) discovery, diversion, and press/release tracking.

use std::collections::HashMap;

use crate::hidpp::HidppError;
use crate::hidpp::features::{DEFAULT_REQUEST_TIMEOUT, resolve_feature_index};
use crate::hidpp::packet::{FEATURE_REPROG_CONTROLS_V4, TOP_BUTTON_CIDS};
use crate::hidpp::transport::{Clock, HidTransport, TransportDispatcher};

pub const FLAG_DIVERTABLE: u16 = 0x0020;
pub const FLAG_PERSISTENTLY_DIVERTABLE: u16 = 0x0040;
pub const FLAG_RAW_XY: u16 = 0x0200;

const DIVERT_FLAG: u8 = 0x01;
const DVALID_FLAG: u8 = 0x02;

/// Control descriptor returned by `0x1B04` Fn 1 (`getCidInfo`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ControlInfo {
    pub index: u8,
    pub cid: u16,
    pub task_id: u16,
    pub flags: u16,
    pub pos: u8,
    pub group: u8,
    pub group_mask: u8,
}

impl ControlInfo {
    pub fn is_divertable(&self) -> bool {
        (self.flags & FLAG_DIVERTABLE) != 0
    }
}

/// Query all controls exposed by `0x1B04` (`getCount` + `getCidInfo`).
pub fn discover_controls<T: HidTransport, C: Clock>(
    dispatcher: &mut TransportDispatcher<T, C>,
    device_index: u8,
    cache: &mut HashMap<u16, u8>,
) -> Result<Vec<ControlInfo>, HidppError> {
    let Some(feat_idx) =
        resolve_feature_index(dispatcher, device_index, cache, FEATURE_REPROG_CONTROLS_V4)?
    else {
        return Ok(Vec::new());
    };

    let count_resp =
        dispatcher.send_request(device_index, feat_idx, 0x00, &[], DEFAULT_REQUEST_TIMEOUT)?;
    if count_resp.param_len == 0 {
        return Ok(Vec::new());
    }

    let count = count_resp.params[0].min(64);
    let mut controls = Vec::with_capacity(usize::from(count));

    for idx in 0..count {
        let info_resp = dispatcher.send_request(
            device_index,
            feat_idx,
            0x01,
            &[idx],
            DEFAULT_REQUEST_TIMEOUT,
        )?;
        let p = info_resp.as_slice();
        if p.len() < 9 {
            return Err(HidppError::MalformedPayload(
                "getCidInfo response too short".into(),
            ));
        }

        let cid = u16::from_be_bytes([p[0], p[1]]);
        let task_id = u16::from_be_bytes([p[2], p[3]]);
        let flags = u16::from(p[4]) | (u16::from(p[8]) << 8);
        controls.push(ControlInfo {
            index: idx,
            cid,
            task_id,
            flags,
            pos: p[5],
            group: p[6],
            group_mask: p[7],
        });
    }

    Ok(controls)
}

/// Filter known top-button CIDs (`0x00FD`, `0x00D7`) that the device reports as divertable.
pub fn select_divertable_top_buttons(controls: &[ControlInfo]) -> Vec<u16> {
    TOP_BUTTON_CIDS
        .iter()
        .copied()
        .filter(|candidate| {
            controls
                .iter()
                .any(|c| c.cid == *candidate && c.is_divertable())
        })
        .collect()
}

/// Read the temporary diversion flag with `0x1B04` Fn 2 (`getCidReporting`).
pub fn get_cid_divert<T: HidTransport, C: Clock>(
    dispatcher: &mut TransportDispatcher<T, C>,
    device_index: u8,
    cache: &mut HashMap<u16, u8>,
    cid: u16,
) -> Result<bool, HidppError> {
    let Some(feat_idx) =
        resolve_feature_index(dispatcher, device_index, cache, FEATURE_REPROG_CONTROLS_V4)?
    else {
        return Err(HidppError::UnsupportedFeature(FEATURE_REPROG_CONTROLS_V4));
    };

    let cid_bytes = cid.to_be_bytes();
    let response = dispatcher.send_request(
        device_index,
        feat_idx,
        0x02,
        &cid_bytes,
        DEFAULT_REQUEST_TIMEOUT,
    )?;
    let params = response.as_slice();
    if params.len() < 3 || params[..2] != cid_bytes {
        return Err(HidppError::MalformedPayload(
            "getCidReporting response does not match the requested control".into(),
        ));
    }

    Ok(params[2] & DIVERT_FLAG != 0)
}

/// Enable or disable software diversion via `0x1B04` Fn 3 (`setCidReporting`) with `dvalid` set.
pub fn set_cid_divert<T: HidTransport, C: Clock>(
    dispatcher: &mut TransportDispatcher<T, C>,
    device_index: u8,
    cache: &mut HashMap<u16, u8>,
    cid: u16,
    divert: bool,
) -> Result<(), HidppError> {
    let Some(feat_idx) =
        resolve_feature_index(dispatcher, device_index, cache, FEATURE_REPROG_CONTROLS_V4)?
    else {
        return Err(HidppError::UnsupportedFeature(FEATURE_REPROG_CONTROLS_V4));
    };

    let cid_bytes = cid.to_be_bytes();
    let flags = if divert {
        DIVERT_FLAG | DVALID_FLAG
    } else {
        DVALID_FLAG
    };

    dispatcher.send_request(
        device_index,
        feat_idx,
        0x03,
        &[cid_bytes[0], cid_bytes[1], flags, 0x00, 0x00],
        DEFAULT_REQUEST_TIMEOUT,
    )?;
    Ok(())
}

/// Tracks currently held CIDs across `0x1B04` Event 0 (`divertedButtonsEvent`) notifications
/// so held buttons and releases do not trigger duplicate preset cycles.
#[derive(Debug, Default, Clone)]
pub struct DivertedButtonTracker {
    pressed_cids: Vec<u16>,
}

impl DivertedButtonTracker {
    pub fn reset(&mut self) {
        self.pressed_cids.clear();
    }

    pub fn pressed_cids(&self) -> &[u16] {
        &self.pressed_cids
    }

    pub(in crate::hidpp) fn forget(&mut self, cid: u16) {
        self.pressed_cids.retain(|&pressed| pressed != cid);
    }

    /// Process a `0x1B04` notification payload (`params[0..8]` = up to 4 big-endian `u16` CIDs).
    /// Returns only newly pressed (rising-edge) CIDs.
    pub fn process_event(&mut self, event_id: u8, params: &[u8]) -> Vec<u16> {
        if event_id != 0x00 {
            return Vec::new();
        }

        let mut current = Vec::with_capacity(4);
        for &chunk in params.as_chunks::<2>().0.iter().take(4) {
            let cid = u16::from_be_bytes([chunk[0], chunk[1]]);
            if cid != 0 && !current.contains(&cid) {
                current.push(cid);
            }
        }

        let newly_pressed: Vec<u16> = current
            .iter()
            .copied()
            .filter(|cid| !self.pressed_cids.contains(cid))
            .collect();

        self.pressed_cids = current;
        newly_pressed
    }
}
