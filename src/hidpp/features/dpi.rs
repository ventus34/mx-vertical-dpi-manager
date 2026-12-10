//! Feature `0x2201` (`ADJUSTABLE_DPI`) and `0x2202` (`EXTENDED_ADJUSTABLE_DPI`) decoders.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::hidpp::HidppError;
use crate::hidpp::features::{DEFAULT_REQUEST_TIMEOUT, resolve_feature_index};
use crate::hidpp::packet::{FEATURE_ADJUSTABLE_DPI, FEATURE_EXTENDED_ADJUSTABLE_DPI};
use crate::hidpp::transport::{Clock, HidTransport, TransportDispatcher};

const MAX_EXPANDED_DPI_VALUES: usize = 2048;

/// Supported DPI values reported by a device sensor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DpiCapabilities {
    pub values: Vec<u16>,
}

impl DpiCapabilities {
    pub fn min(&self) -> Option<u16> {
        self.values.iter().copied().min()
    }

    pub fn max(&self) -> Option<u16> {
        self.values.iter().copied().max()
    }

    /// Estimate the step granularity between consecutive DPI values (defaults to 50).
    pub fn step_hint(&self) -> u16 {
        let mut min_diff: Option<u16> = None;
        for w in self.values.windows(2) {
            if w[1] > w[0] {
                let diff = w[1] - w[0];
                min_diff = Some(match min_diff {
                    Some(prev) => prev.min(diff),
                    None => diff,
                });
            }
        }
        min_diff.filter(|&d| d > 0).unwrap_or(50)
    }

    pub fn contains(&self, dpi: u16) -> bool {
        self.values.contains(&dpi)
    }

    pub fn nearest(&self, dpi: u16) -> Option<u16> {
        self.values.iter().copied().min_by_key(|&v| v.abs_diff(dpi))
    }
}

/// Current and factory-default sensor DPI values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DpiReading {
    pub current: u16,
    pub default: u16,
}

/// Outcome of requesting a sensor DPI change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SetDpiOutcome {
    /// Device echoed or read back the requested DPI.
    Confirmed { dpi: u16 },
    /// Device acknowledged the write (e.g. returned 0x0000), but read-back verification could not confirm.
    UnverifiedAck,
    /// Device acknowledged the write, but subsequent read-back reported a different DPI.
    Mismatch { requested: u16, observed: u16 },
}

impl SetDpiOutcome {
    pub fn is_accepted(&self) -> bool {
        matches!(self, Self::Confirmed { .. } | Self::UnverifiedAck)
    }
}

/// Parse `getSensorDpiList` (`0x2201` Fn 1) parameters starting at `sensorIdx` (`params[0]`).
/// Entries begin at `params[1..]`, using `0xE000 | step` to encode ranges.
pub fn parse_dpi_list_payload(params: &[u8]) -> Result<DpiCapabilities, HidppError> {
    if params.len() < 3 {
        return Err(HidppError::MalformedPayload(
            "DPI list response too short".into(),
        ));
    }

    parse_dpi_words(&params[1..])
}

/// Parse raw big-endian 16-bit DPI words/range markers (without leading header bytes).
pub fn parse_dpi_words(body: &[u8]) -> Result<DpiCapabilities, HidppError> {
    let mut values: Vec<u16> = Vec::new();
    let mut i = 0usize;

    while i + 2 <= body.len() {
        let word = u16::from_be_bytes([body[i], body[i + 1]]);
        if word == 0 {
            break;
        }

        if (word >> 13) == 0b111 {
            let step = word & 0x1FFF;
            if step == 0 {
                return Err(HidppError::MalformedPayload(
                    "DPI range has zero step".into(),
                ));
            }
            if i + 4 > body.len() {
                return Err(HidppError::MalformedPayload(
                    "truncated DPI step range".into(),
                ));
            }
            let last = u16::from_be_bytes([body[i + 2], body[i + 3]]);
            let prev = *values.last().ok_or_else(|| {
                HidppError::MalformedPayload("DPI range marker missing start value".into())
            })?;
            if last <= prev {
                return Err(HidppError::MalformedPayload(format!(
                    "invalid DPI range: end ({last}) <= start ({prev})"
                )));
            }

            let count = usize::from((last - prev) / step);
            if values.len().saturating_add(count) > MAX_EXPANDED_DPI_VALUES {
                return Err(HidppError::MalformedPayload(format!(
                    "DPI range exceeds maximum {MAX_EXPANDED_DPI_VALUES} entries"
                )));
            }

            let mut cur = u32::from(prev) + u32::from(step);
            let limit = u32::from(last);
            while cur <= limit {
                values.push(cur as u16);
                cur += u32::from(step);
            }
            i += 4;
        } else {
            if values.len() >= MAX_EXPANDED_DPI_VALUES {
                return Err(HidppError::MalformedPayload(format!(
                    "DPI list exceeds maximum {MAX_EXPANDED_DPI_VALUES} entries"
                )));
            }
            values.push(word);
            i += 2;
        }
    }

    if values.is_empty() {
        return Err(HidppError::MalformedPayload(
            "DPI list contained no values".into(),
        ));
    }

    Ok(DpiCapabilities { values })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DpiFeatureKind {
    Standard(u8),
    Extended(u8),
}

fn resolve_dpi_feature<T: HidTransport, C: Clock>(
    dispatcher: &mut TransportDispatcher<T, C>,
    device_index: u8,
    cache: &mut HashMap<u16, u8>,
) -> Result<Option<DpiFeatureKind>, HidppError> {
    if let Some(idx) =
        resolve_feature_index(dispatcher, device_index, cache, FEATURE_ADJUSTABLE_DPI)?
    {
        return Ok(Some(DpiFeatureKind::Standard(idx)));
    }
    if let Some(idx) = resolve_feature_index(
        dispatcher,
        device_index,
        cache,
        FEATURE_EXTENDED_ADJUSTABLE_DPI,
    )? {
        return Ok(Some(DpiFeatureKind::Extended(idx)));
    }
    Ok(None)
}

fn read_extended_dpi_raw<T: HidTransport, C: Clock>(
    dispatcher: &mut TransportDispatcher<T, C>,
    device_index: u8,
    feat_idx: u8,
) -> Result<(u16, u16, u8), HidppError> {
    let resp = dispatcher.send_request(
        device_index,
        feat_idx,
        0x05,
        &[0x00],
        DEFAULT_REQUEST_TIMEOUT,
    )?;
    if resp.param_len < 5 {
        return Err(HidppError::MalformedPayload(
            "extended getSensorDpi response too short".into(),
        ));
    }
    let dpi_x = u16::from_be_bytes([resp.params[1], resp.params[2]]);
    let dpi_y = u16::from_be_bytes([resp.params[3], resp.params[4]]);
    let lod = if resp.param_len >= 6 {
        resp.params[5]
    } else {
        0
    };
    Ok((dpi_x, dpi_y, lod))
}

/// Query current and default DPI (`0x2201` Fn 2, or `0x2202` Fn 5 fallback).
pub fn read_dpi<T: HidTransport, C: Clock>(
    dispatcher: &mut TransportDispatcher<T, C>,
    device_index: u8,
    cache: &mut HashMap<u16, u8>,
) -> Result<Option<DpiReading>, HidppError> {
    let Some(kind) = resolve_dpi_feature(dispatcher, device_index, cache)? else {
        return Ok(None);
    };

    match kind {
        DpiFeatureKind::Standard(feat_idx) => {
            let resp = dispatcher.send_request(
                device_index,
                feat_idx,
                0x02,
                &[0x00],
                DEFAULT_REQUEST_TIMEOUT,
            )?;
            if resp.param_len < 5 {
                return Err(HidppError::MalformedPayload(
                    "getSensorDpi response too short".into(),
                ));
            }
            let default = u16::from_be_bytes([resp.params[3], resp.params[4]]);
            let raw_current = u16::from_be_bytes([resp.params[1], resp.params[2]]);
            let current = if raw_current == 0 {
                default
            } else {
                raw_current
            };
            Ok(Some(DpiReading { current, default }))
        }
        DpiFeatureKind::Extended(feat_idx) => {
            let (dpi_x, _dpi_y, _lod) = read_extended_dpi_raw(dispatcher, device_index, feat_idx)?;
            Ok(Some(DpiReading {
                current: dpi_x,
                default: dpi_x,
            }))
        }
    }
}

/// Query supported DPI values (`0x2201` Fn 1, or `0x2202` Fn 2 fallback).
pub fn read_supported_dpi<T: HidTransport, C: Clock>(
    dispatcher: &mut TransportDispatcher<T, C>,
    device_index: u8,
    cache: &mut HashMap<u16, u8>,
) -> Result<Option<DpiCapabilities>, HidppError> {
    let Some(kind) = resolve_dpi_feature(dispatcher, device_index, cache)? else {
        return Ok(None);
    };

    match kind {
        DpiFeatureKind::Standard(feat_idx) => {
            let resp = dispatcher.send_request(
                device_index,
                feat_idx,
                0x01,
                &[0x00],
                DEFAULT_REQUEST_TIMEOUT,
            )?;
            parse_dpi_list_payload(resp.as_slice()).map(Some)
        }
        DpiFeatureKind::Extended(feat_idx) => {
            let mut body = Vec::new();
            for page in 0..8u8 {
                let resp = dispatcher.send_request(
                    device_index,
                    feat_idx,
                    0x02,
                    &[0x00, 0x00, page],
                    DEFAULT_REQUEST_TIMEOUT,
                )?;
                if resp.param_len <= 3 {
                    break;
                }
                let chunk = &resp.as_slice()[3..];
                body.extend_from_slice(chunk);
                if chunk.len() >= 2 && chunk[chunk.len() - 2..] == [0x00, 0x00] {
                    break;
                }
            }
            parse_dpi_words(&body).map(Some)
        }
    }
}

/// Set sensor DPI and verify against echo or read-back.
pub fn write_dpi<T: HidTransport, C: Clock>(
    dispatcher: &mut TransportDispatcher<T, C>,
    device_index: u8,
    cache: &mut HashMap<u16, u8>,
    dpi: u16,
) -> Result<SetDpiOutcome, HidppError> {
    let Some(kind) = resolve_dpi_feature(dispatcher, device_index, cache)? else {
        return Err(HidppError::UnsupportedFeature(FEATURE_ADJUSTABLE_DPI));
    };

    let dpi_bytes = dpi.to_be_bytes();
    match kind {
        DpiFeatureKind::Standard(feat_idx) => {
            let resp = dispatcher.send_request(
                device_index,
                feat_idx,
                0x03,
                &[0x00, dpi_bytes[0], dpi_bytes[1]],
                DEFAULT_REQUEST_TIMEOUT,
            )?;
            if resp.param_len >= 3 {
                let echo = u16::from_be_bytes([resp.params[1], resp.params[2]]);
                if echo == dpi {
                    return Ok(SetDpiOutcome::Confirmed { dpi });
                }
            }
        }
        DpiFeatureKind::Extended(feat_idx) => {
            // Extended setSensorDpi (Fn 6): sensorIdx=0, dpiX, dpiY=dpi, lod (preserved)
            let lod = read_extended_dpi_raw(dispatcher, device_index, feat_idx)
                .map(|(_, _, lod)| lod)
                .unwrap_or(0);
            let resp = dispatcher.send_request(
                device_index,
                feat_idx,
                0x06,
                &[
                    0x00,
                    dpi_bytes[0],
                    dpi_bytes[1],
                    dpi_bytes[0],
                    dpi_bytes[1],
                    lod,
                ],
                DEFAULT_REQUEST_TIMEOUT,
            )?;
            if resp.param_len >= 3 {
                let echo = u16::from_be_bytes([resp.params[1], resp.params[2]]);
                if echo == dpi {
                    return Ok(SetDpiOutcome::Confirmed { dpi });
                }
            }
        }
    }

    // Read-back verification (needed for devices like MX Vertical that echo 0x0000)
    match read_dpi(dispatcher, device_index, cache) {
        Ok(Some(reading)) if reading.current == dpi => Ok(SetDpiOutcome::Confirmed { dpi }),
        Ok(Some(reading)) => Ok(SetDpiOutcome::Mismatch {
            requested: dpi,
            observed: reading.current,
        }),
        Ok(None) => Ok(SetDpiOutcome::UnverifiedAck),
        Err(HidppError::Disconnected(msg)) => Err(HidppError::Disconnected(msg)),
        Err(_) => Ok(SetDpiOutcome::UnverifiedAck),
    }
}
