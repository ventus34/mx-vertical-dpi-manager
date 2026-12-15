//! Physical transport ownership pool and HID++ device discovery.

use std::collections::{HashMap, HashSet};

use tracing::debug;

use crate::hidpp::HidppError;
use crate::hidpp::device::{ConnectionKind, LogicalDevice};
use crate::hidpp::features::{device_name, resolve_feature_index};
use crate::hidpp::packet::{
    FEATURE_ADJUSTABLE_DPI, FEATURE_DEVICE_NAME, FEATURE_EXTENDED_ADJUSTABLE_DPI,
    FEATURE_FEATURE_SET, LOGITECH_VID,
};
use crate::hidpp::transport::{
    Clock, HidTransport, HidapiTransport, SystemClock, TransportDispatcher, TransportId,
};

/// Known Logitech wireless receiver PIDs.
pub fn receiver_name_for_pid(product_id: u16) -> Option<&'static str> {
    match product_id {
        0xC52B | 0xC532 => Some("Unifying Receiver"),
        0xC539 => Some("Nano Receiver"),
        0xC548 => Some("Logi Bolt Receiver"),
        0xC52F => Some("Lightspeed Receiver"),
        _ => None,
    }
}

/// Known direct Logitech MX Vertical device PIDs and connection hints.
pub fn known_device_info(product_id: u16) -> Option<(&'static str, ConnectionKind)> {
    match product_id {
        0xC08A => Some(("MX Vertical (USB Wired)", ConnectionKind::DirectUsb)),
        0xB020 => Some(("MX Vertical (Bluetooth)", ConnectionKind::Bluetooth)),
        _ => None,
    }
}

/// Filter HID interfaces to candidate vendor HID++ collections.
pub fn is_candidate_hid_interface(usage_page: u16, _platform_is_mac_or_win: bool) -> bool {
    matches!(usage_page, 0xFF00 | 0xFF43 | 0xFFA0 | 0x0000)
}

/// Enumerates and opens physical HID transports.
pub trait TransportEnumerator<T: HidTransport>: Send {
    fn enumerate_candidates(&self) -> Result<Vec<TransportId>, HidppError>;
    fn open_transport(&self, id: &TransportId) -> Result<T, HidppError>;
}

/// Production `hidapi` enumerator.
#[derive(Debug, Default)]
pub struct HidapiEnumerator;

impl HidapiEnumerator {
    pub fn list_logitech_interfaces() -> Result<Vec<TransportId>, HidppError> {
        let api = hidapi::HidApi::new().map_err(|e| HidppError::TransportRead(e.to_string()))?;
        let mut results = Vec::new();
        let filter_usage = cfg!(any(target_os = "macos", target_os = "windows"));

        for info in api.device_list() {
            if info.vendor_id() != LOGITECH_VID {
                continue;
            }
            let usage_page = info.usage_page();
            if !is_candidate_hid_interface(usage_page, filter_usage) {
                continue;
            }
            #[cfg(target_os = "windows")]
            if usage_page == 0xFF00 && matches!(info.usage(), 0x0001 | 0x0004) {
                continue;
            }

            let path = info.path().to_string_lossy().into_owned();
            results.push(TransportId {
                path,
                vendor_id: info.vendor_id(),
                product_id: info.product_id(),
                serial_number: info.serial_number().map(str::to_string),
                interface_number: info.interface_number(),
                usage_page,
                usage: info.usage(),
                product_string: info.product_string().map(str::to_string),
            });
        }

        Ok(deduplicate_candidate_transports(results))
    }
}

/// Collapse multiple HID usage entries sharing the exact same OS `path` (e.g. macOS IOKit
/// reporting usages `0x0001`, `0x0002`, `0x0004` for one `DevSrvsID` handle), preferring
/// usage `0x0002` (HID++ long reports) while keeping distinct paths separate.
pub fn deduplicate_candidate_transports(raw: Vec<TransportId>) -> Vec<TransportId> {
    let mut out: Vec<TransportId> = Vec::with_capacity(raw.len());
    let mut path_to_idx: HashMap<String, usize> = HashMap::new();

    for candidate in raw {
        if let Some(&existing_idx) = path_to_idx.get(&candidate.path) {
            if out[existing_idx].usage != 0x0002 && candidate.usage == 0x0002 {
                out[existing_idx] = candidate;
            }
        } else {
            let idx = out.len();
            path_to_idx.insert(candidate.path.clone(), idx);
            out.push(candidate);
        }
    }

    out
}

impl TransportEnumerator<HidapiTransport> for HidapiEnumerator {
    fn enumerate_candidates(&self) -> Result<Vec<TransportId>, HidppError> {
        Self::list_logitech_interfaces()
    }

    fn open_transport(&self, id: &TransportId) -> Result<HidapiTransport, HidppError> {
        let api = hidapi::HidApi::new().map_err(|e| HidppError::TransportRead(e.to_string()))?;
        let c_path = std::ffi::CString::new(id.path.as_str())
            .map_err(|e| HidppError::TransportRead(format!("invalid HID path: {e}")))?;
        let device = api
            .open_path(&c_path)
            .map_err(|e| HidppError::TransportRead(e.to_string()))?;
        Ok(HidapiTransport::new(id.clone(), device))
    }
}

/// Owns open physical HID transport dispatchers keyed by `TransportId`.
/// Multiple logical devices on a receiver safely share one dispatcher here.
pub struct TransportPool<T: HidTransport, C: Clock = SystemClock> {
    transports: HashMap<TransportId, TransportDispatcher<T, C>>,
    clock: C,
}

impl<T: HidTransport, C: Clock + Clone> TransportPool<T, C> {
    pub fn with_clock(clock: C) -> Self {
        Self {
            transports: HashMap::new(),
            clock,
        }
    }

    pub fn clock(&self) -> &C {
        &self.clock
    }

    pub fn len(&self) -> usize {
        self.transports.len()
    }

    pub fn is_empty(&self) -> bool {
        self.transports.is_empty()
    }

    pub fn contains(&self, id: &TransportId) -> bool {
        self.transports.contains_key(id)
    }

    pub fn get_mut(&mut self, id: &TransportId) -> Option<&mut TransportDispatcher<T, C>> {
        self.transports.get_mut(id)
    }

    pub fn insert(&mut self, transport: T) -> &mut TransportDispatcher<T, C> {
        let id = transport.id().clone();
        self.transports
            .entry(id)
            .or_insert_with(|| TransportDispatcher::with_clock(transport, self.clock.clone()))
    }

    pub fn remove(&mut self, id: &TransportId) {
        self.transports.remove(id);
    }

    pub fn clear(&mut self) {
        self.transports.clear();
    }

    /// Close only transports that are no longer referenced by any active logical device.
    pub fn retain_referenced(&mut self, active_ids: &HashSet<TransportId>) {
        self.transports.retain(|id, _| active_ids.contains(id));
    }
}

impl<T: HidTransport> Default for TransportPool<T, SystemClock> {
    fn default() -> Self {
        Self::with_clock(SystemClock)
    }
}

fn infer_connection_kind(id: &TransportId) -> ConnectionKind {
    if let Some(rx_name) = receiver_name_for_pid(id.product_id) {
        return ConnectionKind::Receiver(rx_name.to_string());
    }
    if let Some((_, kind)) = known_device_info(id.product_id) {
        return kind;
    }
    if id.usage_page == 0xFF43
        || id
            .product_string
            .as_deref()
            .is_some_and(|s| s.to_ascii_lowercase().contains("bluetooth"))
    {
        ConnectionKind::Bluetooth
    } else {
        ConnectionKind::DirectUsb
    }
}

/// Discover all HID++ 2.0 logical devices across candidate transports.
/// Keeps physical transports open only for transports that host at least one discovered device.
pub fn discover_devices<E, T, C>(
    pool: &mut TransportPool<T, C>,
    enumerator: &E,
) -> Result<Vec<LogicalDevice>, HidppError>
where
    E: TransportEnumerator<T>,
    T: HidTransport,
    C: Clock + Clone,
{
    let candidates = deduplicate_candidate_transports(enumerator.enumerate_candidates()?);
    let mut detected: Vec<LogicalDevice> = Vec::new();
    let mut seen_logical: HashSet<(TransportId, u8)> = HashSet::new();
    let mut active_transports: HashSet<TransportId> = HashSet::new();

    for id in candidates {
        if !pool.contains(&id) {
            match enumerator.open_transport(&id) {
                Ok(t) => {
                    pool.insert(t);
                }
                Err(e) => {
                    debug!(transport = %id.short_label(), error = %e, "could not open candidate HID transport");
                    continue;
                }
            }
        }

        let Some(disp) = pool.get_mut(&id) else {
            continue;
        };

        let is_receiver = receiver_name_for_pid(id.product_id).is_some();
        let indices: &[u8] = if is_receiver {
            &[1, 2, 3, 4, 5, 6]
        } else {
            &[0xFF, 0x00]
        };

        let mut transport_disconnected = false;
        for &dev_idx in indices {
            let key = (id.clone(), dev_idx);
            if seen_logical.contains(&key) {
                continue;
            }

            let mut cache = HashMap::new();
            let name_idx =
                match resolve_feature_index(disp, dev_idx, &mut cache, FEATURE_DEVICE_NAME) {
                    Ok(v) => v,
                    Err(HidppError::Disconnected(_)) => {
                        transport_disconnected = true;
                        break;
                    }
                    Err(_) => continue,
                };

            let feat_set_idx = if name_idx.is_none() {
                match resolve_feature_index(disp, dev_idx, &mut cache, FEATURE_FEATURE_SET) {
                    Ok(v) => v,
                    Err(HidppError::Disconnected(_)) => {
                        transport_disconnected = true;
                        break;
                    }
                    Err(_) => None,
                }
            } else {
                None
            };

            if name_idx.is_none() && feat_set_idx.is_none() {
                continue;
            }

            let dpi_idx = resolve_feature_index(disp, dev_idx, &mut cache, FEATURE_ADJUSTABLE_DPI)
                .ok()
                .flatten();
            let ext_dpi_idx = if dpi_idx.is_none() {
                resolve_feature_index(disp, dev_idx, &mut cache, FEATURE_EXTENDED_ADJUSTABLE_DPI)
                    .ok()
                    .flatten()
            } else {
                None
            };
            let supports_dpi = dpi_idx.is_some() || ext_dpi_idx.is_some();

            let fallback_name = known_device_info(id.product_id)
                .map(|(n, _)| n.to_string())
                .or_else(|| id.product_string.clone())
                .unwrap_or_else(|| "Logitech Device".to_string());

            let name = device_name::read_device_name(disp, dev_idx, &mut cache)
                .ok()
                .flatten()
                .unwrap_or(fallback_name);

            let conn_kind = infer_connection_kind(&id);
            let mut dev =
                LogicalDevice::new(id.clone(), dev_idx, name, conn_kind, supports_dpi, cache);
            if supports_dpi && let Err(error) = dev.get_supported_dpi(disp) {
                debug!(device = %dev.name, %error, "could not read supported DPI during discovery");
            }

            seen_logical.insert(key);
            active_transports.insert(id.clone());
            detected.push(dev);

            if !is_receiver {
                break;
            }
        }

        if transport_disconnected {
            pool.remove(&id);
            active_transports.remove(&id);
            detected.retain(|device| device.transport_id != id);
        }
    }

    pool.retain_referenced(&active_transports);

    // Prioritize DPI-capable mice first so unrelated keyboards on slot 1 are not selected by default.
    detected.sort_by(|a, b| {
        b.supports_adjustable_dpi
            .cmp(&a.supports_adjustable_dpi)
            .then_with(|| a.transport_id.path.cmp(&b.transport_id.path))
            .then_with(|| a.device_index.cmp(&b.device_index))
    });

    Ok(detected)
}

pub mod mock {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    use crate::hidpp::HidppError;
    use crate::hidpp::discovery::TransportEnumerator;
    use crate::hidpp::transport::TransportId;
    use crate::hidpp::transport::mock::MockTransport;

    type TransportFactory = Box<dyn FnMut() -> Result<MockTransport, HidppError> + Send>;

    /// Deterministic mock enumerator for discovery, multi-receiver, and reconnect tests.
    #[derive(Default)]
    pub struct MockEnumerator {
        candidates: Mutex<Vec<TransportId>>,
        factories: Mutex<HashMap<TransportId, Arc<Mutex<TransportFactory>>>>,
    }

    impl MockEnumerator {
        pub fn new() -> Self {
            Self::default()
        }

        pub fn register_transport<F>(&self, id: TransportId, factory: F)
        where
            F: FnMut() -> Result<MockTransport, HidppError> + Send + 'static,
        {
            self.candidates.lock().unwrap().push(id.clone());
            self.factories
                .lock()
                .unwrap()
                .insert(id, Arc::new(Mutex::new(Box::new(factory))));
        }

        pub fn clear(&self) {
            self.candidates.lock().unwrap().clear();
            self.factories.lock().unwrap().clear();
        }
    }

    impl TransportEnumerator<MockTransport> for MockEnumerator {
        fn enumerate_candidates(&self) -> Result<Vec<TransportId>, HidppError> {
            Ok(self.candidates.lock().unwrap().clone())
        }

        fn open_transport(&self, id: &TransportId) -> Result<MockTransport, HidppError> {
            let factory = self
                .factories
                .lock()
                .unwrap()
                .get(id)
                .cloned()
                .ok_or_else(|| HidppError::Disconnected("no mock transport registered".into()))?;
            let mut guard = factory.lock().unwrap();
            (guard)()
        }
    }
}
