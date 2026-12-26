//! Provider credentials, custom endpoints and role settings for Runvil Hosts.
//!
//! Use [`KeyStore::open_default`] for the platform store. For an isolated
//! store, use [`KeyStore::in_memory`] or [`KeyStore::with_backend`].
//!
//! [`KeyStore::set`] accepts provider IDs and aliases. Use [`KeyStore::set_role`]
//! to assign a model slug, then [`KeyStore::resolve_for_run_with_env`] to
//! read all direct model routes and settings with a caller-supplied environment.
//! [`ResolvedSecrets::huggingface`] resolves the Hub separately for asset downloads.
//! Use [`KeyStore::endpoints`] to list just the configured model routes.
//!
//! ## Invariants
//!
//! - Keys live in separate accounts from compressed endpoint and role settings.
//! - [`CredentialStatus`] is for display. [`ResolvedSecrets`] is for the Host.
//! - The Host decides which credential sources to consult and where to send requests.

mod assets;
mod catalog;
mod codec;
mod endpoints;
mod keyring;
mod store;
mod vault;

pub use crate::assets::AssetEndpoint;
pub use crate::catalog::{
    OAuthPkceSpec, ProbeKind, ProviderEntry, ProviderKind, catalog, find_provider,
};
pub use crate::endpoints::{CustomDialect, VALID_ROLES, validate_http_base};
pub use crate::store::{
    CREDENTIALS_DIR_ENV, CredentialSource, CredentialStatus, KeyBackend, KeyStore, ModelSource,
    ModelSourceState, Provider, ResolvedSecrets, Resolver, SavedEndpoint, ServiceEndpoint,
    StorageKind, secret_hint, validate_secret,
};
