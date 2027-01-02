//! Streamable HTTP MCP daemon, multi-hour background job registry and
//! `stdio` MCP bridge for Runvil.
//!
//! ## Invariants
//!
//! - Binds strictly to loopback (`127.0.0.1`), validates loopback `Host` and
//!   `Origin` headers against DNS rebinding, and never imports `clap` or
//!   plugin binaries directly.
//! - Prompt execution runs inside detached daemon jobs (`JobRegistry`) sharing
//!   one [`agent_host::SharedRuntime`]. Its loaded Web Plugin shares Brave
//!   pacing by key. HTTP disconnects never cancel running jobs.
//! - All outputs, live progress logs, and diagnostics pass through
//!   [`agent_host::Redactor`] before leaving the server; credentials are
//!   strictly read-only over MCP.

mod bridge;
mod catalog;
mod client;
mod error;
mod jobs;
mod model_sheet;
mod probe;
mod protocol;
mod resources;
mod schema;
mod server;
mod tools;

pub use crate::bridge::BridgeOptions;
pub use crate::bridge::run_stdio_bridge;
pub use crate::catalog::CatalogMount;
pub use crate::catalog::StdioCatalogOptions;
pub use crate::catalog::load_catalog_schemas;
pub use crate::catalog::run_stdio_catalog;
pub use crate::catalog::validate_catalog_slug;
pub use crate::client::CallToolResult;
pub use crate::client::call_daemon;
pub use crate::error::McpError;
pub use crate::probe::probe_tools;
pub use crate::schema::CatalogSchema;
pub use crate::schema::openapi_document;
pub use crate::schema::openapi_document_with_catalogs;
pub use crate::server::ServeOptions;
pub use crate::server::ServerHandle;
pub use crate::server::serve;
pub use crate::server::start_server;
