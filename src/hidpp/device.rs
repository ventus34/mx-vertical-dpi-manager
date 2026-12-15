//! Logical HID++ 2.0 device representation decoupled from physical transport ownership.

use std::collections::HashMap;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::hidpp::features::battery::{self, BatteryInfo};
use crate::hidpp::features::controls::{self, ControlInfo, DivertedButtonTracker};
use crate::hidpp::features::device_name;
use crate::hidpp::features::dpi::{self, DpiCapabilities, DpiReading, SetDpiOutcome};
use crate::hidpp::features::resolve_feature_index;
use crate::hidpp::packet::{
    FEATURE_BATTERY_STATUS, FEATURE_REPROG_CONTROLS_V4, FEATURE_UNIFIED_BATTERY,
};
use crate::hidpp::transport::{
    Clock, HidTransport, TransportDispatcher, TransportId, UnsolicitedEvent,
};
use crate::hidpp::{Hidpp20ErrorCode, HidppError};

/// How a logical HID++ device is connected to the host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConnectionKind {
    DirectUsb,
    Bluetooth,
    Receiver(String),
}

impl fmt::Display for ConnectionKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DirectUsb => write!(f, "USB Wired"),
            Self::Bluetooth => write!(f, "Bluetooth"),
            Self::Receiver(name) => write!(f, "via {name}"),
        }
    }
}

/// Logical HID++ device identified by `(transport_id, device_index)`.
/// Never owns or closes the underlying physical transport handle.
#[derive(Debug, Clone)]
pub struct LogicalDevice {
    pub transport_id: TransportId,
    pub device_index: u8,
    pub name: String,
    pub connection_kind: ConnectionKind,
    pub supports_adjustable_dpi: bool,
    pub feature_cache: HashMap<u16, u8>,
    pub dpi_capabilities: Option<DpiCapabilities>,
    pub controls: Vec<ControlInfo>,
    pub diverted_cids: Vec<u16>,
    pub button_tracker: DivertedButtonTracker,
    unconfirmed_diversions: Vec<u16>,
}

impl LogicalDevice {
    pub fn new(
        transport_id: TransportId,
        device_index: u8,
        name: String,
        connection_kind: ConnectionKind,
        supports_adjustable_dpi: bool,
        feature_cache: HashMap<u16, u8>,
    ) -> Self {
        Self {
            transport_id,
            device_index,
            name,
            connection_kind,
            supports_adjustable_dpi,
            feature_cache,
            dpi_capabilities: None,
            controls: Vec::new(),
            diverted_cids: Vec::new(),
            button_tracker: DivertedButtonTracker::default(),
            unconfirmed_diversions: Vec::new(),
        }
    }

    pub fn invalidate_session_caches(&mut self) {
        self.feature_cache.clear();
        self.diverted_cids.clear();
        self.unconfirmed_diversions.clear();
        self.button_tracker.reset();
    }

    pub fn refresh_name<T: HidTransport, C: Clock>(
        &mut self,
        disp: &mut TransportDispatcher<T, C>,
    ) -> Result<Option<String>, HidppError> {
        let name = device_name::read_device_name(disp, self.device_index, &mut self.feature_cache)?;
        if let Some(ref n) = name {
            self.name = n.clone();
        }
        Ok(name)
    }

    pub fn get_battery<T: HidTransport, C: Clock>(
        &mut self,
        disp: &mut TransportDispatcher<T, C>,
    ) -> Result<Option<BatteryInfo>, HidppError> {
        battery::read_battery(disp, self.device_index, &mut self.feature_cache)
    }

    pub fn get_dpi<T: HidTransport, C: Clock>(
        &mut self,
        disp: &mut TransportDispatcher<T, C>,
    ) -> Result<Option<DpiReading>, HidppError> {
        dpi::read_dpi(disp, self.device_index, &mut self.feature_cache)
    }

    pub fn get_supported_dpi<T: HidTransport, C: Clock>(
        &mut self,
        disp: &mut TransportDispatcher<T, C>,
    ) -> Result<Option<DpiCapabilities>, HidppError> {
        let caps = dpi::read_supported_dpi(disp, self.device_index, &mut self.feature_cache)?;
        if caps.is_some() {
            self.dpi_capabilities = caps.clone();
        }
        Ok(caps)
    }

    pub fn set_dpi<T: HidTransport, C: Clock>(
        &mut self,
        disp: &mut TransportDispatcher<T, C>,
        dpi_val: u16,
    ) -> Result<SetDpiOutcome, HidppError> {
        dpi::write_dpi(disp, self.device_index, &mut self.feature_cache, dpi_val)
    }

    pub fn check_dpi_support(&self, dpi: u16) -> Result<(), String> {
        if let Some(ref caps) = self.dpi_capabilities
            && !caps.contains(dpi)
        {
            return Err(format!(
                "DPI {dpi} is not supported by {} (range {}..={})",
                self.name,
                caps.min().unwrap_or(0),
                caps.max().unwrap_or(0)
            ));
        }
        Ok(())
    }

    /// Discover supported controls and divert only verified divertable top buttons (`0x00FD`, `0x00D7`).
    pub fn set_top_buttons_diverted<T: HidTransport, C: Clock>(
        &mut self,
        disp: &mut TransportDispatcher<T, C>,
        divert: bool,
    ) -> Result<Vec<u16>, HidppError> {
        self.update_top_buttons(disp, divert, false)?;
        Ok(self.diverted_cids.clone())
    }

    /// Check the current hardware flags so a HID++ reset can be detected independently of DPI.
    pub(crate) fn reconcile_top_buttons<T: HidTransport, C: Clock>(
        &mut self,
        disp: &mut TransportDispatcher<T, C>,
        divert: bool,
    ) -> Result<(), HidppError> {
        self.update_top_buttons(disp, divert, true)
    }

    fn update_top_buttons<T: HidTransport, C: Clock>(
        &mut self,
        disp: &mut TransportDispatcher<T, C>,
        divert: bool,
        check_hardware: bool,
    ) -> Result<(), HidppError> {
        let candidates = if divert {
            if self.controls.is_empty() {
                self.controls =
                    controls::discover_controls(disp, self.device_index, &mut self.feature_cache)?;
            }
            controls::select_divertable_top_buttons(&self.controls)
        } else {
            self.button_tracker.reset();
            self.claimed_buttons()
        };

        let mut first_error = None;
        for cid in candidates {
            if check_hardware {
                match controls::get_cid_divert(
                    disp,
                    self.device_index,
                    &mut self.feature_cache,
                    cid,
                ) {
                    Ok(diverted) => {
                        self.record_diversion(cid, diverted);
                        if diverted == divert {
                            continue;
                        }
                    }
                    Err(HidppError::ProtocolV2 {
                        code: Hidpp20ErrorCode::InvalidFunctionId | Hidpp20ErrorCode::Unsupported,
                        ..
                    }) => {}
                    Err(error) if error.requires_rediscovery() => return Err(error),
                    Err(error) if divert => {
                        first_error.get_or_insert(error);
                        continue;
                    }
                    // Release an owned control even if its status could not be read.
                    Err(_) => {}
                }
            }

            if divert
                && !self.diverted_cids.contains(&cid)
                && !self.unconfirmed_diversions.contains(&cid)
            {
                // The device can apply the write even if its acknowledgement is lost.
                self.unconfirmed_diversions.push(cid);
            }
            match self.set_cid_divert(disp, cid, divert) {
                Ok(()) => self.record_diversion(cid, divert),
                Err(error) if error.requires_rediscovery() => return Err(error),
                Err(error) => {
                    first_error.get_or_insert(error);
                }
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    pub(crate) fn claimed_buttons(&self) -> Vec<u16> {
        self.diverted_cids
            .iter()
            .chain(&self.unconfirmed_diversions)
            .copied()
            .collect()
    }

    pub(crate) fn restore_button_claims(&mut self, cids: &[u16]) {
        for &cid in cids {
            if !self.diverted_cids.contains(&cid) && !self.unconfirmed_diversions.contains(&cid) {
                self.unconfirmed_diversions.push(cid);
            }
        }
    }

    fn record_diversion(&mut self, cid: u16, diverted: bool) {
        self.unconfirmed_diversions.retain(|&entry| entry != cid);
        if diverted {
            if !self.diverted_cids.contains(&cid) {
                self.diverted_cids.push(cid);
            }
        } else {
            self.diverted_cids.retain(|&entry| entry != cid);
            self.button_tracker.forget(cid);
        }
    }

    /// Directly divert or undivert a specific CID (primarily for low-level tests or cleanup).
    pub fn set_cid_divert<T: HidTransport, C: Clock>(
        &mut self,
        disp: &mut TransportDispatcher<T, C>,
        cid: u16,
        divert: bool,
    ) -> Result<(), HidppError> {
        controls::set_cid_divert(
            disp,
            self.device_index,
            &mut self.feature_cache,
            cid,
            divert,
        )
    }

    /// Best-effort release of any currently diverted CIDs on shutdown or handoff.
    pub fn release_diverted_controls<T: HidTransport, C: Clock>(
        &mut self,
        disp: &mut TransportDispatcher<T, C>,
    ) {
        let _ = self.update_top_buttons(disp, false, false);
    }

    /// Cached feature index for `0x1B04`, if discovered.
    pub fn reprog_controls_index(&self) -> Option<u8> {
        self.feature_cache
            .get(&FEATURE_REPROG_CONTROLS_V4)
            .copied()
            .filter(|&idx| idx != 0)
    }

    /// Process an unsolicited event routed for this device.
    pub fn handle_event(&mut self, evt: &UnsolicitedEvent) -> Option<DeviceEvent> {
        if evt.transport_id != self.transport_id || evt.device_index != self.device_index {
            return None;
        }

        if let Some(reprog_idx) = self.reprog_controls_index()
            && evt.feature_index == reprog_idx
        {
            let pressed = self
                .button_tracker
                .process_event(evt.event_id, evt.as_slice());
            let matching_top: Vec<u16> = pressed
                .into_iter()
                .filter(|cid| self.diverted_cids.contains(cid))
                .collect();
            if !matching_top.is_empty() {
                return Some(DeviceEvent::DivertedButtonsPressed(matching_top));
            }
            return None;
        }

        if let Some(&unified_idx) = self.feature_cache.get(&FEATURE_UNIFIED_BATTERY)
            && unified_idx != 0
            && evt.feature_index == unified_idx
            && let Some(info) =
                battery::decode_battery_notification(true, evt.event_id, evt.as_slice())
        {
            return Some(DeviceEvent::BatteryUpdated(info));
        }

        if let Some(&bat_idx) = self.feature_cache.get(&FEATURE_BATTERY_STATUS)
            && bat_idx != 0
            && evt.feature_index == bat_idx
            && let Some(info) =
                battery::decode_battery_notification(false, evt.event_id, evt.as_slice())
        {
            return Some(DeviceEvent::BatteryUpdated(info));
        }

        None
    }

    /// Ensure feature index for `feature_id` is cached.
    pub fn ensure_feature<T: HidTransport, C: Clock>(
        &mut self,
        disp: &mut TransportDispatcher<T, C>,
        feature_id: u16,
    ) -> Result<Option<u8>, HidppError> {
        resolve_feature_index(disp, self.device_index, &mut self.feature_cache, feature_id)
    }
}

/// Decoded hardware events emitted for a logical device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeviceEvent {
    DivertedButtonsPressed(Vec<u16>),
    BatteryUpdated(BatteryInfo),
}
