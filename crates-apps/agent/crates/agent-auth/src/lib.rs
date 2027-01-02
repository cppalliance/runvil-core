//! Live model discovery, OpenRouter OAuth PKCE and the local Runvil
//! Credentials Console, using [`runvil_host::keys`] for persistence.
//!
//! ## Invariants
//!
//! - Secrets and endpoint/default-model settings are never written as plaintext files in
//!   `$HOME`; persistent storage uses the OS native keyring (`CredWriteW`,
//!   macOS Keychain, or Linux Secret Service) or an owner-only `AES-256-GCM`
//!   fallback vault (`credentials.vault.toml` + `credentials.key`).
//! - Status and loopback HTTP responses expose masked hints and source
//!   metadata. The credential store supplies secrets to the Host.

mod browser;
mod error;
mod pkce;
mod random;
mod server;
mod verify;

pub use runvil_host::client::Dialect;
pub use runvil_host::keys::{
    ConfigUsage, CredentialSource, CredentialStatus, KeyStore as CredentialStore, McpEnv,
    McpKeyValue, McpServer, McpServerInput, McpServerSpec, McpServerStatus, McpTarget,
    McpTargetCheck, McpTargetInput, Provider, ProviderEntry, ProviderKind, ResolvedMcpHttp,
    ResolvedMcpServer, ResolvedMcpTarget, SavedEndpoint, SavedMcpServer, StorageKind, catalog,
    check_mcp_target, find_provider,
};

pub use crate::browser::read_secret_line;
pub use crate::server::ChangeNotifier;
pub use crate::server::ConsoleOptions;
pub use crate::server::LocalServiceSummary;
pub use crate::server::login_openrouter_pkce;
pub use crate::server::run_console;
pub use crate::verify::DiscoveredModel;
pub use crate::verify::ProviderModels;
pub use crate::verify::VerifyOutcome;
pub use crate::verify::discover_models;
pub use crate::verify::verify_credential;
