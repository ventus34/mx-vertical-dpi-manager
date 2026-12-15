//! Unified single-worker HID++ engine managing discovery, DPI reconciliation,
//! button diversion events, battery polling, and reconnect backoff.

use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::time::{Duration, Instant};

use tracing::{debug, info, warn};

use crate::config::{AppConfig, ConfigStore, validate_and_normalize_presets, validate_dpi};
use crate::controller::commands::{Command, CommandOutcome, CommandRequest};
use crate::controller::events::EngineEvent;
use crate::controller::presets;
use crate::controller::state::{ConnectionState, DeviceSnapshot, DpiSyncState, EngineSnapshot};
use crate::hidpp::HidppError;
use crate::hidpp::device::{DeviceEvent, LogicalDevice};
use crate::hidpp::discovery::{TransportEnumerator, TransportPool, discover_devices};
use crate::hidpp::features::dpi::{DpiReading, SetDpiOutcome};
use crate::hidpp::transport::{Clock, HidTransport, TransportId};

const DEFAULT_POLL_TIMEOUT: Duration = Duration::from_millis(30);
const DEFAULT_BATTERY_INTERVAL: Duration = Duration::from_secs(20);
const DEFAULT_BACKOFF_SCHEDULE: [Duration; 5] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
    Duration::from_secs(8),
    Duration::from_secs(15),
];

/// Runtime tuning and CLI overrides for `HidWorker`.
#[derive(Debug, Clone)]
pub struct WorkerOptions {
    pub poll_timeout: Duration,
    pub battery_interval: Duration,
    pub backoff_schedule: Vec<Duration>,
    pub override_dpi: Option<u16>,
    pub override_presets: Option<Vec<u16>>,
    pub override_button_cycle: Option<bool>,
    pub override_interval_secs: Option<u64>,
}

impl Default for WorkerOptions {
    fn default() -> Self {
        Self {
            poll_timeout: DEFAULT_POLL_TIMEOUT,
            battery_interval: DEFAULT_BATTERY_INTERVAL,
            backoff_schedule: DEFAULT_BACKOFF_SCHEDULE.to_vec(),
            override_dpi: None,
            override_presets: None,
            override_button_cycle: None,
            override_interval_secs: None,
        }
    }
}

struct ButtonClaim {
    transport: TransportId,
    device_index: u8,
    device_name: String,
    cids: Vec<u16>,
}

impl ButtonClaim {
    fn matches(&self, device: &LogicalDevice) -> bool {
        let transport = &device.transport_id;
        if self.device_index != device.device_index
            || self.device_name != device.name
            || self.transport.vendor_id != transport.vendor_id
            || self.transport.product_id != transport.product_id
        {
            return false;
        }

        match (
            self.transport
                .serial_number
                .as_deref()
                .filter(|s| !s.is_empty()),
            transport.serial_number.as_deref().filter(|s| !s.is_empty()),
        ) {
            (Some(previous), Some(current)) => previous == current,
            _ => self.transport.path == transport.path,
        }
    }
}

/// Shared HID++ engine worker owning all physical transports and the active device.
pub struct HidWorker<E, T, C>
where
    E: TransportEnumerator<T>,
    T: HidTransport,
    C: Clock + Clone,
{
    enumerator: E,
    pool: TransportPool<T, C>,
    clock: C,
    config_store: ConfigStore,
    active_device: Option<LogicalDevice>,
    snapshot: EngineSnapshot,
    cmd_rx: Receiver<CommandRequest>,
    event_tx: Option<Sender<EngineEvent>>,
    options: WorkerOptions,
    deferred_dpi: bool,
    pending_button_claims: Vec<ButtonClaim>,
    dpi_persist_error: Option<String>,
    button_divert_error: Option<String>,
    unanswered_command_error: Option<String>,
    last_reconcile: Instant,
    last_battery_poll: Instant,
    next_reconnect_at: Option<Instant>,
    reconnect_attempt: u32,
}

impl<E, T, C> HidWorker<E, T, C>
where
    E: TransportEnumerator<T>,
    T: HidTransport,
    C: Clock + Clone,
{
    pub fn new(
        enumerator: E,
        clock: C,
        mut config_store: ConfigStore,
        cmd_rx: Receiver<CommandRequest>,
        event_tx: Option<Sender<EngineEvent>>,
        options: WorkerOptions,
    ) -> Self {
        // Only the explicit --dpi override is intended to outlive the session.
        let override_dpi = options
            .override_dpi
            .filter(|&dpi| validate_dpi(dpi).is_ok());
        let dpi_persist_error = override_dpi.and_then(|dpi| {
            config_store.set_current_dpi(dpi, true).err().map(|error| {
                warn!(%error, dpi, "failed to save startup DPI");
                format!("Saving startup DPI {dpi} failed. {error}")
            })
        });
        let cfg = Self::layer_overrides(config_store.get().clone(), &options);

        let desired_dpi = override_dpi.unwrap_or(cfg.current_dpi);
        let now = clock.now();
        let snapshot = EngineSnapshot {
            connection_state: ConnectionState::Disconnected,
            desired_dpi,
            dpi_sync_state: DpiSyncState::Unknown,
            device: None,
            config: cfg,
            last_error: dpi_persist_error
                .clone()
                .or_else(|| config_store.load_warning().map(str::to_string)),
            reconnect_attempt: 0,
        };

        Self {
            enumerator,
            pool: TransportPool::with_clock(clock.clone()),
            clock,
            config_store,
            active_device: None,
            snapshot,
            cmd_rx,
            event_tx,
            options,
            deferred_dpi: false,
            pending_button_claims: Vec::new(),
            dpi_persist_error,
            button_divert_error: None,
            unanswered_command_error: None,
            last_reconcile: now,
            last_battery_poll: now,
            next_reconnect_at: None,
            reconnect_attempt: 0,
        }
    }

    pub fn snapshot(&self) -> &EngineSnapshot {
        &self.snapshot
    }

    pub fn active_config(&self) -> &AppConfig {
        &self.snapshot.config
    }

    fn layer_overrides(mut cfg: AppConfig, options: &WorkerOptions) -> AppConfig {
        if let Some(ref p) = options.override_presets
            && let Ok(valid) = validate_and_normalize_presets(p)
        {
            cfg.presets = valid;
        }
        if let Some(bc) = options.override_button_cycle {
            cfg.top_button_cycle = bc;
        }
        if let Some(secs) = options.override_interval_secs {
            cfg.check_interval = secs.clamp(1, 300);
        }
        cfg
    }

    fn effective_config(&self) -> AppConfig {
        Self::layer_overrides(self.config_store.get().clone(), &self.options)
    }

    fn persistent_warning(&self) -> Option<String> {
        self.unanswered_command_error
            .clone()
            .or_else(|| self.dpi_persist_error.clone())
            .or_else(|| self.button_divert_error.clone())
            .or_else(|| self.config_store.load_warning().map(str::to_string))
    }

    fn emit(&self, event: EngineEvent) {
        if let Some(ref tx) = self.event_tx {
            let _ = tx.send(event);
        }
    }

    fn emit_snapshot(&self) {
        self.emit(EngineEvent::SnapshotChanged(Box::new(
            self.snapshot.clone(),
        )));
    }

    /// Execute one non-blocking iteration of the worker state machine.
    /// Returns `false` once `Command::Shutdown` has been processed.
    pub fn step_nonblocking(&mut self) -> bool {
        if !self.process_pending_commands(None) {
            return false;
        }

        if self.active_device.is_none() {
            let now = self.clock.now();
            if self.next_reconnect_at.is_none_or(|due| now >= due) {
                self.connect_device();
            }
            return true;
        }

        self.poll_and_reconcile();
        true
    }

    /// Blocking worker loop suitable for a dedicated background thread.
    pub fn run(&mut self) {
        while self.step_nonblocking() {
            if self.active_device.is_none() {
                let wait = self
                    .next_reconnect_at
                    .map(|due| due.saturating_duration_since(self.clock.now()))
                    .unwrap_or(Duration::from_millis(100))
                    .min(Duration::from_millis(100));
                if !wait.is_zero() {
                    match self.cmd_rx.recv_timeout(wait) {
                        Ok(req) => {
                            if !self.process_pending_commands(Some(req)) {
                                break;
                            }
                        }
                        Err(RecvTimeoutError::Timeout) => {}
                        Err(RecvTimeoutError::Disconnected) => {
                            self.shutdown_cleanup();
                            break;
                        }
                    }
                }
            }
        }
    }

    fn process_pending_commands(&mut self, mut first: Option<CommandRequest>) -> bool {
        let mut pending_set_dpi: Option<(u16, bool)> = None;

        loop {
            let req = match first.take().map_or_else(|| self.cmd_rx.try_recv(), Ok) {
                Ok(req) => req,
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    self.shutdown_cleanup();
                    return false;
                }
            };
            match req {
                CommandRequest {
                    command: Command::SetDpi { dpi, persist },
                    reply: None,
                    deadline: None,
                } => {
                    // Coalesce consecutive tray selections that have the same persistence policy.
                    if let Some((previous, policy)) = pending_set_dpi
                        && policy != persist
                    {
                        self.execute_command(CommandRequest::new(
                            Command::SetDpi {
                                dpi: previous,
                                persist: policy,
                            },
                            None,
                        ));
                    }
                    pending_set_dpi = Some((dpi, persist));
                }
                request => {
                    if let Some((dpi, persist)) = pending_set_dpi.take() {
                        self.execute_command(CommandRequest::new(
                            Command::SetDpi { dpi, persist },
                            None,
                        ));
                    }
                    if !self.execute_command(request) {
                        return false;
                    }
                }
            }
        }

        if let Some((dpi, persist)) = pending_set_dpi {
            self.execute_command(CommandRequest::new(Command::SetDpi { dpi, persist }, None));
        }
        true
    }

    fn execute_command(&mut self, request: CommandRequest) -> bool {
        let CommandRequest {
            command,
            reply,
            deadline,
        } = request;
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            if let Some(tx) = reply {
                let _ = tx.send(CommandOutcome::Error(
                    "engine command expired before execution".into(),
                ));
            }
            return true;
        }

        let outcome = match command {
            Command::SetDpi { dpi, persist } => self.apply_manual_dpi(dpi, persist),
            Command::SaveStartupDpi(dpi) => match self.config_store.set_current_dpi(dpi, true) {
                Ok(()) => {
                    if self.snapshot.desired_dpi == dpi && self.dpi_persist_error.is_some() {
                        let previous_error = self.dpi_persist_error.take();
                        if self.snapshot.last_error == previous_error {
                            self.snapshot.last_error = self.persistent_warning();
                        }
                    }
                    self.snapshot.config = self.effective_config();
                    self.emit_snapshot();
                    CommandOutcome::Ack(self.snapshot.clone())
                }
                Err(e) => CommandOutcome::Error(e.to_string()),
            },
            Command::CyclePreset => self.cycle_preset(),
            Command::UpdatePresets(new_presets) => {
                match validate_and_normalize_presets(&new_presets) {
                    Ok(valid) => {
                        let mut cfg = self.config_store.get().clone();
                        cfg.presets = valid;
                        match self.config_store.update_and_save(cfg) {
                            Ok(_) => {
                                self.options.override_presets = None;
                                self.snapshot.config = self.effective_config();
                                self.emit_snapshot();
                                CommandOutcome::Ack(self.snapshot.clone())
                            }
                            Err(e) => CommandOutcome::Error(e.to_string()),
                        }
                    }
                    Err(e) => CommandOutcome::Error(e.to_string()),
                }
            }
            Command::SetButtonCycle(enabled) => {
                let mut cfg = self.config_store.get().clone();
                cfg.top_button_cycle = enabled;
                if let Err(e) = self.config_store.update_and_save(cfg) {
                    CommandOutcome::Error(e.to_string())
                } else {
                    self.options.override_button_cycle = None;
                    self.snapshot.config = self.effective_config();
                    self.sync_top_buttons(false);
                    self.emit_snapshot();
                    CommandOutcome::Ack(self.snapshot.clone())
                }
            }
            Command::SetAutoRestore(enabled) => {
                let mut cfg = self.config_store.get().clone();
                cfg.auto_restore = enabled;
                match self.config_store.update_and_save(cfg) {
                    Ok(_) => {
                        self.snapshot.config = self.effective_config();
                        self.emit_snapshot();
                        CommandOutcome::Ack(self.snapshot.clone())
                    }
                    Err(e) => CommandOutcome::Error(e.to_string()),
                }
            }
            Command::SetShowNotifications(enabled) => {
                let mut cfg = self.config_store.get().clone();
                cfg.show_notifications = enabled;
                match self.config_store.update_and_save(cfg) {
                    Ok(_) => {
                        self.snapshot.config = self.effective_config();
                        self.emit_snapshot();
                        CommandOutcome::Ack(self.snapshot.clone())
                    }
                    Err(e) => CommandOutcome::Error(e.to_string()),
                }
            }
            Command::Refresh => {
                if self.active_device.is_none() {
                    self.connect_device();
                } else {
                    self.refresh_connected_device();
                }
                CommandOutcome::Ack(self.snapshot.clone())
            }
            Command::Reconnect => {
                self.disconnect_current(true);
                self.reconnect_attempt = 0;
                self.next_reconnect_at = None;
                self.connect_device();
                CommandOutcome::Ack(self.snapshot.clone())
            }
            Command::GetSnapshot => CommandOutcome::Ack(self.snapshot.clone()),
            Command::Shutdown => {
                self.shutdown_cleanup();
                if let Some(tx) = reply {
                    let _ = tx.send(CommandOutcome::Ack(self.snapshot.clone()));
                }
                return false;
            }
        };

        if let Some(tx) = reply {
            let _ = tx.send(outcome);
        } else {
            let previous_error = self.unanswered_command_error.take();
            if let CommandOutcome::Error(message) = outcome {
                warn!("{message}");
                self.snapshot.last_error = Some(message.clone());
                self.unanswered_command_error = Some(message);
                self.emit_snapshot();
            } else if previous_error.is_some() && self.snapshot.last_error == previous_error {
                self.snapshot.last_error = self.persistent_warning();
                self.emit_snapshot();
            }
        }
        true
    }

    fn connect_device(&mut self) {
        let prev_state = self.snapshot.connection_state;
        self.snapshot.connection_state = ConnectionState::Discovering;
        if prev_state != ConnectionState::Discovering {
            self.emit_snapshot();
        }

        let mut devices = match discover_devices(&mut self.pool, &self.enumerator) {
            Ok(devices) => devices,
            Err(error) => {
                self.handle_discovery_failure(error.to_string());
                return;
            }
        };
        self.snapshot.connection_state = ConnectionState::Connecting;

        let mut probe_error = None;
        let selection = devices.iter_mut().enumerate().find_map(|(index, dev)| {
            if !dev.supports_adjustable_dpi {
                return None;
            }
            let reading = match self.pool.get_mut(&dev.transport_id) {
                Some(disp) => dev.get_dpi(disp),
                None => Err(HidppError::Disconnected(
                    "missing transport dispatcher".into(),
                )),
            };
            let error = match reading {
                Ok(Some(reading)) => return Some((index, reading)),
                Ok(None) => format!("{} reported no DPI feature", dev.name),
                Err(error) => format!("Could not read DPI from {}. {error}", dev.name),
            };
            debug!("{error}");
            probe_error.get_or_insert(error);
            None
        });

        let mut selected = selection.map(|(index, reading)| (devices.swap_remove(index), reading));
        let inherited_buttons =
            self.recover_button_claims(selected.as_mut().map(|(device, _)| device), &mut devices);

        let Some((mut dev, reading)) = selected else {
            if let Some(error) = probe_error {
                self.handle_discovery_failure(error);
            } else {
                self.pool.clear();
                self.handle_no_device();
            }
            return;
        };
        let Some(disp) = self.pool.get_mut(&dev.transport_id) else {
            self.handle_discovery_failure("missing transport dispatcher".into());
            return;
        };
        let battery = dev.get_battery(disp).ok().flatten();
        self.snapshot.device = Some(DeviceSnapshot {
            name: dev.name.clone(),
            connection: dev.connection_kind.clone(),
            device_index: dev.device_index,
            product_id: dev.transport_id.product_id,
            transport_path: dev.transport_id.path.clone(),
            supports_adjustable_dpi: dev.supports_adjustable_dpi,
            observed_dpi: Some(reading.current),
            default_dpi: Some(reading.default),
            supported_dpi: dev.dpi_capabilities.clone(),
            battery,
            diverted_cids: Vec::new(),
        });

        self.active_device = Some(dev);
        self.reconnect_attempt = 0;
        self.next_reconnect_at = None;
        self.snapshot.connection_state = ConnectionState::Connected;
        self.snapshot.dpi_sync_state = DpiSyncState::Unknown;
        self.snapshot.last_error = self.persistent_warning();
        self.snapshot.reconnect_attempt = 0;
        self.reconcile_dpi_reading(reading);
        self.sync_top_buttons(inherited_buttons);
        let Some(device) = &self.snapshot.device else {
            return;
        };
        info!(
            device = %device.name,
            dpi = ?device.observed_dpi,
            desired = self.snapshot.desired_dpi,
            "connected HID++ device"
        );
        let now = self.clock.now();
        self.last_reconcile = now;
        self.last_battery_poll = now;
        self.emit_snapshot();
    }

    fn recover_button_claims(
        &mut self,
        mut selected: Option<&mut LogicalDevice>,
        other_devices: &mut [LogicalDevice],
    ) -> bool {
        let mut inherited = false;
        self.pending_button_claims.retain_mut(|claim| {
            if let Some(device) = selected.as_deref_mut()
                && claim.matches(device)
            {
                device.restore_button_claims(&claim.cids);
                inherited = true;
                return false;
            }

            // Release our claims on a rediscovered mouse that will no longer be managed.
            let Some(device) = other_devices.iter_mut().find(|device| claim.matches(device)) else {
                return true;
            };
            let Some(disp) = self.pool.get_mut(&device.transport_id) else {
                return true;
            };
            device.restore_button_claims(&claim.cids);
            if let Err(error) = device.reconcile_top_buttons(disp, false) {
                warn!(device = %device.name, %error, "could not release previously diverted buttons");
            }
            claim.cids = device.claimed_buttons();
            !claim.cids.is_empty()
        });
        inherited
    }

    fn schedule_backoff(&mut self) {
        let idx = usize::try_from(self.reconnect_attempt)
            .unwrap_or(usize::MAX)
            .min(self.options.backoff_schedule.len().saturating_sub(1));
        let delay = self
            .options
            .backoff_schedule
            .get(idx)
            .copied()
            .unwrap_or(Duration::from_secs(5));
        self.reconnect_attempt = self.reconnect_attempt.saturating_add(1);
        self.next_reconnect_at = Some(self.clock.now() + delay);
        self.snapshot.reconnect_attempt = self.reconnect_attempt;
    }

    fn handle_no_device(&mut self) {
        let next_state = if self.reconnect_attempt == 0 {
            ConnectionState::Disconnected
        } else {
            ConnectionState::Reconnecting
        };
        let changed =
            self.snapshot.connection_state != next_state || self.snapshot.device.is_some();
        self.snapshot.connection_state = next_state;
        self.snapshot.device = None;
        self.snapshot.dpi_sync_state = DpiSyncState::Unknown;
        self.schedule_backoff();
        if changed {
            self.emit_snapshot();
        }
    }

    fn handle_discovery_failure(&mut self, msg: String) {
        self.pool.clear();
        self.snapshot.connection_state = ConnectionState::Reconnecting;
        self.snapshot.device = None;
        self.snapshot.dpi_sync_state = DpiSyncState::Error(msg.clone());
        self.snapshot.last_error = Some(msg.clone());
        self.schedule_backoff();
        self.emit(EngineEvent::ErrorOccurred(msg));
        self.emit_snapshot();
    }

    fn disconnect_current(&mut self, release_diversion: bool) {
        if let Some(mut dev) = self.active_device.take() {
            if release_diversion && let Some(disp) = self.pool.get_mut(&dev.transport_id) {
                dev.release_diverted_controls(disp);
            }
            let cids = dev.claimed_buttons();
            if !cids.is_empty() {
                self.pending_button_claims.push(ButtonClaim {
                    transport: dev.transport_id,
                    device_index: dev.device_index,
                    device_name: dev.name,
                    cids,
                });
            }
        }
        self.pool.clear();
        self.button_divert_error = None;
        self.snapshot.device = None;
        self.snapshot.connection_state = ConnectionState::Disconnected;
        self.snapshot.dpi_sync_state = DpiSyncState::Unknown;
    }

    fn handle_transport_lost(&mut self, reason: String) {
        warn!(reason = %reason, "HID transport lost; entering reconnect state");
        self.disconnect_current(false);
        self.snapshot.connection_state = ConnectionState::Reconnecting;
        self.snapshot.last_error = Some(reason);
        self.reconnect_attempt = 0;
        self.schedule_backoff();
        self.emit_snapshot();
    }

    fn poll_and_reconcile(&mut self) {
        let poll_ms = self.options.poll_timeout.as_millis().clamp(1, 200) as i32;
        let poll_res = {
            let Some(dev) = self.active_device.as_ref() else {
                return;
            };
            let Some(disp) = self.pool.get_mut(&dev.transport_id) else {
                self.handle_transport_lost("missing transport dispatcher".into());
                return;
            };
            disp.poll_transport(poll_ms)
        };

        if let Err(e) = poll_res {
            self.handle_transport_lost(e.to_string());
            return;
        }

        let events = {
            let Some(dev) = self.active_device.as_ref() else {
                return;
            };
            let Some(disp) = self.pool.get_mut(&dev.transport_id) else {
                return;
            };
            disp.drain_events()
        };

        let mut button_presses = 0;
        let mut battery_updated = None;

        if let Some(ref mut dev) = self.active_device {
            for evt in &events {
                match dev.handle_event(evt) {
                    Some(DeviceEvent::DivertedButtonsPressed(_)) => {
                        button_presses += 1;
                    }
                    Some(DeviceEvent::BatteryUpdated(bat)) => {
                        battery_updated = Some(bat);
                    }
                    None => {}
                }
            }
        }

        if let Some(bat) = battery_updated {
            if let Some(ref mut d) = self.snapshot.device {
                d.battery = Some(bat.clone());
            }
            self.emit(EngineEvent::BatteryUpdated(bat));
            self.emit_snapshot();
        }

        if self.snapshot.config.top_button_cycle {
            for _ in 0..button_presses {
                if self.active_device.is_none() {
                    break;
                }
                let _ = self.cycle_preset();
            }
        }

        let now = self.clock.now();
        let check_interval = Duration::from_secs(self.snapshot.config.check_interval.max(1));
        if now.duration_since(self.last_reconcile) >= check_interval {
            self.last_reconcile = now;
            self.reconcile_dpi();
            if self.sync_top_buttons(true) {
                self.emit_snapshot();
            }
        }

        if self.active_device.is_some()
            && now.duration_since(self.last_battery_poll) >= self.options.battery_interval
        {
            self.last_battery_poll = now;
            self.poll_battery();
        }
    }

    fn refresh_connected_device(&mut self) {
        self.reconcile_dpi();
        self.sync_top_buttons(true);
        if self.active_device.is_some() {
            self.poll_battery();
        }
        self.emit_snapshot();
    }

    fn sync_top_buttons(&mut self, check_hardware: bool) -> bool {
        let (Some(dev), Some(snapshot)) = (&mut self.active_device, &mut self.snapshot.device)
        else {
            return false;
        };
        let Some(disp) = self.pool.get_mut(&dev.transport_id) else {
            return false;
        };

        let enabled = self.snapshot.config.top_button_cycle;
        let result = if check_hardware {
            dev.reconcile_top_buttons(disp, enabled)
        } else {
            dev.set_top_buttons_diverted(disp, enabled).map(|_| ())
        };
        if let Err(error) = &result
            && error.requires_rediscovery()
        {
            self.handle_transport_lost(error.to_string());
            return false;
        }
        let mut changed = snapshot.diverted_cids != dev.diverted_cids;
        if changed {
            snapshot.diverted_cids.clone_from(&dev.diverted_cids);
        }

        let button_error = result
            .err()
            .map(|error| format!("Button diversion failed. {error}"));
        if self.button_divert_error != button_error {
            if let Some(error) = &button_error {
                warn!("{error}");
            }
            let showing_warning = self.snapshot.last_error == self.persistent_warning();
            self.button_divert_error = button_error;
            if showing_warning || self.snapshot.last_error.is_none() {
                let warning = self.persistent_warning();
                changed |= self.snapshot.last_error != warning;
                self.snapshot.last_error = warning;
            }
        }
        changed
    }

    fn poll_battery(&mut self) {
        let bat_res = {
            let Some(ref mut dev) = self.active_device else {
                return;
            };
            let Some(disp) = self.pool.get_mut(&dev.transport_id) else {
                return;
            };
            dev.get_battery(disp)
        };

        match bat_res {
            Ok(Some(bat)) => {
                let changed = self
                    .snapshot
                    .device
                    .as_ref()
                    .is_none_or(|d| d.battery.as_ref() != Some(&bat));
                if let Some(ref mut d) = self.snapshot.device {
                    d.battery = Some(bat.clone());
                }
                if changed {
                    self.emit(EngineEvent::BatteryUpdated(bat));
                    self.emit_snapshot();
                }
            }
            Ok(None) => {}
            Err(e) if e.requires_rediscovery() => {
                self.handle_transport_lost(e.to_string());
            }
            Err(e) => {
                debug!(error = %e, "battery poll failed");
            }
        }
    }

    fn reconcile_dpi(&mut self) {
        let read_res = {
            let Some(ref mut dev) = self.active_device else {
                return;
            };
            let Some(disp) = self.pool.get_mut(&dev.transport_id) else {
                self.handle_transport_lost("missing transport".into());
                return;
            };
            dev.get_dpi(disp)
        };

        let reading = match read_res {
            Ok(Some(r)) => r,
            Ok(None) => {
                self.handle_transport_lost("device no longer reports a DPI feature".into());
                return;
            }
            Err(e) if e.requires_rediscovery() || matches!(e, HidppError::Timeout { .. }) => {
                self.handle_transport_lost(e.to_string());
                return;
            }
            Err(e) => {
                let message = e.to_string();
                let state = DpiSyncState::Error(message.clone());
                let had_observed_dpi = self
                    .snapshot
                    .device
                    .as_mut()
                    .and_then(|device| device.observed_dpi.take())
                    .is_some();
                if had_observed_dpi || self.snapshot.dpi_sync_state != state {
                    self.snapshot.dpi_sync_state = state;
                    self.snapshot.last_error = Some(message);
                    self.emit_snapshot();
                }
                return;
            }
        };

        self.reconcile_dpi_reading(reading);
    }

    fn refresh_dpi_capabilities(&mut self) -> Result<bool, HidppError> {
        let (Some(dev), Some(snapshot)) = (&mut self.active_device, &mut self.snapshot.device)
        else {
            return Ok(false);
        };
        if dev.dpi_capabilities.is_some() {
            return Ok(false);
        }
        let disp = self
            .pool
            .get_mut(&dev.transport_id)
            .ok_or_else(|| HidppError::Disconnected("missing transport dispatcher".into()))?;
        match dev.get_supported_dpi(disp) {
            Ok(Some(caps)) => {
                snapshot.supported_dpi = Some(caps);
                Ok(true)
            }
            Ok(None) => Ok(false),
            Err(error) if error.requires_rediscovery() => Err(error),
            Err(error) => {
                debug!(device = %dev.name, %error, "could not read supported DPI");
                Ok(false)
            }
        }
    }

    fn reconcile_dpi_reading(&mut self, reading: DpiReading) {
        let capabilities_changed = match self.refresh_dpi_capabilities() {
            Ok(changed) => changed,
            Err(error) => {
                self.handle_transport_lost(error.to_string());
                return;
            }
        };
        let desired = self.snapshot.desired_dpi;
        let mut observed_changed = false;
        if let Some(ref mut d) = self.snapshot.device {
            observed_changed =
                d.observed_dpi != Some(reading.current) || d.default_dpi != Some(reading.default);
            d.observed_dpi = Some(reading.current);
            d.default_dpi = Some(reading.default);
        }

        let (sync_state, warning) = if reading.current == desired {
            self.deferred_dpi = false;
            (DpiSyncState::Confirmed, self.persistent_warning())
        } else if !self.snapshot.config.auto_restore && !self.deferred_dpi {
            (
                DpiSyncState::Mismatch {
                    requested: desired,
                    observed: reading.current,
                },
                self.persistent_warning(),
            )
        } else {
            let Some(dev) = &self.active_device else {
                return;
            };
            let result = if dev.dpi_capabilities.is_none() {
                Err(format!(
                    "Waiting for {} to report supported DPI before applying {desired} DPI",
                    dev.name
                ))
            } else {
                dev.check_dpi_support(desired)
            };
            match result {
                Ok(()) => {
                    info!(observed = reading.current, desired, "applying desired DPI");
                    let _ = self.write_dpi_to_hardware(desired, false, false);
                    return;
                }
                Err(error) => (DpiSyncState::Error(error.clone()), Some(error)),
            }
        };

        if capabilities_changed
            || observed_changed
            || self.snapshot.dpi_sync_state != sync_state
            || self.snapshot.last_error != warning
        {
            self.snapshot.dpi_sync_state = sync_state;
            self.snapshot.last_error = warning;
            self.emit_snapshot();
        }
    }

    fn apply_manual_dpi(&mut self, dpi: u16, persist: bool) -> CommandOutcome {
        if let Err(e) = validate_dpi(dpi) {
            return CommandOutcome::Error(e.to_string());
        }

        match self.refresh_dpi_capabilities() {
            Ok(true) => self.emit_snapshot(),
            Ok(false) => {}
            Err(error) => {
                let message = error.to_string();
                self.handle_transport_lost(message.clone());
                return CommandOutcome::Error(message);
            }
        }
        if let Some(dev) = self.active_device.as_ref()
            && let Err(error) = dev.check_dpi_support(dpi)
        {
            return CommandOutcome::Error(error);
        }

        self.write_dpi_to_hardware(dpi, persist, true)
    }

    fn cycle_preset(&mut self) -> CommandOutcome {
        let reference = if self.snapshot.dpi_sync_state == DpiSyncState::UnverifiedAck {
            self.snapshot.desired_dpi
        } else {
            self.snapshot
                .device
                .as_ref()
                .and_then(|d| d.observed_dpi)
                .unwrap_or(self.snapshot.desired_dpi)
        };

        let capabilities = self
            .active_device
            .as_ref()
            .and_then(|dev| dev.dpi_capabilities.as_ref());
        let compatible_presets: Vec<_> = self
            .snapshot
            .config
            .presets
            .iter()
            .copied()
            .filter(|&dpi| capabilities.is_none_or(|caps| caps.contains(dpi)))
            .collect();
        let Some(target) = presets::next_preset(&compatible_presets, reference) else {
            return CommandOutcome::Error(
                "no configured presets are supported by this device".into(),
            );
        };

        self.write_dpi_to_hardware(target, true, true)
    }

    fn write_dpi_to_hardware(
        &mut self,
        target_dpi: u16,
        persist_on_success: bool,
        notify_user: bool,
    ) -> CommandOutcome {
        let Some(ref mut dev) = self.active_device else {
            // No mouse connected: persist desired DPI if requested by user so it applies on connect
            if persist_on_success {
                if let Err(e) = self.config_store.set_current_dpi(target_dpi, true) {
                    return CommandOutcome::Error(e.to_string());
                }
                let showing_warning = self.snapshot.last_error == self.persistent_warning();
                self.dpi_persist_error = None;
                if showing_warning {
                    self.snapshot.last_error = self.persistent_warning();
                }
            }
            self.snapshot.config = self.effective_config();
            self.snapshot.desired_dpi = target_dpi;
            self.snapshot.dpi_sync_state = DpiSyncState::Unknown;
            self.deferred_dpi = true;
            self.emit_snapshot();
            return CommandOutcome::DpiDeferred(self.snapshot.clone());
        };

        let Some(disp) = self.pool.get_mut(&dev.transport_id) else {
            self.handle_transport_lost("missing transport dispatcher".into());
            return CommandOutcome::Error("transport disconnected".into());
        };

        let dev_name = dev.name.clone();
        match dev.set_dpi(disp, target_dpi) {
            Ok(outcome @ (SetDpiOutcome::Confirmed { .. } | SetDpiOutcome::UnverifiedAck)) => {
                let dpi = if let SetDpiOutcome::Confirmed { dpi } = outcome {
                    self.snapshot.dpi_sync_state = DpiSyncState::Confirmed;
                    if let Some(ref mut d) = self.snapshot.device {
                        d.observed_dpi = Some(dpi);
                    }
                    dpi
                } else {
                    self.snapshot.dpi_sync_state = DpiSyncState::UnverifiedAck;
                    target_dpi
                };
                self.deferred_dpi = false;
                self.snapshot.desired_dpi = dpi;
                if persist_on_success {
                    self.dpi_persist_error = self
                        .config_store
                        .set_current_dpi(dpi, true)
                        .err()
                        .map(|error| format!("Device accepted {dpi} DPI. Saving the configuration failed. {error}"));
                    self.snapshot.config = self.effective_config();
                }
                self.snapshot.last_error = self.persistent_warning();
                self.emit(EngineEvent::DpiChanged {
                    dpi,
                    device_name: dev_name,
                    outcome,
                    notify_user,
                });
                self.emit_snapshot();
                if persist_on_success && let Some(error) = &self.dpi_persist_error {
                    return CommandOutcome::Error(error.clone());
                }
                CommandOutcome::DpiApplied {
                    outcome,
                    snapshot: self.snapshot.clone(),
                }
            }
            Ok(
                outcome @ SetDpiOutcome::Mismatch {
                    requested,
                    observed,
                },
            ) => {
                self.snapshot.dpi_sync_state = DpiSyncState::Mismatch {
                    requested,
                    observed,
                };
                self.snapshot.last_error = Some(format!(
                    "Requested {requested} DPI, but sensor reported {observed} DPI"
                ));
                if let Some(ref mut d) = self.snapshot.device {
                    d.observed_dpi = Some(observed);
                }
                self.emit_snapshot();
                CommandOutcome::DpiApplied {
                    outcome,
                    snapshot: self.snapshot.clone(),
                }
            }
            Err(e) if e.requires_rediscovery() => {
                let msg = e.to_string();
                self.handle_transport_lost(msg.clone());
                CommandOutcome::Error(msg)
            }
            Err(e) => {
                let msg = e.to_string();
                self.snapshot.dpi_sync_state = DpiSyncState::Error(msg.clone());
                self.snapshot.last_error = Some(msg.clone());
                self.emit(EngineEvent::ErrorOccurred(msg.clone()));
                self.emit_snapshot();
                CommandOutcome::Error(msg)
            }
        }
    }

    fn shutdown_cleanup(&mut self) {
        self.disconnect_current(true);
        self.emit(EngineEvent::ShuttingDown);
    }
}
