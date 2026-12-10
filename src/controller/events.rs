//! Typed engine events emitted by the HID worker.

use crate::controller::state::EngineSnapshot;
use crate::hidpp::features::battery::BatteryInfo;
use crate::hidpp::features::dpi::SetDpiOutcome;

#[derive(Debug, Clone)]
pub enum EngineEvent {
    SnapshotChanged(Box<EngineSnapshot>),
    DpiChanged {
        dpi: u16,
        device_name: String,
        outcome: SetDpiOutcome,
        notify_user: bool,
    },
    BatteryUpdated(BatteryInfo),
    ErrorOccurred(String),
    ShuttingDown,
}
