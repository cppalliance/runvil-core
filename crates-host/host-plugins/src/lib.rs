//! `host-plugins` - application-owned Plugin installation, catalog queries,
//! Host attachments, and lazy per-Plugin execution scopes.
//!
//! [`PluginSetBuilder::build`] runs queued Rust installers and loads linked or
//! dynamic-library C Plugins in order, returning an immutable [`PluginSet`]
//! alongside one [`PluginReport`] per step. Before any attachment or execution,
//! [`PluginSet`] serves model-independent [`PackCatalog`] and per-tool notes.
//!
//! Each Host attaches to a [`PluginSet`] through [`PluginSet::attach`],
//! [`PluginSet::attach_with`], or [`PluginSet::attach_selected`], producing
//! [`AttachedPlugins`]. Ordinary attachment isolates individual Plugin refusals;
//! selected attachment validates Plugin names and fails as a unit. Each
//! execution calls [`AttachedPlugins::begin_run`] with its [`HostResources`]
//! to obtain a [`PluginRun`], which starts at most one C Plugin run lazily
//! per Plugin when the first Pack of that Plugin is opened.
//!
//! ## Invariants
//!
//! - Depends only on `host-plugin-loader`, `host-resources`, `runvil-plugin`,
//!   `runvil-plugin-sys`, `runvil-types`, `serde_json`, and `tracing`. Never
//!   depends on `tokio`, HTTP clients, keyrings, Engine crates, or Harness crates.
//! - Plugin slots and Rust-versus-C Pack bindings remain private to this crate.
//! - Installation resources (`PluginSetBuilder::with_resources`), Host
//!   defaults (`attach_with` / `attach_selected`), and execution resources
//!   (`begin_run`) all travel through `RvCall::resources`. Preloaded Plugins
//!   keep their original load environment.
//! - Every Pack factory, catalog, help, and readiness call catches panics at
//!   the boundary and converts them into a `ToolOther` error.

mod scope;
mod set;

pub use host_plugin_loader::{
    Attachment, Plugin, PluginInfo, PluginReport, PluginSource, RunHandle, insert_plugin,
    insert_plugin_dir, insert_plugin_file, load_plugin, load_plugin_dir, load_plugin_dir_with,
    load_plugin_file, load_plugin_file_with, load_plugin_with, make_report, pack_failure,
};
pub use host_resources::HostResources;
pub use scope::{AttachedPlugins, PluginRun, await_ready};
pub use set::{PackCatalog, PluginSet, PluginSetBuilder};
