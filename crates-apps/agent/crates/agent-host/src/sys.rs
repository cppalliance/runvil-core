//! Platform-specific system plugin paths and OS shutdown signal listeners.

#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

#[cfg(unix)]
pub(crate) use unix::{default_system_plugin_dir, shutdown_signal};
#[cfg(windows)]
pub(crate) use windows::{default_system_plugin_dir, shutdown_signal};
