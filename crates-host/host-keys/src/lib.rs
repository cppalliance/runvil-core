//! Provider credentials, custom endpoints and role settings for Runvil Hosts.
//!
//! Use [`KeyStore::open_default`] for the platform store. For an isolated
//! store, use [`KeyStore::in_memory`] or [`KeyStore::with_backend`].
//!
//! Use [`KeyStore::provider`] to obtain a [`Provider`] handle that keeps the
//! selected built-in or custom account across status checks, edits, key
//! removal, and discovery. Use [`KeyStore::set_role`] or
//! [`KeyStore::update_roles`] with [`runvil_types::ModelRole`] to save role
//! assignments, then [`KeyStore::resolve`] or [`KeyStore::resolver`] to read
//! direct model routes, Brave Search, and Hub settings together.
//! Use [`KeyStore::model_sources`] for per-provider discovery states without
//! reading search or asset credentials, and [`KeyStore::endpoints`] to fail on
//! any invalid model route.
//!
//! ## Invariants
//!
//! - Keys live in separate accounts from compressed endpoint and role settings.
//!   Prefer resetting damaged settings while preserving secrets.
//! - Validate before writing, replace the vault file atomically and keep
//!   secrets out of diagnostics.
//! - Withhold saved Hub and MCP secrets when their destination changes.
//!   For model and search keys, the Host must obtain explicit approval
//!   before sending a retained key elsewhere, including after a reset.
//! - Clones of one [`KeyStore`] serialize writes across lookup, validation,
//!   saving, and cleanup.
//! - [`CredentialStatus`] is for display. [`ResolvedSecrets`] is for the Host.
//! - The Host decides which credential sources to consult and where to send requests.

mod assets;
mod catalog;
mod codec;
mod endpoints;
mod keyring;
mod mcp;
mod store;
mod vault;

pub use crate::assets::AssetEndpoint;
pub use crate::catalog::{
    OAuthPkceSpec, ProbeKind, ProviderEntry, ProviderKind, catalog, find_provider,
};
pub use crate::endpoints::{VALID_ROLES, parse_role, validate_http_base};
pub use crate::mcp::{
    ConfigUsage, McpEnv, McpKeyValue, McpServerInput, McpServerLimits, McpServerSpec,
    McpServerStatus, McpTarget, McpTargetCheck, McpTargetInput, ResolvedMcpHttp, ResolvedMcpServer,
    ResolvedMcpTarget, SavedMcpServer, check_mcp_target,
};
pub use crate::store::{
    CREDENTIALS_DIR_ENV, CredentialSource, CredentialStatus, KeyBackend, KeyStore, McpServer,
    ModelSource, ModelSourceState, Provider, ResolvedSecrets, Resolver, SavedEndpoint,
    ServiceEndpoint, StorageKind, secret_hint, validate_secret,
};
