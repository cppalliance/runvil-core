//! Windows system plugin path and `Ctrl+C` shutdown signal listener.

use std::env;
use std::path::PathBuf;

pub(crate) fn default_system_plugin_dir() -> PathBuf {
    let root = env::var_os("ProgramData")
        .filter(|value| !value.is_empty())
        .map_or_else(|| PathBuf::from(r"C:\ProgramData"), PathBuf::from);
    root.join("Runvil").join("plugins")
}

pub(crate) async fn shutdown_signal() -> &'static str {
    let _ = tokio::signal::ctrl_c().await;
    "SIGINT"
}
