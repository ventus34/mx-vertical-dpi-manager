//! User interface modules (tray/menu-bar and on-demand settings window).

#[cfg(feature = "tray")]
pub mod icon;
#[cfg(feature = "settings-ui")]
pub mod settings;
#[cfg(feature = "tray")]
pub mod tray;
