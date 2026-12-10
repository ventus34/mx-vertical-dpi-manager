//! Feature `0x0005` (`DEVICE_NAME`) decoder.

use std::collections::HashMap;

use crate::hidpp::HidppError;
use crate::hidpp::features::{DEFAULT_REQUEST_TIMEOUT, resolve_feature_index};
use crate::hidpp::packet::FEATURE_DEVICE_NAME;
use crate::hidpp::transport::{Clock, HidTransport, TransportDispatcher};

const MAX_DEVICE_NAME_LEN: usize = 64;

/// Query the human-readable device name via Feature `0x0005`.
pub fn read_device_name<T: HidTransport, C: Clock>(
    dispatcher: &mut TransportDispatcher<T, C>,
    device_index: u8,
    cache: &mut HashMap<u16, u8>,
) -> Result<Option<String>, HidppError> {
    let Some(feat_idx) = resolve_feature_index(dispatcher, device_index, cache, FEATURE_DEVICE_NAME)?
    else {
        return Ok(None);
    };

    // Function 0: getNameCount
    let count_resp = dispatcher.send_request(
        device_index,
        feat_idx,
        0x00,
        &[],
        DEFAULT_REQUEST_TIMEOUT,
    )?;
    if count_resp.param_len == 0 {
        return Ok(None);
    }

    let name_len = usize::from(count_resp.params[0]);
    if name_len == 0 || name_len > MAX_DEVICE_NAME_LEN {
        return Ok(None);
    }

    let mut raw_bytes = Vec::with_capacity(name_len);
    let mut offset = 0usize;
    while offset < name_len {
        let resp = dispatcher.send_request(
            device_index,
            feat_idx,
            0x01,
            &[offset as u8],
            DEFAULT_REQUEST_TIMEOUT,
        )?;
        let take = (name_len - offset).min(resp.param_len).min(16);
        if take == 0 {
            break;
        }
        raw_bytes.extend_from_slice(&resp.params[..take]);
        offset += take;
    }

    let name = String::from_utf8_lossy(&raw_bytes)
        .trim_end_matches('\0')
        .trim()
        .to_string();
    Ok(if name.is_empty() { None } else { Some(name) })
}
