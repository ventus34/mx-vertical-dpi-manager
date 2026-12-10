//! Fixed-size HID++ 1.0 / 2.0 packet encoding and decoding.

use crate::hidpp::{Hidpp20ErrorCode, HidppError};

/// Logitech USB/Bluetooth Vendor ID.
pub const LOGITECH_VID: u16 = 0x046D;

/// HID++ Short Report ID (7 bytes).
pub const REPORT_SHORT: u8 = 0x10;
/// HID++ Long Report ID (20 bytes).
pub const REPORT_LONG: u8 = 0x11;

pub const SHORT_REPORT_LEN: usize = 7;
pub const LONG_REPORT_LEN: usize = 20;
pub const MAX_HID_READ_LEN: usize = 64;

/// HID++ 1.0 Error Sub-ID.
pub const HIDPP10_ERROR_SUB_ID: u8 = 0x8F;
/// HID++ 2.0 Error Feature Index.
pub const HIDPP20_ERROR_FEATURE_IDX: u8 = 0xFF;

// HID++ 2.0 Feature IDs
pub const FEATURE_ROOT: u16 = 0x0000;
pub const FEATURE_FEATURE_SET: u16 = 0x0001;
pub const FEATURE_DEVICE_NAME: u16 = 0x0005;
pub const FEATURE_BATTERY_STATUS: u16 = 0x1000;
pub const FEATURE_UNIFIED_BATTERY: u16 = 0x1004;
pub const FEATURE_REPROG_CONTROLS_V4: u16 = 0x1B04;
pub const FEATURE_ADJUSTABLE_DPI: u16 = 0x2201;
pub const FEATURE_EXTENDED_ADJUSTABLE_DPI: u16 = 0x2202;

// Known top-button Control IDs (CIDs)
pub const CID_TOP_BUTTON_DPI: u16 = 0x00FD;
pub const CID_TOP_BUTTON_ALT: u16 = 0x00D7;
pub const TOP_BUTTON_CIDS: [u16; 2] = [CID_TOP_BUTTON_DPI, CID_TOP_BUTTON_ALT];

/// Validated fixed-buffer HID++ report (short 7-byte or long 20-byte).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HidppReport {
    buf: [u8; LONG_REPORT_LEN],
    len: usize,
}

impl HidppReport {
    /// Parse and validate an incoming raw HID report buffer.
    pub fn parse(raw: &[u8]) -> Result<Self, HidppError> {
        if raw.is_empty() {
            return Err(HidppError::EmptyReport);
        }
        if raw.len() > MAX_HID_READ_LEN {
            return Err(HidppError::OversizeReport {
                actual: raw.len(),
                max: MAX_HID_READ_LEN,
            });
        }

        let report_id = raw[0];
        let expected = match report_id {
            REPORT_SHORT => SHORT_REPORT_LEN,
            REPORT_LONG => LONG_REPORT_LEN,
            other => return Err(HidppError::UnsupportedReportId(other)),
        };

        if raw.len() < expected {
            return Err(HidppError::TruncatedReport {
                report_id,
                actual: raw.len(),
                expected,
            });
        }

        let mut buf = [0u8; LONG_REPORT_LEN];
        buf[..expected].copy_from_slice(&raw[..expected]);
        Ok(Self { buf, len: expected })
    }

    /// Encode a 20-byte HID++ 2.0 Long request report (`0x11`).
    pub fn encode_long(
        device_index: u8,
        feature_index: u8,
        function_id: u8,
        sw_id: u8,
        params: &[u8],
    ) -> Result<Self, HidppError> {
        if params.len() > 16 {
            return Err(HidppError::ParamsTooLong { len: params.len() });
        }
        if function_id > 0x0F {
            return Err(HidppError::InvalidFunctionId(function_id));
        }
        if sw_id == 0 || sw_id > 0x0F {
            return Err(HidppError::InvalidSoftwareId(sw_id));
        }

        let mut buf = [0u8; LONG_REPORT_LEN];
        buf[0] = REPORT_LONG;
        buf[1] = device_index;
        buf[2] = feature_index;
        buf[3] = ((function_id & 0x0F) << 4) | (sw_id & 0x0F);
        buf[4..4 + params.len()].copy_from_slice(params);

        Ok(Self {
            buf,
            len: LONG_REPORT_LEN,
        })
    }

    #[inline]
    pub fn as_bytes(&self) -> &[u8] {
        &self.buf[..self.len]
    }

    #[inline]
    pub fn report_id(&self) -> u8 {
        self.buf[0]
    }

    #[inline]
    pub fn device_index(&self) -> u8 {
        self.buf[1]
    }

    #[inline]
    pub fn params(&self) -> &[u8] {
        &self.buf[4..self.len]
    }

    /// Decode this report into a typed response, unsolicited notification, or protocol error.
    pub fn decode(&self) -> IncomingPacket {
        let device_index = self.buf[1];
        let byte2 = self.buf[2];
        let byte3 = self.buf[3];

        // HID++ 1.0 Error Report (short report with Sub-ID 0x8F)
        if self.buf[0] == REPORT_SHORT && byte2 == HIDPP10_ERROR_SUB_ID {
            return IncomingPacket::ErrorV1 {
                device_index,
                sub_id: byte3,
                address: self.buf[4],
                error_code: self.buf[5],
            };
        }

        // HID++ 2.0 Error Report (feature index 0xFF)
        if byte2 == HIDPP20_ERROR_FEATURE_IDX {
            return IncomingPacket::ErrorV2 {
                device_index,
                feature_index: byte3,
                function_id: (self.buf[4] >> 4) & 0x0F,
                sw_id: self.buf[4] & 0x0F,
                error_code: Hidpp20ErrorCode::from(self.buf[5]),
            };
        }

        let function_or_event = (byte3 >> 4) & 0x0F;
        let sw_id = byte3 & 0x0F;
        let param_len = self.len - 4;
        let mut params = [0u8; 16];
        params[..param_len].copy_from_slice(&self.buf[4..self.len]);

        if sw_id == 0 {
            IncomingPacket::Notification {
                device_index,
                feature_index: byte2,
                event_id: function_or_event,
                params,
                param_len,
            }
        } else {
            IncomingPacket::Response {
                device_index,
                feature_index: byte2,
                function_id: function_or_event,
                sw_id,
                params,
                param_len,
            }
        }
    }
}

/// Decoded HID++ incoming packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IncomingPacket {
    Response {
        device_index: u8,
        feature_index: u8,
        function_id: u8,
        sw_id: u8,
        params: [u8; 16],
        param_len: usize,
    },
    Notification {
        device_index: u8,
        feature_index: u8,
        event_id: u8,
        params: [u8; 16],
        param_len: usize,
    },
    ErrorV2 {
        device_index: u8,
        feature_index: u8,
        function_id: u8,
        sw_id: u8,
        error_code: Hidpp20ErrorCode,
    },
    ErrorV1 {
        device_index: u8,
        sub_id: u8,
        address: u8,
        error_code: u8,
    },
}
