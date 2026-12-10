//! Core library for MX DPI Manager.

pub mod hidpp;

pub fn crate_name() -> &'static str {
    env!("CARGO_PKG_NAME")
}
