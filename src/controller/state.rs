//! Runtime engine state snapshots separating desired DPI from observed hardware DPI.

use serde::{Deserialize, Serialize};

use crate::config::AppConfig;
use crate::hidpp::device::ConnectionKind;
use crate::hidpp::features::battery::BatteryInfo;
use crate::hidpp::features::dpi::DpiCapabilities;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConnectionState {
    Disconnected,
    Discovering,
    Connecting,
    Connected,
    Reconnecting,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DpiSyncState {
    Unknown,
    Confirmed,
    UnverifiedAck,
    Mismatch { requested: u16, observed: u16 },
    Error(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceSnapshot {
    pub name: String,
    pub connection: ConnectionKind,
    pub device_index: u8,
    pub product_id: u16,
    pub transport_path: String,
    pub supports_adjustable_dpi: bool,
    pub observed_dpi: Option<u16>,
    pub default_dpi: Option<u16>,
    pub supported_dpi: Option<DpiCapabilities>,
    pub battery: Option<BatteryInfo>,
    pub diverted_cids: Vec<u16>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EngineSnapshot {
    pub connection_state: ConnectionState,
    pub desired_dpi: u16,
    pub dpi_sync_state: DpiSyncState,
    pub device: Option<DeviceSnapshot>,
    pub config: AppConfig,
    pub last_error: Option<String>,
    pub reconnect_attempt: u32,
}
