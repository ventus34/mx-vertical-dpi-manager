//! Physical HID transport abstraction, monotonic clock, and request/event dispatcher.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use tracing::{debug, trace, warn};

use crate::hidpp::HidppError;
use crate::hidpp::packet::{HidppReport, IncomingPacket, MAX_HID_READ_LEN};

const MAX_EVENT_QUEUE_LEN: usize = 128;

/// Monotonic clock abstraction for deterministic timeout testing.
pub trait Clock: Send + Sync {
    fn now(&self) -> Instant;
    fn sleep(&self, duration: Duration);
}

/// Standard OS monotonic clock.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Instant {
        Instant::now()
    }

    fn sleep(&self, duration: Duration) {
        std::thread::sleep(duration);
    }
}

/// Stable identity metadata for a physical HID transport interface.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TransportId {
    pub path: String,
    pub vendor_id: u16,
    pub product_id: u16,
    pub serial_number: Option<String>,
    pub interface_number: i32,
    pub usage_page: u16,
    pub usage: u16,
    pub product_string: Option<String>,
}

impl TransportId {
    pub fn short_label(&self) -> String {
        if let Some(serial) = &self.serial_number {
            format!("0x{:04X}:{}", self.product_id, serial)
        } else {
            format!("0x{:04X}@{}", self.product_id, self.path)
        }
    }
}

/// Low-level physical HID interface operations.
pub trait HidTransport: Send {
    fn id(&self) -> &TransportId;
    fn write(&mut self, data: &[u8]) -> Result<usize, HidppError>;
    fn send_feature_report(&mut self, data: &[u8]) -> Result<usize, HidppError>;
    fn read_timeout(&mut self, buf: &mut [u8], timeout_ms: i32) -> Result<usize, HidppError>;
}

/// Production `hidapi` physical transport wrapper.
pub struct HidapiTransport {
    id: TransportId,
    device: hidapi::HidDevice,
}

impl HidapiTransport {
    pub fn new(id: TransportId, device: hidapi::HidDevice) -> Self {
        Self { id, device }
    }
}

impl HidTransport for HidapiTransport {
    fn id(&self) -> &TransportId {
        &self.id
    }

    fn write(&mut self, data: &[u8]) -> Result<usize, HidppError> {
        self.device
            .write(data)
            .map_err(|e| HidppError::TransportWrite(e.to_string()))
    }

    fn send_feature_report(&mut self, data: &[u8]) -> Result<usize, HidppError> {
        self.device
            .send_feature_report(data)
            .map(|()| data.len())
            .map_err(|e| HidppError::TransportWrite(e.to_string()))
    }

    fn read_timeout(&mut self, buf: &mut [u8], timeout_ms: i32) -> Result<usize, HidppError> {
        self.device
            .read_timeout(buf, timeout_ms)
            .map_err(|e| HidppError::Disconnected(e.to_string()))
    }
}

/// Matched response payload from a HID++ request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HidppResponse {
    pub params: [u8; 16],
    pub param_len: usize,
}

impl HidppResponse {
    pub fn as_slice(&self) -> &[u8] {
        &self.params[..self.param_len]
    }
}

/// Unsolicited HID++ notification (`sw_id == 0`) routed to the engine instead of dropped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnsolicitedEvent {
    pub transport_id: TransportId,
    pub device_index: u8,
    pub feature_index: u8,
    pub event_id: u8,
    pub params: [u8; 16],
    pub param_len: usize,
}

impl UnsolicitedEvent {
    pub fn as_slice(&self) -> &[u8] {
        &self.params[..self.param_len]
    }
}

/// Serialized request/response dispatcher and unsolicited event queue for one physical transport.
pub struct TransportDispatcher<T: HidTransport, C: Clock = SystemClock> {
    transport: T,
    clock: C,
    next_sw_id: u8,
    event_queue: VecDeque<UnsolicitedEvent>,
}

impl<T: HidTransport> TransportDispatcher<T, SystemClock> {
    pub fn new(transport: T) -> Self {
        Self::with_clock(transport, SystemClock)
    }
}

impl<T: HidTransport, C: Clock> TransportDispatcher<T, C> {
    pub fn with_clock(transport: T, clock: C) -> Self {
        Self {
            transport,
            clock,
            next_sw_id: 1,
            event_queue: VecDeque::with_capacity(16),
        }
    }

    pub fn transport_id(&self) -> &TransportId {
        self.transport.id()
    }

    pub fn transport(&self) -> &T {
        &self.transport
    }

    pub fn transport_mut(&mut self) -> &mut T {
        &mut self.transport
    }

    pub fn clock(&self) -> &C {
        &self.clock
    }

    pub fn pending_event_count(&self) -> usize {
        self.event_queue.len()
    }

    /// Drain queued unsolicited notifications in arrival order.
    pub fn drain_events(&mut self) -> Vec<UnsolicitedEvent> {
        self.event_queue.drain(..).collect()
    }

    fn alloc_sw_id(&mut self) -> u8 {
        let current = self.next_sw_id;
        self.next_sw_id = if current >= 15 { 1 } else { current + 1 };
        current
    }

    fn push_event(&mut self, event: UnsolicitedEvent) {
        if self.event_queue.len() >= MAX_EVENT_QUEUE_LEN {
            self.event_queue.pop_front();
            warn!(
                transport = %self.transport.id().short_label(),
                "unsolicited event queue full; dropped oldest event"
            );
        }
        self.event_queue.push_back(event);
    }

    fn send_with_fallback(&mut self, report: &HidppReport) -> Result<(), HidppError> {
        let bytes = report.as_bytes();
        match self.transport.write(bytes) {
            Ok(written) if written > 0 => Ok(()),
            Ok(_) => {
                debug!(
                    transport = %self.transport.id().short_label(),
                    "output report wrote 0 bytes; falling back to feature report"
                );
                match self.transport.send_feature_report(bytes) {
                    Ok(written) if written > 0 => Ok(()),
                    Ok(_) => Err(HidppError::TransportWrite(
                        "send_feature_report wrote 0 bytes".into(),
                    )),
                    Err(e) => Err(e),
                }
            }
            Err(write_err) => {
                debug!(
                    transport = %self.transport.id().short_label(),
                    error = %write_err,
                    "output report write failed; falling back to feature report"
                );
                match self.transport.send_feature_report(bytes) {
                    Ok(written) if written > 0 => Ok(()),
                    Ok(_) => Err(write_err),
                    Err(_) => Err(write_err),
                }
            }
        }
    }

    /// Send a single serialized HID++ 2.0 Long request and correlate its response or error.
    /// Any unsolicited notifications (`sw_id == 0`) received while waiting are queued for the caller.
    pub fn send_request(
        &mut self,
        device_index: u8,
        feature_index: u8,
        function_id: u8,
        params: &[u8],
        timeout: Duration,
    ) -> Result<HidppResponse, HidppError> {
        let sw_id = self.alloc_sw_id();
        let report =
            HidppReport::encode_long(device_index, feature_index, function_id, sw_id, params)?;
        self.send_with_fallback(&report)?;

        let deadline = self.clock.now() + timeout;
        let mut buf = [0u8; MAX_HID_READ_LEN];

        loop {
            let now = self.clock.now();
            if now >= deadline {
                return Err(HidppError::Timeout {
                    device_index,
                    feature_index,
                    function_id,
                });
            }

            let remaining_ms = deadline.saturating_duration_since(now).as_millis();
            let step_ms = remaining_ms.clamp(1, 50) as i32;

            let n = self.transport.read_timeout(&mut buf, step_ms)?;
            if n == 0 {
                continue;
            }

            let parsed = match HidppReport::parse(&buf[..n]) {
                Ok(rep) => rep,
                Err(e) => {
                    trace!(
                        transport = %self.transport.id().short_label(),
                        error = %e,
                        "ignoring non-HID++ or malformed packet during request"
                    );
                    continue;
                }
            };

            match parsed.decode() {
                IncomingPacket::Notification {
                    device_index: evt_dev,
                    feature_index: evt_feat,
                    event_id,
                    params,
                    param_len,
                } => {
                    self.push_event(UnsolicitedEvent {
                        transport_id: self.transport.id().clone(),
                        device_index: evt_dev,
                        feature_index: evt_feat,
                        event_id,
                        params,
                        param_len,
                    });
                }
                IncomingPacket::Response {
                    device_index: r_dev,
                    feature_index: r_feat,
                    function_id: r_fn,
                    sw_id: r_sw,
                    params,
                    param_len,
                } => {
                    if r_dev == device_index
                        && r_feat == feature_index
                        && r_fn == function_id
                        && r_sw == sw_id
                    {
                        return Ok(HidppResponse { params, param_len });
                    }
                    trace!(
                        expected_dev = device_index,
                        expected_feat = feature_index,
                        expected_fn = function_id,
                        expected_sw = sw_id,
                        got_dev = r_dev,
                        got_feat = r_feat,
                        got_fn = r_fn,
                        got_sw = r_sw,
                        "ignoring mismatched or stale HID++ response"
                    );
                }
                IncomingPacket::ErrorV2 {
                    device_index: e_dev,
                    feature_index: e_feat,
                    function_id: e_fn,
                    sw_id: e_sw,
                    error_code,
                } => {
                    if e_dev == device_index
                        && e_feat == feature_index
                        && e_fn == function_id
                        && e_sw == sw_id
                    {
                        return Err(HidppError::ProtocolV2 {
                            feature_index,
                            function_id,
                            code: error_code,
                        });
                    }
                }
                IncomingPacket::ErrorV1 {
                    device_index: e_dev,
                    sub_id,
                    address,
                    error_code,
                } => {
                    let expected_addr = ((function_id & 0x0F) << 4) | (sw_id & 0x0F);
                    if e_dev == device_index
                        && sub_id == feature_index
                        && (address == 0 || address == expected_addr)
                    {
                        return Err(HidppError::ProtocolV1 {
                            sub_id,
                            code: error_code,
                        });
                    }
                }
            }
        }
    }

    /// Poll the transport for unsolicited notifications without issuing a request.
    /// Reads up to 16 immediately available packets after the first read.
    pub fn poll_transport(&mut self, timeout_ms: i32) -> Result<usize, HidppError> {
        let mut buf = [0u8; MAX_HID_READ_LEN];
        let mut count = 0;

        for idx in 0..16 {
            let wait = if idx == 0 { timeout_ms } else { 0 };
            let n = self.transport.read_timeout(&mut buf, wait)?;
            if n == 0 {
                break;
            }
            if let Ok(parsed) = HidppReport::parse(&buf[..n])
                && let IncomingPacket::Notification {
                    device_index,
                    feature_index,
                    event_id,
                    params,
                    param_len,
                } = parsed.decode()
            {
                self.push_event(UnsolicitedEvent {
                    transport_id: self.transport.id().clone(),
                    device_index,
                    feature_index,
                    event_id,
                    params,
                    param_len,
                });
                count += 1;
            }
        }

        Ok(count)
    }
}

pub mod mock {
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use crate::hidpp::HidppError;
    use crate::hidpp::transport::{Clock, HidTransport, TransportId};

    /// Deterministic fake clock for fast, sleep-free tests.
    #[derive(Debug, Clone)]
    pub struct FakeClock {
        now: Arc<Mutex<Instant>>,
    }

    impl Default for FakeClock {
        fn default() -> Self {
            Self::new()
        }
    }

    impl FakeClock {
        pub fn new() -> Self {
            Self {
                now: Arc::new(Mutex::new(Instant::now())),
            }
        }

        pub fn advance(&self, duration: Duration) {
            let mut guard = self.now.lock().expect("fake clock poisoned");
            *guard += duration;
        }
    }

    impl Clock for FakeClock {
        fn now(&self) -> Instant {
            *self.now.lock().expect("fake clock poisoned")
        }

        fn sleep(&self, duration: Duration) {
            self.advance(duration);
        }
    }

    type WriteResponder = Box<dyn FnMut(&[u8], &mut VecDeque<Result<Vec<u8>, HidppError>>) + Send>;

    /// Configurable mock HID transport for unit and integration tests.
    pub struct MockTransport {
        id: TransportId,
        pub written_output: Vec<Vec<u8>>,
        pub written_feature: Vec<Vec<u8>>,
        pub fail_output_write: bool,
        pub fail_feature_write: bool,
        pub reads: VecDeque<Result<Vec<u8>, HidppError>>,
        pub clock: Option<FakeClock>,
        responder: Option<WriteResponder>,
    }

    impl MockTransport {
        pub fn new(path: impl Into<String>, product_id: u16) -> Self {
            Self {
                id: TransportId {
                    path: path.into(),
                    vendor_id: 0x046D,
                    product_id,
                    serial_number: None,
                    interface_number: 2,
                    usage_page: 0xFF00,
                    usage: 1,
                    product_string: Some("Mock Logitech Device".into()),
                },
                written_output: Vec::new(),
                written_feature: Vec::new(),
                fail_output_write: false,
                fail_feature_write: false,
                reads: VecDeque::new(),
                clock: None,
                responder: None,
            }
        }

        pub fn with_id(mut self, id: TransportId) -> Self {
            self.id = id;
            self
        }

        pub fn with_serial(mut self, serial: impl Into<String>) -> Self {
            self.id.serial_number = Some(serial.into());
            self
        }

        pub fn with_clock(mut self, clock: FakeClock) -> Self {
            self.clock = Some(clock);
            self
        }

        pub fn set_responder<F>(&mut self, responder: F)
        where
            F: FnMut(&[u8], &mut VecDeque<Result<Vec<u8>, HidppError>>) + Send + 'static,
        {
            self.responder = Some(Box::new(responder));
        }

        pub fn push_read(&mut self, data: Vec<u8>) {
            self.reads.push_back(Ok(data));
        }

        pub fn push_read_error(&mut self, err: HidppError) {
            self.reads.push_back(Err(err));
        }
    }

    impl HidTransport for MockTransport {
        fn id(&self) -> &TransportId {
            &self.id
        }

        fn write(&mut self, data: &[u8]) -> Result<usize, HidppError> {
            if self.fail_output_write {
                return Err(HidppError::TransportWrite(
                    "mock output write failed".into(),
                ));
            }
            self.written_output.push(data.to_vec());
            if let Some(ref mut cb) = self.responder {
                cb(data, &mut self.reads);
            }
            Ok(data.len())
        }

        fn send_feature_report(&mut self, data: &[u8]) -> Result<usize, HidppError> {
            if self.fail_feature_write {
                return Err(HidppError::TransportWrite(
                    "mock feature report failed".into(),
                ));
            }
            self.written_feature.push(data.to_vec());
            if let Some(ref mut cb) = self.responder {
                cb(data, &mut self.reads);
            }
            Ok(data.len())
        }

        fn read_timeout(&mut self, buf: &mut [u8], timeout_ms: i32) -> Result<usize, HidppError> {
            match self.reads.pop_front() {
                Some(Ok(pkt)) => {
                    let n = pkt.len().min(buf.len());
                    buf[..n].copy_from_slice(&pkt[..n]);
                    Ok(n)
                }
                Some(Err(e)) => Err(e),
                None => {
                    if let Some(ref clk) = self.clock
                        && timeout_ms > 0
                    {
                        clk.advance(Duration::from_millis(timeout_ms as u64));
                    }
                    Ok(0)
                }
            }
        }
    }
}
