//! Features `0x1004` (`UNIFIED_BATTERY`) and `0x1000` (`BATTERY_STATUS`) decoders.

use std::collections::HashMap;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::hidpp::HidppError;
use crate::hidpp::features::{DEFAULT_REQUEST_TIMEOUT, resolve_feature_index};
use crate::hidpp::packet::{FEATURE_BATTERY_STATUS, FEATURE_UNIFIED_BATTERY};
use crate::hidpp::transport::{Clock, HidTransport, TransportDispatcher};

/// Coarse battery level approximation (used by `0x1004` when exact SoC is omitted).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BatteryLevel {
    Critical,
    Low,
    Good,
    Full,
}

impl fmt::Display for BatteryLevel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Critical => write!(f, "Critical"),
            Self::Low => write!(f, "Low"),
            Self::Good => write!(f, "Good"),
            Self::Full => write!(f, "Full"),
        }
    }
}

/// Battery charging status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BatteryChargeStatus {
    Discharging,
    Charging,
    AlmostFull,
    Full,
    SlowCharging,
    Error,
    Unknown(u8),
}

impl BatteryChargeStatus {
    pub fn is_charging(&self) -> bool {
        matches!(self, Self::Charging | Self::AlmostFull | Self::SlowCharging)
    }

    fn from_unified_byte(byte: u8) -> Self {
        match byte {
            0 => Self::Discharging,
            1 => Self::Charging,
            2 => Self::SlowCharging,
            3 => Self::Full,
            4 => Self::Error,
            other => Self::Unknown(other),
        }
    }

    fn from_legacy_byte(byte: u8) -> Self {
        match byte {
            0 => Self::Discharging,
            1 => Self::Charging,
            2 => Self::AlmostFull,
            3 => Self::Full,
            4 => Self::SlowCharging,
            other => Self::Unknown(other),
        }
    }
}

impl fmt::Display for BatteryChargeStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Discharging => write!(f, "Discharging"),
            Self::Charging => write!(f, "Charging"),
            Self::AlmostFull => write!(f, "Almost Full"),
            Self::Full => write!(f, "Full"),
            Self::SlowCharging => write!(f, "Slow Charging"),
            Self::Error => write!(f, "Charging Error"),
            Self::Unknown(code) => write!(f, "Unknown (0x{code:02X})"),
        }
    }
}

/// Decoded device battery state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatteryInfo {
    pub percentage: Option<u8>,
    pub level: Option<BatteryLevel>,
    pub status: BatteryChargeStatus,
    pub external_power: Option<bool>,
}

impl BatteryInfo {
    pub fn display_summary(&self) -> String {
        match (self.percentage, self.level) {
            (Some(pct), _) => format!("{pct}% ({})", self.status),
            (None, Some(lvl)) => format!("{lvl} ({})", self.status),
            (None, None) => format!("-- ({})", self.status),
        }
    }
}

/// Decode `0x1004` (`UNIFIED_BATTERY`) `getStatus` / Event 0 payload.
/// Layout: `params[0] = state_of_charge`, `params[1] = coarse_level_mask`,
/// `params[2] = charging_status`, `params[3] = external_power`.
pub fn parse_unified_battery(params: &[u8]) -> Result<BatteryInfo, HidppError> {
    if params.len() < 3 {
        return Err(HidppError::MalformedPayload(
            "unified battery response too short".into(),
        ));
    }

    let soc = params[0];
    let level_mask = params[1];
    let status = BatteryChargeStatus::from_unified_byte(params[2]);
    let external_power = params.get(3).map(|&b| b != 0);

    let level = match level_mask {
        x if (x & 0x08) != 0 => Some(BatteryLevel::Full),
        x if (x & 0x04) != 0 => Some(BatteryLevel::Good),
        x if (x & 0x02) != 0 => Some(BatteryLevel::Low),
        x if (x & 0x01) != 0 => Some(BatteryLevel::Critical),
        _ => None,
    };

    let percentage = if soc > 0 && soc <= 100 {
        Some(soc)
    } else if soc == 0 && level.is_none() {
        Some(0)
    } else {
        None
    };

    Ok(BatteryInfo {
        percentage,
        level,
        status,
        external_power,
    })
}

/// Decode `0x1000` (`BATTERY_STATUS`) `getBatteryLevelStatus` / Event 0 payload.
/// Layout: `params[0] = discharge_level`, `params[1] = next_level`, `params[2] = status`.
pub fn parse_battery_status(params: &[u8]) -> Result<BatteryInfo, HidppError> {
    if params.len() < 3 {
        return Err(HidppError::MalformedPayload(
            "battery status response too short".into(),
        ));
    }

    let pct = params[0];
    let status = BatteryChargeStatus::from_legacy_byte(params[2]);
    let percentage = if pct <= 100 { Some(pct) } else { None };

    Ok(BatteryInfo {
        percentage,
        level: None,
        status,
        external_power: None,
    })
}

/// Query battery info via `0x1004` (`UNIFIED_BATTERY`) first, falling back to `0x1000`.
pub fn read_battery<T: HidTransport, C: Clock>(
    dispatcher: &mut TransportDispatcher<T, C>,
    device_index: u8,
    cache: &mut HashMap<u16, u8>,
) -> Result<Option<BatteryInfo>, HidppError> {
    if let Some(feat_idx) =
        resolve_feature_index(dispatcher, device_index, cache, FEATURE_UNIFIED_BATTERY)?
    {
        let resp = dispatcher.send_request(
            device_index,
            feat_idx,
            0x01,
            &[],
            DEFAULT_REQUEST_TIMEOUT,
        )?;
        return parse_unified_battery(resp.as_slice()).map(Some);
    }

    if let Some(feat_idx) =
        resolve_feature_index(dispatcher, device_index, cache, FEATURE_BATTERY_STATUS)?
    {
        let resp = dispatcher.send_request(
            device_index,
            feat_idx,
            0x00,
            &[],
            DEFAULT_REQUEST_TIMEOUT,
        )?;
        return parse_battery_status(resp.as_slice()).map(Some);
    }

    Ok(None)
}

/// Decode an unsolicited battery Event 0 notification if applicable.
pub fn decode_battery_notification(
    is_unified: bool,
    event_id: u8,
    params: &[u8],
) -> Option<BatteryInfo> {
    if event_id != 0x00 {
        return None;
    }
    if is_unified {
        parse_unified_battery(params).ok()
    } else {
        parse_battery_status(params).ok()
    }
}
