//! Unix and macOS system plugin path and signal listeners (`SIGINT` / `SIGTERM`).

use std::path::PathBuf;

use tokio::signal::unix::{self, SignalKind};

pub(crate) fn default_system_plugin_dir() -> PathBuf {
    if cfg!(target_os = "macos") {
        PathBuf::from("/Library/Application Support/Runvil/plugins")
    } else {
        PathBuf::from("/usr/lib/runvil/plugins")
    }
}

pub(crate) async fn shutdown_signal() -> &'static str {
    let mut sigterm = unix::signal(SignalKind::terminate()).ok();
    let sigterm_future = async {
        match sigterm.as_mut() {
            Some(sig) => {
                sig.recv().await;
            }
            None => std::future::pending::<()>().await,
        }
    };

    tokio::select! {
        _ = tokio::signal::ctrl_c() => "SIGINT",
        () = sigterm_future => "SIGTERM",
    }
}
