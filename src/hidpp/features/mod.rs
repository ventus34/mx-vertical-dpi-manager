//! HID++ 2.0 feature decoders (device name, battery, DPI, reprogrammable controls).

pub mod battery;
pub mod controls;
pub mod device_name;
pub mod dpi;

use std::collections::HashMap;
use std::time::Duration;

use crate::hidpp::packet::FEATURE_ROOT;
use crate::hidpp::transport::{Clock, HidTransport, TransportDispatcher};
use crate::hidpp::{Hidpp20ErrorCode, HidppError};

pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_millis(400);

/// Resolve and cache the runtime feature index for a 16-bit HID++ 2.0 feature ID.
pub fn resolve_feature_index<T: HidTransport, C: Clock>(
    dispatcher: &mut TransportDispatcher<T, C>,
    device_index: u8,
    cache: &mut HashMap<u16, u8>,
    feature_id: u16,
) -> Result<Option<u8>, HidppError> {
    if let Some(&idx) = cache.get(&feature_id) {
        return Ok(if idx == 0 { None } else { Some(idx) });
    }

    let params = feature_id.to_be_bytes();
    match dispatcher.send_request(
        device_index,
        FEATURE_ROOT as u8,
        0x00,
        &params,
        DEFAULT_REQUEST_TIMEOUT,
    ) {
        Ok(resp) => {
            let idx = resp.params[0];
            cache.insert(feature_id, idx);
            Ok(if idx == 0 { None } else { Some(idx) })
        }
        Err(HidppError::ProtocolV2 {
            code:
                Hidpp20ErrorCode::InvalidFeatureIndex
                | Hidpp20ErrorCode::Unsupported
                | Hidpp20ErrorCode::InvalidFunctionId,
            ..
        }) => {
            cache.insert(feature_id, 0);
            Ok(None)
        }
        Err(e) => Err(e),
    }
}
