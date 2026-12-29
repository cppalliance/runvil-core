//! Native sandboxed terminals for Runvil. A Pack owns one run's sessions.
//!
//! Link with `default-features = false` and register
//! `runvil_plugin_sdk::entry::<plugin_terminal::Terminal>`, or load the library.
//!
//! Hosts may share one loaded Plugin across threads:
//!
//! ```
//! fn check_shared<T: Send + Sync + 'static>() {}
//! check_shared::<plugin_terminal::Terminal>();
//! ```

mod api;
mod plugin;
mod session;
mod sessions;
mod shell;
mod workspace;

pub use plugin::Terminal;

#[cfg(feature = "dll")]
runvil_plugin_sdk::export_plugin!(Terminal);
