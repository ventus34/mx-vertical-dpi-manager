//! HID++ 2.0 protocol core: packet codec, transport abstraction, and request/event dispatcher.

pub mod device;
pub mod discovery;
pub mod features;
pub mod packet;
pub mod transport;

use thiserror::Error;

/// Standard HID++ 2.0 protocol error codes returned in feature `0xFF` error reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hidpp20ErrorCode {
    NoError,
    Unknown,
    InvalidArgument,
    OutOfRange,
    HwError,
    LogitechInternal,
    InvalidFeatureIndex,
    InvalidFunctionId,
    Busy,
    Unsupported,
    Other(u8),
}

impl From<u8> for Hidpp20ErrorCode {
    fn from(value: u8) -> Self {
        match value {
            0x00 => Self::NoError,
            0x01 => Self::Unknown,
            0x02 => Self::InvalidArgument,
            0x03 => Self::OutOfRange,
            0x04 => Self::HwError,
            0x05 => Self::LogitechInternal,
            0x06 => Self::InvalidFeatureIndex,
            0x07 => Self::InvalidFunctionId,
            0x08 => Self::Busy,
            0x09 => Self::Unsupported,
            other => Self::Other(other),
        }
    }
}

impl std::fmt::Display for Hidpp20ErrorCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoError => write!(f, "NoError (0x00)"),
            Self::Unknown => write!(f, "Unknown (0x01)"),
            Self::InvalidArgument => write!(f, "InvalidArgument (0x02)"),
            Self::OutOfRange => write!(f, "OutOfRange (0x03)"),
            Self::HwError => write!(f, "HwError (0x04)"),
            Self::LogitechInternal => write!(f, "NotAllowed/Internal (0x05)"),
            Self::InvalidFeatureIndex => write!(f, "InvalidFeatureIndex (0x06)"),
            Self::InvalidFunctionId => write!(f, "InvalidFunctionId (0x07)"),
            Self::Busy => write!(f, "Busy (0x08)"),
            Self::Unsupported => write!(f, "Unsupported (0x09)"),
            Self::Other(code) => write!(f, "Error(0x{code:02X})"),
        }
    }
}

/// Errors returned by the HID++ codec, transport, and feature decoders.
#[derive(Debug, Error)]
pub enum HidppError {
    #[error("empty HID++ report")]
    EmptyReport,

    #[error("unsupported HID++ report ID: 0x{0:02X}")]
    UnsupportedReportId(u8),

    #[error(
        "truncated HID++ report (report 0x{report_id:02X}, got {actual} bytes, expected >= {expected})"
    )]
    TruncatedReport {
        report_id: u8,
        actual: usize,
        expected: usize,
    },

    #[error("oversize HID++ report ({actual} bytes, max {max})")]
    OversizeReport { actual: usize, max: usize },

    #[error("HID++ request parameters too long ({len} bytes, max 16)")]
    ParamsTooLong { len: usize },

    #[error("invalid HID++ function ID 0x{0:02X} (must fit in 4 bits)")]
    InvalidFunctionId(u8),

    #[error("invalid HID++ software ID 0x{0:02X} (must be in 1..=15)")]
    InvalidSoftwareId(u8),

    #[error("HID transport write failed: {0}")]
    TransportWrite(String),

    #[error("HID transport read failed: {0}")]
    TransportRead(String),

    #[error("HID transport disconnected: {0}")]
    Disconnected(String),

    #[error(
        "HID++ request timed out (dev=0x{device_index:02X}, feat=0x{feature_index:02X}, fn=0x{function_id:X})"
    )]
    Timeout {
        device_index: u8,
        feature_index: u8,
        function_id: u8,
    },

    #[error("HID++ 2.0 protocol error on feat=0x{feature_index:02X} fn=0x{function_id:X}: {code}")]
    ProtocolV2 {
        feature_index: u8,
        function_id: u8,
        code: Hidpp20ErrorCode,
    },

    #[error("HID++ 1.0 protocol error on sub_id=0x{sub_id:02X}: 0x{code:02X}")]
    ProtocolV1 { sub_id: u8, code: u8 },

    #[error("malformed feature payload: {0}")]
    MalformedPayload(String),

    #[error("feature 0x{0:04X} not supported by device")]
    UnsupportedFeature(u16),
}

impl HidppError {
    pub(crate) fn requires_rediscovery(&self) -> bool {
        matches!(
            self,
            Self::Disconnected(_)
                | Self::TransportRead(_)
                | Self::TransportWrite(_)
                | Self::ProtocolV1 { .. }
                | Self::ProtocolV2 {
                    code: Hidpp20ErrorCode::InvalidFeatureIndex,
                    ..
                }
        )
    }
}
