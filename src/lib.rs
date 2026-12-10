//! Core library for MX DPI Manager.

pub mod cli;
pub mod config;
pub mod controller;
pub mod hidpp;
pub mod instance;
pub mod ipc;
pub mod platform;
pub mod ui;

pub fn crate_name() -> &'static str {
    env!("CARGO_PKG_NAME")
}
