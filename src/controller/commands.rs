//! Typed commands sent from tray, CLI/IPC, or settings UI to the HID worker.

use std::sync::mpsc::Sender;
use std::time::Instant;

use crate::controller::state::EngineSnapshot;
use crate::hidpp::features::dpi::SetDpiOutcome;

#[derive(Debug, Clone)]
pub enum Command {
    SetDpi { dpi: u16, persist: bool },
    SaveStartupDpi(u16),
    CyclePreset,
    UpdatePresets(Vec<u16>),
    SetButtonCycle(bool),
    SetAutoRestore(bool),
    SetShowNotifications(bool),
    Refresh,
    Reconnect,
    GetSnapshot,
    Shutdown,
}

/// Synchronous outcome returned to CLI/IPC callers when requested.
#[derive(Debug, Clone)]
pub enum CommandOutcome {
    Ack(EngineSnapshot),
    DpiApplied {
        outcome: SetDpiOutcome,
        snapshot: EngineSnapshot,
    },
    DpiDeferred(EngineSnapshot),
    Error(String),
}

pub struct CommandRequest {
    pub command: Command,
    pub reply: Option<Sender<CommandOutcome>>,
    /// Latest point at which the worker may start this command.
    pub deadline: Option<Instant>,
}

impl CommandRequest {
    pub fn new(command: Command, reply: Option<Sender<CommandOutcome>>) -> Self {
        Self {
            command,
            reply,
            deadline: None,
        }
    }
}
