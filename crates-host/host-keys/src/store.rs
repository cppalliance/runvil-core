//! Credential lookup, persistent settings and the Host's per-run inputs.

use std::collections::{BTreeMap, HashMap};
use std::env;
use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, OnceLock, PoisonError, RwLock};

use host_providers::{BaseUrl, Dialect, Endpoint};
use runvil_types::{Error, ErrorCode, ErrorFact, SecretString, with_fact};
use serde::Serialize;

use crate::assets::{AssetEndpoint, encode_token, parse_asset_root};
use crate::catalog::{ProviderCategory, ProviderEntry, ProviderKind, catalog, find_provider};
use crate::codec::{WINCRED_BLOB_CAP, decode_config, encode_config};
use crate::endpoints::{StoredConfig, build_custom_endpoint, parse_base_url};
use crate::mcp::{
    ConfigUsage, MCP_SECRET_PREFIX, McpEnv, McpKeyValue, McpServerInput, McpServerSpec,
    McpServerStatus, McpTarget, McpTargetInput, ResolvedDest, ResolvedMcpHttp, ResolvedMcpServer,
    ResolvedMcpTarget, SavedMcpSecrets, SavedMcpServer, checked_limits, decode_mcp_secrets,
    encode_mcp_secrets, ensure_server_capacity, expand_secret_map, mcp_secret_account,
    parse_mcp_url, resolve_target, validate_header_rows, validate_mcp_name, validate_target_input,
};
use crate::vault::Vault;
use crate::{keyring, validate_http_base};

/// Selects a vault-only directory instead of the user's native keyring.
pub const CREDENTIALS_DIR_ENV: &str = "RUNVIL_CREDENTIALS_DIR";
pub(crate) const CONFIG_ACCOUNT: &str = "config";

/// Storage selected when opening a store or writing a credential.
///
/// For `EncryptedVault`, the label omits the directory because callers may
/// select a custom vault path via [`KeyStore::open_vault_only`] or
/// [`CREDENTIALS_DIR_ENV`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StorageKind {
    /// Windows Credential Manager.
    WindowsCredentialManager,
    /// macOS login Keychain.
    MacosKeychain,
    /// Linux Secret Service over D-Bus.
    LinuxSecretService,
    /// Encrypted local vault.
    EncryptedVault,
    /// Ephemeral, shared in-memory storage.
    Memory,
    /// A backend supplied by the caller.
    Custom,
}

impl StorageKind {
    /// Returns the storage name for status displays.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::WindowsCredentialManager => "Windows Credential Manager",
            Self::MacosKeychain => "macOS Keychain",
            Self::LinuxSecretService => "Linux Secret Service",
            Self::EncryptedVault => "Encrypted Vault",
            Self::Memory => "In-Memory Store",
            Self::Custom => "Custom Store",
        }
    }

    fn source(self) -> CredentialSource {
        match self {
            Self::WindowsCredentialManager | Self::MacosKeychain | Self::LinuxSecretService => {
                CredentialSource::Keyring
            }
            Self::EncryptedVault => CredentialSource::Vault,
            Self::Memory => CredentialSource::Memory,
            Self::Custom => CredentialSource::Custom,
        }
    }
}

/// Origin of an effective provider credential.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CredentialSource {
    /// Process environment.
    Env,
    /// Native OS keyring.
    Keyring,
    /// Encrypted fallback vault.
    Vault,
    /// In-memory store.
    Memory,
    /// The provider has not been configured.
    Unset,
    /// Caller-supplied backend.
    Custom,
}

/// Provider settings and a masked credential preview for status displays.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "orthogonal display flags serialized directly for the credentials console"
)]
pub struct CredentialStatus {
    /// Canonical provider ID.
    pub id: String,
    /// Human-readable provider name.
    pub display_name: String,
    /// Environment variable holding the key.
    pub key_env: String,
    /// Environment variable overriding the API root.
    pub url_env: String,
    /// API root after environment and saved overrides.
    pub effective_base_url: String,
    /// Provider's key management page.
    pub console_url: String,
    /// Expected prefix for a new API key.
    pub key_prefix: String,
    /// Service that accepts this provider's credential.
    pub kind: ProviderKind,
    /// Group in the credentials console.
    pub category: String,
    /// Source selected for this provider.
    pub source: CredentialSource,
    /// Masked preview, if configured.
    pub hint: Option<String>,
    /// Whether the effective address was explicitly set via a custom endpoint,
    /// saved override, or environment variable (even if it matches the default).
    pub explicit_url: bool,
    /// A token is still stored but cannot be used at the selected Hub.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub saved_for_other_url: bool,
    /// Whether the catalog includes OAuth login endpoints.
    pub supports_oauth: bool,
    /// Whether the user added this endpoint.
    pub is_custom: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Resolution {
    ConfiguredModels,
    ModelSources,
    Run,
}

/// Discovery state for a single model provider.
#[derive(Clone, Debug)]
pub enum ModelSourceState {
    /// Configured with a key or an explicit loopback address; ready to list models.
    Ready(Endpoint),
    /// Known model provider with neither a key nor an explicit loopback address.
    Unconfigured,
    /// Invalid route configuration; reject selection without falling back.
    Invalid(Error),
}

/// One model provider entry paired with its discovery state.
#[derive(Clone, Debug)]
pub struct ModelSource {
    /// Catalog or custom endpoint entry for the listing owner.
    pub entry: ProviderEntry,
    /// Whether this entry is a user-added custom endpoint.
    pub is_custom: bool,
    /// Ready endpoint, unconfigured state, or validation error.
    pub state: ModelSourceState,
}

/// A validated service endpoint with its optional credential and source.
#[derive(Clone)]
pub struct ServiceEndpoint {
    /// Effective validated API root.
    pub base_url: BaseUrl,
    /// Credential for this destination, if configured.
    pub key: Option<SecretString>,
    /// Source of the effective credential, or [`CredentialSource::Unset`].
    pub source: CredentialSource,
    /// Whether a saved credential exists but is bound to another destination.
    pub saved_for_other_url: bool,
}

impl fmt::Debug for ServiceEndpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ServiceEndpoint")
            .field("source", &self.source)
            .finish_non_exhaustive()
    }
}

/// Inputs for the Host's model, search and asset download policies.
///
/// Contains secrets. Use [`CredentialStatus`] for display.
#[derive(Clone, Default)]
pub struct ResolvedSecrets {
    /// Valid direct model routes, including providers without keys so the Host
    /// can diagnose a missing credential when the user selects a model.
    pub endpoints: Vec<Endpoint>,
    /// IDs whose URL failed validation. Reject these routes when selected,
    /// rather than sending their keys to a fallback address.
    pub invalid_endpoint_urls: Vec<String>,
    /// Per-provider validation errors keyed by canonical ID.
    provider_errors: BTreeMap<String, Error>,
    /// Per-provider discovery states (one entry per listing owner, so OpenAI
    /// appears once even though both Chat and Responses share its root).
    model_sources: Vec<ModelSource>,
    /// Saved global default model slug, when configured.
    pub default_model: Option<String>,
    /// Resolved Brave Search endpoint, including its address when no key is set.
    /// Absent when the configured URL failed validation.
    brave: Option<ServiceEndpoint>,
    /// Whether a Brave Search API key was present, even if its URL failed validation.
    brave_key_configured: bool,
    /// Hub for model assets. An invalid URL leaves this absent and adds
    /// `huggingface` to [`Self::invalid_endpoint_urls`]. Public downloads need no token.
    pub huggingface: Option<AssetEndpoint>,
}

impl ResolvedSecrets {
    /// Returns the resolved Brave Search settings, or `None` if its URL was invalid.
    #[must_use]
    pub fn brave(&self) -> Option<&ServiceEndpoint> {
        self.brave.as_ref()
    }

    /// Reports whether a Brave Search API key was present in the environment or
    /// included storage, even when `BRAVE_SEARCH_BASE_URL` failed validation
    /// and [`Self::brave`] returned `None`.
    #[must_use]
    pub fn brave_key_configured(&self) -> bool {
        self.brave_key_configured
    }

    /// Returns the resolved Hugging Face Hub settings, or `None` if its URL was invalid.
    #[must_use]
    pub fn huggingface(&self) -> Option<&AssetEndpoint> {
        self.huggingface.as_ref()
    }

    /// Returns the validation error recorded for `id`, if that provider failed validation.
    #[must_use]
    pub fn endpoint_error(&self, id: &str) -> Option<&Error> {
        self.provider_errors.get(id)
    }

    /// Returns discovery states for all model providers without re-reading
    /// storage. OpenAI appears once so one `fetch_route_models` call serves
    /// both Chat Completions and Responses.
    #[must_use]
    pub fn model_sources(&self) -> &[ModelSource] {
        &self.model_sources
    }
}

impl fmt::Debug for ResolvedSecrets {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResolvedSecrets")
            .field("endpoint_count", &self.endpoints.len())
            .field("has_default_model", &self.default_model.is_some())
            .field(
                "has_brave_key",
                &self.brave.as_ref().is_some_and(|b| b.key.is_some()),
            )
            .finish_non_exhaustive()
    }
}

type EnvReader<'a> = Box<dyn Fn(&str) -> Option<String> + 'a>;

/// Configures which sources a lookup consults before resolving settings.
pub struct Resolver<'a> {
    store: &'a KeyStore,
    include_store: bool,
    read_env: EnvReader<'a>,
}

impl fmt::Debug for Resolver<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Resolver")
            .field("include_store", &self.include_store)
            .finish_non_exhaustive()
    }
}

impl<'a> Resolver<'a> {
    /// Skips persistent storage and resolves only from the environment and catalog.
    #[must_use]
    pub fn environment_only(mut self) -> Self {
        self.include_store = false;
        self
    }

    /// Supplies a custom environment reader. Return `None` for unset variables.
    #[must_use]
    pub fn with_environment(mut self, read_env: impl Fn(&str) -> Option<String> + 'a) -> Self {
        self.read_env = Box::new(read_env);
        self
    }

    /// Resolves all direct model routes, search, Hub assets, and saved default model.
    ///
    /// Shared settings read failures return `Err`. An invalid URL for one
    /// provider keeps the error with that provider and leaves the others usable.
    ///
    /// # Errors
    /// Returns an error if persistent settings or stored credentials cannot be read.
    pub fn resolve(self) -> Result<ResolvedSecrets, Error> {
        let _guard = self.store.lock_reads()?;
        self.store
            .resolve_inner(Resolution::Run, self.include_store, &*self.read_env)
    }

    /// Returns only configured direct model endpoints, failing on any invalid
    /// model route.
    ///
    /// # Errors
    /// Returns an error for unreadable settings or keys, or an invalid model route.
    pub fn endpoints(self) -> Result<Vec<Endpoint>, Error> {
        let _guard = self.store.lock_reads()?;
        Ok(self
            .store
            .resolve_inner(
                Resolution::ConfiguredModels,
                self.include_store,
                &*self.read_env,
            )?
            .endpoints)
    }

    /// Resolves a single provider's validated address, optional credential, and source.
    ///
    /// # Errors
    /// Returns an error for unreadable settings, an obsolete custom handle, an
    /// invalid address, or an invalid stored credential.
    pub fn resolve_provider(self, provider: &Provider) -> Result<ServiceEndpoint, Error> {
        let _guard = self.store.lock_reads()?;
        self.store.resolve_one(
            &provider.entry,
            provider.is_custom,
            self.include_store,
            &*self.read_env,
        )
    }

    /// Returns discovery states for all model providers without reading search
    /// or asset credentials. Invalid addresses stay attached to their provider.
    ///
    /// # Errors
    /// Returns an error if persistent settings or stored model keys cannot be read.
    pub fn model_sources(self) -> Result<Vec<ModelSource>, Error> {
        let _guard = self.store.lock_reads()?;
        Ok(self
            .store
            .resolve_inner(
                Resolution::ModelSources,
                self.include_store,
                &*self.read_env,
            )?
            .model_sources)
    }

    /// Resolves a single model provider for discovery. Returns `Ok(None)` when
    /// the provider has neither a key nor an explicit loopback address.
    ///
    /// # Errors
    /// Returns an error for non-model providers, obsolete custom handles,
    /// unreadable settings, invalid addresses, or invalid credentials.
    pub fn model_endpoint(self, provider: &Provider) -> Result<Option<Endpoint>, Error> {
        self.store.resolve_model_endpoint(
            &provider.entry,
            provider.is_custom,
            self.include_store,
            &*self.read_env,
        )
    }
}

/// Receipt returned after saving a custom endpoint definition and optional key.
///
/// Settings and credentials can land in different backends (for example when a
/// settings blob exceeds the native keyring limit and falls back to the vault).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedEndpoint {
    /// The saved custom endpoint entry.
    pub entry: ProviderEntry,
    /// Storage backend that accepted the settings record.
    pub settings_storage: StorageKind,
    /// Storage backend that accepted the optional API key, if one was supplied.
    pub key_storage: Option<StorageKind>,
}

const ENDPOINT_SAVED_KEY_FAILED: &str = "endpoint_saved_key_failed";
const MCP_SAVED_SECRETS_FAILED: &str = "mcp_saved_secrets_failed";
const WRITE_OUTCOME_UNCERTAIN: &str = "write_outcome_uncertain";

fn reason_is(error: &Error, expected: &str) -> bool {
    error
        .facts
        .get(&ErrorFact::Reason)
        .and_then(serde_json::Value::as_str)
        == Some(expected)
}

/// Storage for named UTF-8 credentials and the opaque binary `config` account.
/// Implementations must keep values out of diagnostics.
///
/// If [`Self::set_bytes`] or [`Self::remove`] returns `Err`, callers must not
/// assume a rollback unless the backend documents it. Return an error before
/// committing whenever possible. When `KeyStore` detects that one step of a
/// composite write or fallback cleanup already committed, it attaches
/// [`ErrorFact::Reason`] with `endpoint_saved_key_failed` (definition saved,
/// key write failed) or `write_outcome_uncertain` (reload before retrying).
pub trait KeyBackend: Send + Sync {
    /// Returns the value, or `None` for an absent account.
    ///
    /// # Errors
    /// Returns an error when storage cannot read the account.
    fn get_bytes(&self, account: &str) -> Result<Option<Vec<u8>>, Error>;

    /// Creates or replaces an account.
    ///
    /// # Errors
    /// Returns an error if the value cannot be saved. When failure happens
    /// after commit (or the backend cannot tell), tag the error with
    /// `ErrorFact::Reason = "write_outcome_uncertain"`.
    fn set_bytes(&self, account: &str, value: &[u8]) -> Result<(), Error>;

    /// Removes an account, returning whether it existed.
    ///
    /// # Errors
    /// Returns an error if removal fails. When failure happens after commit
    /// (or the backend cannot tell), tag the error with
    /// `ErrorFact::Reason = "write_outcome_uncertain"`.
    fn remove(&self, account: &str) -> Result<bool, Error>;
}

#[derive(Default)]
struct Memory(RwLock<BTreeMap<String, Vec<u8>>>);

impl KeyBackend for Memory {
    fn get_bytes(&self, account: &str) -> Result<Option<Vec<u8>>, Error> {
        let entries = self
            .0
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(entries.get(account).cloned())
    }

    fn set_bytes(&self, account: &str, value: &[u8]) -> Result<(), Error> {
        let mut entries = self
            .0
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        entries.insert(account.to_owned(), value.to_vec());
        Ok(())
    }

    fn remove(&self, account: &str) -> Result<bool, Error> {
        let mut entries = self
            .0
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(entries.remove(account).is_some())
    }
}

const LOCK_FILE_NAME: &str = "credentials.lock";

#[derive(Default)]
struct ProcessRwLock {
    state: Mutex<(usize, bool)>,
    wake: Condvar,
}

impl ProcessRwLock {
    fn read(self: &Arc<Self>) -> OwnedReadGuard {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        while guard.1 {
            guard = self
                .wake
                .wait(guard)
                .unwrap_or_else(PoisonError::into_inner);
        }
        guard.0 += 1;
        drop(guard);
        OwnedReadGuard(Arc::clone(self))
    }

    fn write(self: &Arc<Self>) -> OwnedWriteGuard {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        while guard.1 || guard.0 > 0 {
            guard = self
                .wake
                .wait(guard)
                .unwrap_or_else(PoisonError::into_inner);
        }
        guard.1 = true;
        drop(guard);
        OwnedWriteGuard(Arc::clone(self))
    }
}

struct OwnedReadGuard(Arc<ProcessRwLock>);

impl Drop for OwnedReadGuard {
    fn drop(&mut self) {
        let mut guard = self.0.state.lock().unwrap_or_else(PoisonError::into_inner);
        guard.0 -= 1;
        if guard.0 == 0 {
            self.0.wake.notify_all();
        }
    }
}

struct OwnedWriteGuard(Arc<ProcessRwLock>);

impl Drop for OwnedWriteGuard {
    fn drop(&mut self) {
        let mut guard = self.0.state.lock().unwrap_or_else(PoisonError::into_inner);
        guard.1 = false;
        self.0.wake.notify_all();
    }
}

fn path_lock(path: &Path) -> Arc<ProcessRwLock> {
    static LOCKS: OnceLock<Mutex<HashMap<PathBuf, Arc<ProcessRwLock>>>> = OnceLock::new();
    let map = LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = map.lock().unwrap_or_else(PoisonError::into_inner);
    Arc::clone(guard.entry(path.to_path_buf()).or_default())
}

// Drop order matters: release the OS file lock before the in-process lock.
struct StoreWriteGuard {
    _file: Option<File>,
    _local: OwnedWriteGuard,
}

struct StoreReadGuard {
    _file: Option<File>,
    _local: OwnedReadGuard,
}

/// A credential store. Clones share the same backends and write lock.
///
/// File-backed stores serialize mutations across clones, independently opened
/// stores, and separate processes using an OS file lock in the store directory.
#[derive(Clone)]
pub struct KeyStore {
    kind: StorageKind,
    primary: Arc<dyn KeyBackend>,
    fallback: Option<Arc<Vault>>,
    // Serializes read-modify-write sequences across clones when no lock
    // directory is configured (in-memory or custom backends).
    write_lock: Arc<ProcessRwLock>,
    lock_dir: Option<PathBuf>,
}

impl fmt::Debug for KeyStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KeyStore")
            .field("storage_kind", &self.kind)
            .finish_non_exhaustive()
    }
}

impl KeyStore {
    /// Selects the native keyring with a vault fallback, or the isolated
    /// vault directory given by [`CREDENTIALS_DIR_ENV`].
    #[must_use]
    pub fn open_default() -> Self {
        if let Some(dir) = non_empty_env(CREDENTIALS_DIR_ENV) {
            return Self::open_vault_only(PathBuf::from(dir));
        }
        let dir = default_runvil_dir();
        let Some((kind, native)) = keyring::open() else {
            return Self::open_vault_only(dir);
        };
        Self {
            kind,
            primary: Arc::new(native),
            fallback: Some(Arc::new(Vault::new(dir.clone()))),
            write_lock: Arc::default(),
            lock_dir: Some(dir),
        }
    }

    /// Uses only the encrypted files in `dir` for persistence.
    #[must_use]
    pub fn open_vault_only(dir: PathBuf) -> Self {
        Self {
            kind: StorageKind::EncryptedVault,
            primary: Arc::new(Vault::new(dir.clone())),
            fallback: None,
            write_lock: Arc::default(),
            lock_dir: Some(dir),
        }
    }

    /// Creates a fresh store whose contents live until its last clone drops.
    #[must_use]
    pub fn in_memory() -> Self {
        Self {
            kind: StorageKind::Memory,
            primary: Arc::new(Memory::default()),
            fallback: None,
            write_lock: Arc::default(),
            lock_dir: None,
        }
    }

    /// Uses the caller's backend for all persistent operations.
    #[must_use]
    pub fn with_backend(backend: Arc<dyn KeyBackend>) -> Self {
        Self {
            kind: StorageKind::Custom,
            primary: backend,
            fallback: None,
            write_lock: Arc::default(),
            lock_dir: None,
        }
    }

    fn lock_writes(&self) -> Result<StoreWriteGuard, Error> {
        let Some(dir) = &self.lock_dir else {
            return Ok(StoreWriteGuard {
                _file: None,
                _local: self.write_lock.write(),
            });
        };
        let lock_path = dir.join(LOCK_FILE_NAME);
        let local = path_lock(&lock_path).write();
        crate::vault::ensure_private_dir(dir)?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|err| {
                Error::from_text(
                    ErrorCode::Io,
                    format!("failed to open credential store lock: {}", err.kind()),
                )
            })?;
        file.lock().map_err(|err| {
            Error::from_text(
                ErrorCode::Io,
                format!(
                    "failed to lock credential store for writing: {}",
                    err.kind()
                ),
            )
        })?;
        Ok(StoreWriteGuard {
            _file: Some(file),
            _local: local,
        })
    }

    fn lock_reads(&self) -> Result<StoreReadGuard, Error> {
        let Some(dir) = &self.lock_dir else {
            return Ok(StoreReadGuard {
                _file: None,
                _local: self.write_lock.read(),
            });
        };
        let lock_path = dir.join(LOCK_FILE_NAME);
        let local = path_lock(&lock_path).read();
        let file = match File::open(&lock_path) {
            Ok(file) => {
                file.lock_shared().map_err(|err| {
                    Error::from_text(
                        ErrorCode::Io,
                        format!(
                            "failed to lock credential store for reading: {}",
                            err.kind()
                        ),
                    )
                })?;
                Some(file)
            }
            Err(err) if err.kind() == ErrorKind::NotFound => None,
            Err(err) => {
                return Err(Error::from_text(
                    ErrorCode::Io,
                    format!("failed to open credential store lock: {}", err.kind()),
                ));
            }
        };
        Ok(StoreReadGuard {
            _file: file,
            _local: local,
        })
    }

    /// Returns the primary storage kind.
    #[must_use]
    pub const fn storage_kind(&self) -> StorageKind {
        self.kind
    }

    /// Finds a provider by ID, alias or key variable and returns a handle that
    /// remembers the exact selected account across subsequent operations.
    ///
    /// # Errors
    /// Returns an error for an unknown provider or unreadable settings.
    pub fn provider(&self, query: &str) -> Result<Provider, Error> {
        let (entry, is_custom) = self.lookup_provider(query)?;
        Ok(Provider {
            store: self.clone(),
            entry,
            is_custom,
        })
    }

    /// Returns handles for all built-in providers in catalog order followed
    /// by saved custom endpoints.
    ///
    /// # Errors
    /// Returns an error if the settings cannot be read or decoded.
    pub fn providers(&self) -> Result<Vec<Provider>, Error> {
        let cfg = self.load_config()?;
        let mut out = Vec::with_capacity(catalog().len() + cfg.custom.len());
        for entry in catalog() {
            out.push(Provider {
                store: self.clone(),
                entry: entry.clone(),
                is_custom: false,
            });
        }
        for custom in &cfg.custom {
            out.push(Provider {
                store: self.clone(),
                entry: custom.to_provider_entry(),
                is_custom: true,
            });
        }
        Ok(out)
    }

    /// Finds a provider by ID, alias or key variable, and reports whether
    /// the provider is a custom endpoint.
    ///
    /// # Errors
    /// Returns an error for an unknown provider or unreadable settings.
    pub fn lookup_provider(&self, query: &str) -> Result<(ProviderEntry, bool), Error> {
        match find_provider(query) {
            Ok(entry) => Ok((entry.clone(), false)),
            Err(unknown) => {
                let name = query.trim();
                self.load_config()?
                    .custom
                    .iter()
                    .find(|custom| {
                        custom.id.eq_ignore_ascii_case(name)
                            || custom.key_env().eq_ignore_ascii_case(name)
                    })
                    .map(|custom| (custom.to_provider_entry(), true))
                    .ok_or(unknown)
            }
        }
    }

    /// Saves a provider key and returns the backend that accepted it.
    /// A Hub token authorizes the saved URL or the catalog default. To change
    /// both together, use [`Provider::set_key_and_base_url`].
    ///
    /// # Errors
    /// Returns an error for an unknown provider, invalid key or storage failure.
    pub fn set(&self, provider_or_env: &str, raw_secret: &str) -> Result<StorageKind, Error> {
        let _guard = self.lock_writes()?;
        self.provider(provider_or_env)?.set_key_locked(raw_secret)
    }

    /// Removes a key and, for a custom endpoint, its definition.
    /// Built-ins keep their URL overrides and return `false` on repeat removal.
    /// Removing a custom definition returns `true` even if its key was absent.
    /// After success, another lookup of that custom endpoint fails.
    ///
    /// # Errors
    /// Returns an error if lookup, removal or saving the settings fails.
    /// When a fallback is configured, both stores are tried before reporting
    /// a removal failure. If saving the updated settings fails before commit,
    /// the custom definition stays available for retry. If cleanup of the
    /// other store fails after commit, `ErrorFact::Reason` is
    /// `write_outcome_uncertain` and callers must reload before retrying.
    pub fn remove(&self, provider_or_env: &str) -> Result<bool, Error> {
        let _guard = self.lock_writes()?;
        let (entry, custom) = self.lookup_provider(provider_or_env)?;
        let removed = self.delete(&entry.key_env)?;
        if custom {
            let mut cfg = self.load_config()?;
            cfg.custom.retain(|item| item.id != entry.id);
            if let Err(err) = self.save_config(&cfg) {
                let detail = if reason_is(&err, WRITE_OUTCOME_UNCERTAIN) {
                    "key removal completed; custom endpoint cleanup was uncertain, reload before retrying"
                } else {
                    "key removal completed; custom endpoint definition remains for retry"
                };
                return Err(err.with_detail(detail));
            }
        }
        Ok(removed || custom)
    }

    /// Updates a custom endpoint or explicitly sets a built-in API root,
    /// even if it matches the catalog default. `None` or a blank URL clears
    /// a built-in override and leaves a custom endpoint unchanged.
    /// Returns the storage that accepted the updated settings, or `None` when
    /// clearing removed the last saved setting.
    ///
    /// # Errors
    /// Returns an error on lookup, URL validation or storage failure.
    pub fn set_base_url(
        &self,
        provider_or_env: &str,
        raw_url: Option<&str>,
    ) -> Result<Option<StorageKind>, Error> {
        let _guard = self.lock_writes()?;
        self.provider(provider_or_env)?.set_base_url_locked(raw_url)
    }

    /// Adds or updates a custom endpoint. A missing or blank key leaves
    /// the stored credential unchanged. The Host must approve reusing it at
    /// another destination. With a replacement key, a changed destination
    /// retires the old key before saving the definition.
    ///
    /// # Errors
    /// Returns an error for invalid settings or a failed write. Settings
    /// and keys are separate writes. When the definition succeeds and the key
    /// write fails before commit, `ErrorFact::Reason` is
    /// `endpoint_saved_key_failed` so callers can retry just the key via
    /// [`Self::set`]. When fallback cleanup fails after a commit,
    /// `ErrorFact::Reason` is `write_outcome_uncertain` and callers must
    /// reload before retrying.
    pub fn upsert_custom_endpoint(
        &self,
        id: &str,
        display_name: &str,
        base_url: &str,
        dialect: Dialect,
        api_key: Option<&str>,
    ) -> Result<SavedEndpoint, Error> {
        let _guard = self.lock_writes()?;
        let endpoint = build_custom_endpoint(id, display_name, base_url, dialect)?;
        let key = api_key
            .filter(|value| !value.trim().is_empty())
            .map(validate_secret)
            .transpose()?;
        let entry = endpoint.to_provider_entry();
        let mut cfg = self.load_config()?;
        // IDs and key variables share a lookup namespace. The key and URL
        // variables use the same normalized stem, so one check covers both.
        for item in &cfg.custom {
            if item.id == entry.id {
                continue;
            }
            let key_env = item.key_env();
            if key_env == entry.key_env
                || key_env.eq_ignore_ascii_case(&entry.id)
                || entry.key_env.eq_ignore_ascii_case(&item.id)
            {
                return Err(Error::setup(
                    "invalid_endpoint_id",
                    "custom endpoint ID conflicts with another endpoint's key variable; choose another ID",
                ));
            }
        }
        let changed = if let Some(existing) = cfg.custom.iter_mut().find(|item| item.id == entry.id)
        {
            let changed = existing.base_url != endpoint.base_url;
            *existing = endpoint;
            changed
        } else {
            // A settings reset can leave a key under this account name.
            cfg.custom.push(endpoint);
            true
        };
        let (settings, key_storage) = if let Some(key) = key {
            let (settings, storage) = self.save_endpoint_and_key(&cfg, &entry, key, changed)?;
            (settings, Some(storage))
        } else {
            (self.save_config(&cfg)?, None)
        };
        Ok(SavedEndpoint {
            entry,
            settings_storage: settings.unwrap_or(self.kind),
            key_storage,
        })
    }

    /// Removes saved URL overrides, custom definitions, MCP definitions and
    /// the saved default model without decoding them. Returns whether a
    /// settings account existed.
    ///
    /// All keys and MCP secret accounts remain stored. Before using them again,
    /// the Host must confirm any change of destination, including a restored default.
    ///
    /// # Errors
    /// Returns an error if either backend fails to remove its settings.
    pub fn reset_settings(&self) -> Result<bool, Error> {
        let _guard = self.lock_writes()?;
        self.delete(CONFIG_ACCOUNT)
    }

    /// Returns the stored byte size of the compressed `config` account and the
    /// native keyring threshold before spilling to the encrypted vault.
    ///
    /// # Errors
    /// Returns an error if storage cannot read the `config` account.
    pub fn config_usage(&self) -> Result<ConfigUsage, Error> {
        let _guard = self.lock_reads()?;
        let used_bytes = self.read(CONFIG_ACCOUNT)?.map_or(0, |(blob, _)| blob.len());
        Ok(ConfigUsage {
            used_bytes,
            limit_bytes: WINCRED_BLOB_CAP,
        })
    }

    /// Lists display-safe MCP server status rows using the current process environment.
    ///
    /// # Errors
    /// Returns an error if the settings record or a server's secret account cannot be read.
    pub fn mcp_servers(&self) -> Result<Vec<McpServerStatus>, Error> {
        self.mcp_servers_with(&McpEnv::from_process())
    }

    /// Lists display-safe MCP server status rows using `env` for target resolution.
    ///
    /// # Errors
    /// Returns an error if the settings record cannot be read.
    pub fn mcp_servers_with(&self, env: &McpEnv<'_>) -> Result<Vec<McpServerStatus>, Error> {
        let _guard = self.lock_reads()?;
        let cfg = self.load_config()?;
        let mut out = Vec::with_capacity(cfg.mcp_servers.len());
        for (name, spec) in &cfg.mcp_servers {
            out.push(self.mcp_status_inner(name, spec, env));
        }
        Ok(out)
    }

    /// Returns a handle targeting the exact saved MCP server `name`.
    ///
    /// # Errors
    /// Returns an error for an invalid name, unknown server, or unreadable settings.
    pub fn mcp_server(&self, name: &str) -> Result<McpServer, Error> {
        let name = validate_mcp_name(name)?;
        let cfg = self.load_config()?;
        if !cfg.mcp_servers.contains_key(&name) {
            return Err(Error::setup(
                "unknown_mcp_server",
                "MCP server does not exist",
            ));
        }
        Ok(McpServer {
            store: self.clone(),
            name,
        })
    }

    /// Creates a new outbound MCP server using the current process environment.
    ///
    /// # Errors
    /// Returns an error if the name already exists, validation fails, a new secret
    /// lacks a resolved destination, or storage fails.
    pub fn add_mcp_server(
        &self,
        name: &str,
        input: &McpServerInput,
    ) -> Result<SavedMcpServer, Error> {
        self.add_mcp_server_with(name, input, &McpEnv::from_process())
    }

    /// Creates a new outbound MCP server using `env` to resolve and bind its destination.
    ///
    /// # Errors
    /// Returns an error if the name already exists, validation fails, a new secret
    /// lacks a resolved destination, or storage fails.
    pub fn add_mcp_server_with(
        &self,
        name: &str,
        input: &McpServerInput,
        env: &McpEnv<'_>,
    ) -> Result<SavedMcpServer, Error> {
        let _guard = self.lock_writes()?;
        let name = validate_mcp_name(name)?;
        self.save_mcp_locked(&name, input, true, env)
    }

    /// Resolves enabled MCP servers for Host startup using the process environment.
    /// Disabled servers are skipped before reading their secret accounts.
    ///
    /// # Errors
    /// Returns an error if settings or an enabled server's secret account cannot
    /// be read, or if an enabled server's target or credentials fail resolution.
    pub fn resolve_mcp_servers(&self) -> Result<Vec<ResolvedMcpServer>, Error> {
        self.resolve_mcp_servers_with(&McpEnv::from_process())
    }

    /// Resolves enabled MCP servers using `env`, skipping disabled entries before
    /// reading their secret accounts.
    ///
    /// # Errors
    /// Returns an error if settings or an enabled server's secret account cannot
    /// be read, or if an enabled server's target or credentials fail resolution.
    pub fn resolve_mcp_servers_with(
        &self,
        env: &McpEnv<'_>,
    ) -> Result<Vec<ResolvedMcpServer>, Error> {
        let _guard = self.lock_reads()?;
        let cfg = self.load_config()?;
        let mut out = Vec::new();
        for (name, spec) in &cfg.mcp_servers {
            if !spec.enabled {
                continue;
            }
            out.push(self.resolve_mcp_entry(name, spec, env)?);
        }
        Ok(out)
    }

    /// Validates and resolves an unsaved HTTP draft for a reachability probe,
    /// pulling retained headers only when `name` matches the exact approved URL.
    ///
    /// # Errors
    /// Returns an error for invalid input, unresolved URL/env, or if a retained
    /// header is requested for an unsaved or changed destination.
    pub fn resolve_mcp_http_draft(
        &self,
        name: Option<&str>,
        url: &str,
        headers: &[McpKeyValue],
    ) -> Result<ResolvedMcpHttp, Error> {
        self.resolve_mcp_http_draft_with(name, url, headers, &McpEnv::from_process())
    }

    /// Validates and resolves an unsaved HTTP draft using `env`.
    ///
    /// # Errors
    /// Returns an error for invalid input, unresolved URL/env, or if a retained
    /// header is requested for an unsaved or changed destination.
    pub fn resolve_mcp_http_draft_with(
        &self,
        name: Option<&str>,
        url: &str,
        headers: &[McpKeyValue],
        env: &McpEnv<'_>,
    ) -> Result<ResolvedMcpHttp, Error> {
        let trimmed_url = url.trim();
        let header_map = validate_header_rows(headers)?;
        let (target, _) = validate_target_input(&McpTargetInput::Remote {
            url: trimmed_url.to_owned(),
            headers: headers.to_vec(),
        })?;
        let ResolvedDest::Remote {
            url: resolved_url,
            destination,
            warnings,
        } = resolve_target(&target, env)?
        else {
            return Err(Error::setup(
                "mcp_target",
                "expected a remote HTTP MCP target",
            ));
        };
        let needs_saved = header_map.values().any(Option::is_none);
        let saved_values = if needs_saved {
            let Some(raw_name) = name.map(str::trim).filter(|s| !s.is_empty()) else {
                return Err(Error::setup(
                    "mcp_destination_changed",
                    "enter header values to test an unsaved MCP server",
                ));
            };
            let clean_name = validate_mcp_name(raw_name)?;
            let cfg = self.load_config()?;
            let Some(spec) = cfg.mcp_servers.get(&clean_name) else {
                return Err(Error::setup(
                    "unknown_mcp_server",
                    "MCP server does not exist",
                ));
            };
            if !matches!(spec.target, McpTarget::Remote { .. }) {
                return Err(Error::setup(
                    "mcp_destination_changed",
                    "enter header values to test a different MCP transport",
                ));
            }
            let (Some(saved), _) = self.load_mcp_secrets(&clean_name)? else {
                return Err(Error::setup(
                    "mcp_destination_changed",
                    "enter header values to test this MCP URL",
                ));
            };
            if saved.destination != destination {
                return Err(Error::setup(
                    "mcp_destination_changed",
                    "destination changed; enter header values to test this MCP URL",
                ));
            }
            saved.values
        } else {
            BTreeMap::new()
        };
        let mut raw_headers = BTreeMap::new();
        for (key, maybe_val) in header_map {
            let value = match maybe_val {
                Some(val) => val,
                None => lookup_header_value(&saved_values, &key).ok_or_else(|| {
                    Error::setup(
                        "invalid_secret",
                        format!("no stored value found for header `{key}`; enter a value"),
                    )
                })?,
            };
            raw_headers.insert(key, value);
        }
        let expanded = expand_secret_map(&raw_headers, env, true)?;
        let (_, _) = parse_mcp_url(&resolved_url)?;
        Ok(ResolvedMcpHttp {
            url: resolved_url,
            headers: expanded,
            warnings,
        })
    }

    fn load_mcp_secrets(
        &self,
        name: &str,
    ) -> Result<(Option<SavedMcpSecrets>, CredentialSource), Error> {
        let account = mcp_secret_account(name);
        match self.read(&account)? {
            Some((bytes, source)) => Ok((Some(decode_mcp_secrets(&bytes)?), source)),
            None => Ok((None, CredentialSource::Unset)),
        }
    }

    fn mcp_status_inner(
        &self,
        name: &str,
        spec: &McpServerSpec,
        env: &McpEnv<'_>,
    ) -> McpServerStatus {
        let resolved = resolve_target(&spec.target, env);
        let (target_error, warnings) = match &resolved {
            Ok(dest) => (None, dest.warnings().to_vec()),
            Err(err) => (Some(err.message.clone()), Vec::new()),
        };
        let (secret_hints, source, saved_for_other_target, secret_error) =
            match self.load_mcp_secrets(name) {
                Ok((Some(saved), source)) => {
                    let matches = resolved
                        .as_ref()
                        .is_ok_and(|dest| dest.destination() == saved.destination);
                    let mut hints = BTreeMap::new();
                    for (key, val) in &saved.values {
                        if let Some(hint) = secret_hint(Some(val)) {
                            hints.insert(key.clone(), hint);
                        }
                    }
                    if matches {
                        (hints, source, false, None)
                    } else {
                        (BTreeMap::new(), CredentialSource::Unset, true, None)
                    }
                }
                Ok((None, _)) => (BTreeMap::new(), CredentialSource::Unset, false, None),
                Err(err) => (
                    BTreeMap::new(),
                    CredentialSource::Unset,
                    false,
                    Some(err.message),
                ),
            };
        McpServerStatus {
            name: name.to_owned(),
            spec: spec.clone(),
            secret_hints,
            source,
            saved_for_other_target,
            target_error: target_error.or(secret_error),
            warnings,
        }
    }

    fn resolve_mcp_entry(
        &self,
        name: &str,
        spec: &McpServerSpec,
        env: &McpEnv<'_>,
    ) -> Result<ResolvedMcpServer, Error> {
        let dest = resolve_target(&spec.target, env)?;
        let (saved_opt, source) = self.load_mcp_secrets(name)?;
        let (raw_secrets, eff_source) = match saved_opt {
            Some(saved) if saved.destination == dest.destination() => (saved.values, source),
            Some(_) | None => (BTreeMap::new(), CredentialSource::Unset),
        };
        let required_keys: &[String] = match &spec.target {
            McpTarget::Remote { header_keys, .. } => header_keys,
            McpTarget::Local { env_keys, .. } => env_keys,
        };
        let mut filtered = BTreeMap::new();
        for key in required_keys {
            if let Some(val) = raw_secrets.get(key) {
                filtered.insert(key.clone(), val.clone());
            }
        }
        let warnings = dest.warnings().to_vec();
        let target = match dest {
            ResolvedDest::Remote { url, .. } => ResolvedMcpTarget::Remote {
                url,
                headers: expand_secret_map(&filtered, env, true)?,
            },
            ResolvedDest::Local {
                command, args, cwd, ..
            } => ResolvedMcpTarget::Local {
                command,
                args,
                cwd,
                env: expand_secret_map(&filtered, env, false)?,
            },
        };
        Ok(ResolvedMcpServer {
            name: name.to_owned(),
            limits: spec.limits,
            target,
            source: eff_source,
            warnings,
        })
    }

    fn save_mcp_locked(
        &self,
        name: &str,
        input: &McpServerInput,
        is_create: bool,
        env: &McpEnv<'_>,
    ) -> Result<SavedMcpServer, Error> {
        let mut cfg = self.load_config()?;
        let (existing_enabled, existing_limits) = match cfg.mcp_servers.get(name) {
            Some(_) if is_create => {
                return Err(Error::setup(
                    "duplicate_mcp_server",
                    "MCP server already exists; choose another name or edit the existing server",
                ));
            }
            Some(spec) => (spec.enabled, spec.limits),
            None if !is_create => {
                return Err(Error::setup(
                    "unknown_mcp_server",
                    "selected MCP server no longer exists",
                ));
            }
            None => {
                ensure_server_capacity(cfg.mcp_servers.len())?;
                (true, None)
            }
        };
        let limits = checked_limits(input.limits.or(existing_limits))?;
        let (target, edited_map) = validate_target_input(&input.target)?;
        let has_new_secrets = edited_map.values().any(Option::is_some);
        let next_dest = resolve_target(&target, env);
        if has_new_secrets && let Err(err) = next_dest {
            return Err(err);
        }
        let account = mcp_secret_account(name);
        let is_remote = matches!(target, McpTarget::Remote { .. });
        let existing_saved = if is_create {
            None
        } else {
            match self.load_mcp_secrets(name) {
                Ok((saved, _)) => saved,
                Err(err)
                    if has_new_secrets
                        && edited_map.values().all(Option::is_some)
                        && reason_is(&err, "invalid_secret") =>
                {
                    None
                }
                Err(err) => return Err(err),
            }
        };
        let same_target = match (&next_dest, &existing_saved) {
            (Ok(dest), Some(saved)) => dest.destination() == saved.destination,
            _ => false,
        };
        let secret_action = plan_mcp_secret_action(
            &McpSecretPlan {
                is_create,
                is_remote,
                same_target,
                has_new_secrets,
            },
            &edited_map,
            existing_saved.as_ref(),
            next_dest.as_ref().ok().map(ResolvedDest::destination),
        )?;
        let next_spec = McpServerSpec {
            enabled: input.enabled.unwrap_or(existing_enabled),
            limits,
            target,
        };
        cfg.mcp_servers.insert(name.to_owned(), next_spec.clone());
        let settings_storage = self.save_config(&cfg)?.unwrap_or(self.kind);
        let secrets_storage = match secret_action {
            McpSecretAction::Leave => None,
            McpSecretAction::Delete => {
                let _ = self.delete(&account).map_err(|err| {
                    err.with_detail("MCP server settings saved; failed to remove older credentials")
                })?;
                None
            }
            McpSecretAction::Write(saved) => {
                let bytes = encode_mcp_secrets(&saved)?;
                let kind = self.write(&account, &bytes).map_err(|err| {
                    if reason_is(&err, WRITE_OUTCOME_UNCERTAIN) {
                        err.with_detail(
                            "MCP server settings saved; reload before retrying credentials",
                        )
                    } else {
                        with_fact(
                            err.with_detail("MCP server settings saved; retry saving credentials"),
                            ErrorFact::Reason,
                            MCP_SAVED_SECRETS_FAILED,
                        )
                    }
                })?;
                Some(kind)
            }
        };
        let status = self.mcp_status_inner(name, &next_spec, env);
        Ok(SavedMcpServer {
            status,
            settings_storage,
            secrets_storage,
        })
    }

    /// Returns the saved global default model slug, or `None` when unset.
    ///
    /// # Errors
    /// Returns an error if the stored settings cannot be read or decoded.
    pub fn default_model(&self) -> Result<Option<String>, Error> {
        let _guard = self.lock_reads()?;
        Ok(self.load_config()?.roles.get("default").cloned())
    }

    /// Sets or clears the saved global default model slug under the store's
    /// write lock.
    ///
    /// Passing `None` or a blank slug clears the default model. Saving also
    /// removes any legacy non-default role entries from stored settings.
    /// Returns the storage that accepted the updated settings, or `None` when
    /// clearing removed the last saved setting.
    ///
    /// # Errors
    /// Returns an error if `model_slug` contains control characters, the
    /// settings edit exceeds the size limit, or the storage backend rejects
    /// the write.
    pub fn set_default_model(
        &self,
        model_slug: Option<&str>,
    ) -> Result<Option<StorageKind>, Error> {
        let _guard = self.lock_writes()?;
        let slug = model_slug
            .map(model_name)
            .transpose()?
            .flatten()
            .map(str::to_owned);
        let mut cfg = self.load_config()?;
        cfg.roles.clear();
        if let Some(slug) = slug {
            cfg.roles.insert("default".to_owned(), slug);
        }
        self.save_config(&cfg)
    }

    /// Resolves a key from the environment first, then persistent storage.
    ///
    /// # Errors
    /// Returns an error when the stored credential cannot be read or decoded.
    pub fn resolve_entry(
        &self,
        entry: &ProviderEntry,
    ) -> Result<Option<(String, CredentialSource)>, Error> {
        if entry.kind == ProviderKind::Asset {
            let asset = self.resolve_asset(entry, &self.load_config()?, true, &non_empty_env)??;
            return Ok(asset
                .token
                .map(|key| (key.expose_secret().to_owned(), asset.source)));
        }
        self.resolve_key(entry, true, &non_empty_env)
    }

    fn resolve_key(
        &self,
        entry: &ProviderEntry,
        include_store: bool,
        read_env: &dyn Fn(&str) -> Option<String>,
    ) -> Result<Option<(String, CredentialSource)>, Error> {
        if let Some(value) = read_env(&entry.key_env) {
            return Ok(Some((value, CredentialSource::Env)));
        }
        if include_store {
            self.read_stored(&entry.key_env)
        } else {
            Ok(None)
        }
    }

    fn resolve_asset(
        &self,
        entry: &ProviderEntry,
        cfg: &StoredConfig,
        include_store: bool,
        read_env: &dyn Fn(&str) -> Option<String>,
    ) -> Result<Result<AssetEndpoint, Error>, Error> {
        let override_url = read_env(&entry.url_env);
        let root = override_url
            .as_ref()
            .or_else(|| cfg.urls.get(&entry.id))
            .unwrap_or(&entry.base_url);
        let base_url = match parse_asset_root(root) {
            Ok(base_url) => base_url,
            Err(error) => return Ok(Err(error)),
        };
        // A saved mirror cannot opt into receiving a token from the environment.
        let allow_env = override_url.is_some() || base_url.url() == entry.base_url;
        let credential = self.resolve_key(entry, include_store, &|name| {
            if allow_env { read_env(name) } else { None }
        })?;
        AssetEndpoint::resolve(base_url, credential).map(Ok)
    }

    fn resolve_one(
        &self,
        entry: &ProviderEntry,
        is_custom: bool,
        include_store: bool,
        read_env: &dyn Fn(&str) -> Option<String>,
    ) -> Result<ServiceEndpoint, Error> {
        let cfg = if include_store {
            self.load_config()?
        } else {
            StoredConfig::default()
        };
        if include_store && is_custom {
            let exists = cfg
                .custom
                .iter()
                .any(|item| item.id == entry.id && item.key_env() == entry.key_env);
            if !exists {
                return Err(Error::setup(
                    "unknown_provider",
                    "selected custom endpoint no longer exists",
                ));
            }
        }
        let read_env = |name: &str| read_env(name).filter(|value| !value.is_empty());
        if entry.kind == ProviderKind::Asset {
            let asset = self.resolve_asset(entry, &cfg, include_store, &read_env)??;
            return Ok(ServiceEndpoint {
                base_url: asset.base_url,
                key: asset.token,
                source: asset.source,
                saved_for_other_url: asset.saved_for_other_url,
            });
        }
        let url = read_env(&entry.url_env).unwrap_or_else(|| saved_url(&cfg, entry, is_custom));
        let base_url = parse_base_url(&url)?;
        let (key, source) = match self.resolve_key(entry, include_store, &read_env)? {
            Some((raw, source)) => (Some(SecretString::new(validate_secret(&raw)?)?), source),
            None => (None, CredentialSource::Unset),
        };
        Ok(ServiceEndpoint {
            base_url,
            key,
            source,
            saved_for_other_url: false,
        })
    }

    /// Returns the environment override, saved URL or catalog default, in that order.
    ///
    /// # Errors
    /// Returns an error when settings cannot be read or the Hub root is invalid.
    pub fn effective_base_url(&self, entry: &ProviderEntry) -> Result<String, Error> {
        let url = match non_empty_env(&entry.url_env) {
            Some(url) => url,
            None => saved_url(&self.load_config()?, entry, !entry.is_builtin()),
        };
        if entry.kind == ProviderKind::Asset {
            return parse_asset_root(&url).map(String::from);
        }
        Ok(url)
    }

    /// Returns a masked status row. Pass the custom flag from [`Self::lookup_provider`].
    ///
    /// # Errors
    /// Returns an error if the settings or key cannot be read.
    pub fn status_for(
        &self,
        entry: &ProviderEntry,
        is_custom: bool,
    ) -> Result<CredentialStatus, Error> {
        self.status_with_cfg(entry, is_custom, &self.load_config()?, &non_empty_env)
    }

    /// Lists built-in providers in catalog order followed by custom endpoints.
    ///
    /// # Errors
    /// Returns an error if the settings or a credential cannot be read.
    pub fn list_status(&self) -> Result<Vec<CredentialStatus>, Error> {
        let _guard = self.lock_reads()?;
        let cfg = self.load_config()?;
        let mut rows = Vec::with_capacity(catalog().len() + cfg.custom.len());
        for entry in catalog() {
            rows.push(self.status_with_cfg(entry, false, &cfg, &non_empty_env)?);
        }
        for custom in &cfg.custom {
            rows.push(self.status_with_cfg(
                &custom.to_provider_entry(),
                true,
                &cfg,
                &non_empty_env,
            )?);
        }
        Ok(rows)
    }

    fn status_with_cfg(
        &self,
        entry: &ProviderEntry,
        is_custom: bool,
        cfg: &StoredConfig,
        read_env: &impl Fn(&str) -> Option<String>,
    ) -> Result<CredentialStatus, Error> {
        let mut saved_for_other_url = false;
        let explicit_url =
            is_custom || read_env(&entry.url_env).is_some() || cfg.urls.contains_key(&entry.id);
        let (source, hint, effective_base_url) = if entry.kind == ProviderKind::Asset {
            match self.resolve_asset(entry, cfg, true, read_env)? {
                Ok(hub) => {
                    saved_for_other_url = hub.saved_for_other_url;
                    let hint = secret_hint(hub.token.as_ref().map(SecretString::expose_secret));
                    (hub.source, hint, hub.base_url.into())
                }
                // A malformed environment override can contain a secret.
                Err(_) => (CredentialSource::Unset, None, String::new()),
            }
        } else {
            let (source, hint) = match self.resolve_key(entry, true, read_env)? {
                Some((key, source)) => (source, secret_hint(Some(&key))),
                None => (CredentialSource::Unset, None),
            };
            (
                source,
                hint,
                read_env(&entry.url_env).unwrap_or_else(|| saved_url(cfg, entry, is_custom)),
            )
        };
        let category = match entry.category {
            ProviderCategory::Frontier => "frontier",
            ProviderCategory::Fast => "fast",
            ProviderCategory::Local => "local",
            ProviderCategory::Tools => "tools",
        };
        Ok(CredentialStatus {
            id: entry.id.clone(),
            display_name: entry.display_name.clone(),
            key_env: entry.key_env.clone(),
            url_env: entry.url_env.clone(),
            effective_base_url,
            console_url: entry.console_url.clone(),
            key_prefix: entry.key_prefix.clone(),
            kind: entry.kind,
            category: category.to_owned(),
            source,
            hint,
            explicit_url,
            saved_for_other_url,
            supports_oauth: entry.oauth.is_some(),
            is_custom,
        })
    }

    /// Starts building a resolution policy using the environment first, then
    /// persistent storage.
    #[must_use]
    pub fn resolver(&self) -> Resolver<'_> {
        Resolver {
            store: self,
            include_store: true,
            read_env: Box::new(non_empty_env),
        }
    }

    /// Returns configured direct model endpoints in catalog order, then custom
    /// endpoints. A route qualifies with a key or an explicit loopback URL
    /// (a custom endpoint or a URL override). A catalog default alone does
    /// not establish that a local server is available. This performs no probes.
    ///
    /// # Errors
    /// Returns an error for unreadable model settings or keys, or invalid routes.
    pub fn endpoints(&self) -> Result<Vec<Endpoint>, Error> {
        self.resolver().endpoints()
    }

    /// Returns discovery states for all model providers using the environment
    /// first, then persistent storage, without reading search or asset keys.
    ///
    /// # Errors
    /// Returns an error if persistent settings or stored model keys cannot be read.
    pub fn model_sources(&self) -> Result<Vec<ModelSource>, Error> {
        self.resolver().model_sources()
    }

    /// Resolves all direct model routes, Brave Search, Hub assets, and the saved
    /// default model using the environment first, then persistent storage.
    ///
    /// # Errors
    /// Returns an error for unreadable settings or keys. Per-provider URL
    /// errors are recorded on the returned snapshot.
    pub fn resolve(&self) -> Result<ResolvedSecrets, Error> {
        self.resolver().resolve()
    }

    fn resolve_model_endpoint(
        &self,
        entry: &ProviderEntry,
        is_custom: bool,
        include_store: bool,
        read_env: &dyn Fn(&str) -> Option<String>,
    ) -> Result<Option<Endpoint>, Error> {
        if entry.kind != ProviderKind::Model {
            return Err(Error::setup(
                "invalid_provider",
                "expected a direct model provider",
            ));
        }
        let cfg = if include_store {
            self.load_config()?
        } else {
            StoredConfig::default()
        };
        if include_store && is_custom {
            let exists = cfg
                .custom
                .iter()
                .any(|item| item.id == entry.id && item.key_env() == entry.key_env);
            if !exists {
                return Err(Error::setup(
                    "unknown_provider",
                    "selected custom endpoint no longer exists",
                ));
            }
        }
        let read_env = |name: &str| read_env(name).filter(|value| !value.is_empty());
        let url = read_env(&entry.url_env).or_else(|| {
            if is_custom {
                Some(saved_url(&cfg, entry, true))
            } else {
                cfg.urls.get(&entry.id).cloned()
            }
        });
        let provider = entry.model_provider()?;
        let base_url = match &url {
            Some(url) => parse_base_url(url)?,
            None => provider.base_url.clone(),
        };
        let key = self
            .resolve_key(entry, include_store, &read_env)?
            .map(|(value, _)| value);
        let explicit_loopback = (is_custom || url.is_some()) && base_url.is_loopback();
        if key.is_some() || explicit_loopback {
            let key = key
                .map(|raw| SecretString::new(validate_secret(&raw)?))
                .transpose()?;
            Ok(Some(Endpoint::new(
                entry.id.clone(),
                provider,
                base_url,
                key,
            )?))
        } else {
            Ok(None)
        }
    }

    fn resolve_inner(
        &self,
        scope: Resolution,
        include_store: bool,
        read_env: &dyn Fn(&str) -> Option<String>,
    ) -> Result<ResolvedSecrets, Error> {
        let cfg = if include_store {
            self.load_config()?
        } else {
            StoredConfig::default()
        };
        let read_env = |name: &str| read_env(name).filter(|value| !value.is_empty());
        let mut out = ResolvedSecrets::default();
        let mut visit = |entry: &ProviderEntry, custom: bool| -> Result<(), Error> {
            if matches!(
                scope,
                Resolution::ConfiguredModels | Resolution::ModelSources
            ) && entry.kind != ProviderKind::Model
            {
                return Ok(());
            }
            match entry.kind {
                ProviderKind::Model => {
                    // Custom definitions own their URL.
                    let mut url = read_env(&entry.url_env);
                    if !custom && url.is_none() {
                        url = cfg.urls.get(&entry.id).cloned();
                    }
                    let key = self
                        .resolve_key(entry, include_store, &read_env)?
                        .map(|(value, _)| value);
                    let route = entry.model_provider().and_then(|provider| {
                        let base = match &url {
                            Some(url) => parse_base_url(url)?,
                            None => provider.base_url.clone(),
                        };
                        Ok((provider, base))
                    });
                    let (provider, base_url) = match route {
                        Ok(route) => route,
                        Err(error)
                            if matches!(scope, Resolution::Run | Resolution::ModelSources) =>
                        {
                            record_model_error(&mut out, entry, custom, error.clone());
                            out.model_sources.push(ModelSource {
                                entry: entry.clone(),
                                is_custom: custom,
                                state: ModelSourceState::Invalid(error),
                            });
                            return Ok(());
                        }
                        Err(error) => return Err(error),
                    };
                    let explicit_loopback = (custom || url.is_some()) && base_url.is_loopback();
                    let is_configured = key.is_some() || explicit_loopback;
                    if scope == Resolution::Run || is_configured {
                        let key = match key {
                            Some(raw) => match validate_secret(&raw).and_then(SecretString::new) {
                                Ok(secret) => Some(secret),
                                Err(error) if scope == Resolution::ModelSources => {
                                    out.provider_errors.insert(entry.id.clone(), error.clone());
                                    out.model_sources.push(ModelSource {
                                        entry: entry.clone(),
                                        is_custom: custom,
                                        state: ModelSourceState::Invalid(error),
                                    });
                                    return Ok(());
                                }
                                Err(error) => return Err(error),
                            },
                            None => None,
                        };
                        let route = Endpoint::new(entry.id.clone(), provider, base_url, key)?;
                        if is_configured {
                            out.model_sources.push(ModelSource {
                                entry: entry.clone(),
                                is_custom: custom,
                                state: ModelSourceState::Ready(route.clone()),
                            });
                        } else {
                            out.model_sources.push(ModelSource {
                                entry: entry.clone(),
                                is_custom: custom,
                                state: ModelSourceState::Unconfigured,
                            });
                        }
                        let sibling = route.responses_sibling();
                        out.endpoints.push(route);
                        out.endpoints.extend(sibling);
                    } else {
                        out.model_sources.push(ModelSource {
                            entry: entry.clone(),
                            is_custom: custom,
                            state: ModelSourceState::Unconfigured,
                        });
                    }
                }
                ProviderKind::Search => {
                    let url =
                        read_env(&entry.url_env).unwrap_or_else(|| saved_url(&cfg, entry, custom));
                    let resolved_key = self.resolve_key(entry, include_store, &read_env)?;
                    out.brave_key_configured = resolved_key.is_some();
                    match parse_base_url(&url) {
                        Ok(base_url) => {
                            let (key, source) = match resolved_key {
                                Some((raw, source)) => {
                                    (Some(SecretString::new(validate_secret(&raw)?)?), source)
                                }
                                None => (None, CredentialSource::Unset),
                            };
                            out.brave = Some(ServiceEndpoint {
                                base_url,
                                key,
                                source,
                                saved_for_other_url: false,
                            });
                        }
                        Err(error) => {
                            out.invalid_endpoint_urls.push(entry.id.clone());
                            out.provider_errors.insert(entry.id.clone(), error);
                        }
                    }
                }
                ProviderKind::Asset => {
                    match self.resolve_asset(entry, &cfg, include_store, &read_env)? {
                        Ok(hub) => out.huggingface = Some(hub),
                        Err(error) => {
                            out.huggingface = None;
                            out.invalid_endpoint_urls.push(entry.id.clone());
                            out.provider_errors.insert(entry.id.clone(), error);
                        }
                    }
                }
            }
            Ok(())
        };
        for entry in catalog() {
            visit(entry, false)?;
        }
        for custom in &cfg.custom {
            if custom
                .id
                .eq_ignore_ascii_case(Dialect::OpenAiResponses.as_str())
            {
                return Err(Error::setup(
                    "invalid_endpoint_id",
                    "custom endpoint conflicts with openai-responses",
                ));
            }
            visit(&custom.to_provider_entry(), true)?;
        }
        out.default_model = cfg.roles.get("default").cloned();
        Ok(out)
    }

    fn load_config(&self) -> Result<StoredConfig, Error> {
        match self.read(CONFIG_ACCOUNT)? {
            Some((blob, _)) => decode_config(&blob),
            None => Ok(StoredConfig::default()),
        }
    }

    fn save_config(&self, cfg: &StoredConfig) -> Result<Option<StorageKind>, Error> {
        self.write_config(cfg, None)
    }

    fn write_config(
        &self,
        cfg: &StoredConfig,
        retire_key: Option<&str>,
    ) -> Result<Option<StorageKind>, Error> {
        // Finish encoding before removing anything. Both copies of an unbound
        // key must be gone before a changed URL can become visible, even if
        // publishing the settings commits and then returns an error.
        let blob = (!cfg.is_empty()).then(|| encode_config(cfg)).transpose()?;
        let removed = match retire_key {
            Some(account) => self.delete(account)?,
            None => false,
        };
        let result = if let Some(blob) = blob {
            self.write(CONFIG_ACCOUNT, &blob).map(Some)
        } else {
            self.delete(CONFIG_ACCOUNT).map(|_| None)
        };
        result.map_err(|err| {
            if removed {
                err.with_detail("previous key removed; reload settings and retry both changes")
            } else {
                err
            }
        })
    }

    fn save_endpoint_and_key(
        &self,
        cfg: &StoredConfig,
        entry: &ProviderEntry,
        secret: &str,
        destination_changed: bool,
    ) -> Result<(Option<StorageKind>, StorageKind), Error> {
        // Hub tokens already bind their approved root in the secret account.
        let token;
        let (key, retire) = if entry.kind == ProviderKind::Asset {
            token = hub_token(cfg, entry, secret)?;
            (token.as_slice(), None)
        } else {
            (
                secret.as_bytes(),
                destination_changed.then_some(entry.key_env.as_str()),
            )
        };
        let settings = self.write_config(cfg, retire)?;
        let storage = self.write(&entry.key_env, key).map_err(|err| {
            if reason_is(&err, WRITE_OUTCOME_UNCERTAIN) {
                err.with_detail("endpoint settings saved; reload before retrying the key")
            } else {
                with_fact(
                    err.with_detail("endpoint settings saved; retry saving the API key"),
                    ErrorFact::Reason,
                    ENDPOINT_SAVED_KEY_FAILED,
                )
            }
        })?;
        Ok((settings, storage))
    }

    fn read_stored(&self, account: &str) -> Result<Option<(String, CredentialSource)>, Error> {
        let Some((bytes, source)) = self.read(account)? else {
            return Ok(None);
        };
        let key = String::from_utf8(bytes).map_err(|_| {
            Error::setup(
                "invalid_secret",
                "expected a UTF-8 credential; remove and reapply the key",
            )
        })?;
        Ok(Some((key, source)))
    }

    fn read(&self, account: &str) -> Result<Option<(Vec<u8>, CredentialSource)>, Error> {
        let primary = self.primary.get_bytes(account);
        if let Some(vault) = &self.fallback
            && !matches!(primary, Ok(Some(_)))
            && let Some(value) = vault.get_bytes(account)?
        {
            return Ok(Some((value, CredentialSource::Vault)));
        }
        Ok(primary?.map(|value| (value, self.kind.source())))
    }

    fn write(&self, account: &str, value: &[u8]) -> Result<StorageKind, Error> {
        let Some(vault) = &self.fallback else {
            self.primary.set_bytes(account, value)?;
            return Ok(self.kind);
        };
        if (!is_binary_account(account) || value.len() <= WINCRED_BLOB_CAP)
            && self.primary.set_bytes(account, value).is_ok()
        {
            if let Err(err) = vault.remove(account) {
                return Err(with_fact(
                    err.with_detail(
                        "saved to the primary keyring; failed to remove the older vault copy, reload before retrying",
                    ),
                    ErrorFact::Reason,
                    WRITE_OUTCOME_UNCERTAIN,
                ));
            }
            Ok(self.kind)
        } else {
            vault.set_bytes(account, value)?;
            // Native entries take priority on the next read.
            if let Err(err) = self.primary.remove(account) {
                return Err(with_fact(
                    err.with_detail(
                        "saved to the encrypted vault; failed to remove the older keyring copy, reload before retrying",
                    ),
                    ErrorFact::Reason,
                    WRITE_OUTCOME_UNCERTAIN,
                ));
            }
            Ok(StorageKind::EncryptedVault)
        }
    }

    fn delete(&self, account: &str) -> Result<bool, Error> {
        let primary = self.primary.remove(account);
        let Some(vault) = &self.fallback else {
            return primary;
        };
        // A failed keyring operation must not skip removal of a fallback copy.
        match (primary, vault.remove(account)) {
            (Ok(keyring), Ok(vault)) => Ok(keyring || vault),
            (Err(err), Ok(true)) => Err(with_fact(
                err.with_detail("removed the vault entry; retry keyring removal"),
                ErrorFact::Reason,
                WRITE_OUTCOME_UNCERTAIN,
            )),
            (Ok(true), Err(err)) => Err(with_fact(
                err.with_detail("removed the keyring entry; retry vault removal"),
                ErrorFact::Reason,
                WRITE_OUTCOME_UNCERTAIN,
            )),
            (Err(primary), Err(fallback)) => Err(with_fact(
                primary
                    .with_cause(&fallback)
                    .with_detail("removal failed in both the keyring and vault"),
                ErrorFact::Reason,
                WRITE_OUTCOME_UNCERTAIN,
            )),
            (Err(err), Ok(false)) | (Ok(false), Err(err)) => Err(err),
        }
    }
}

fn is_binary_account(account: &str) -> bool {
    account == CONFIG_ACCOUNT || account.starts_with(MCP_SECRET_PREFIX)
}

enum McpSecretAction {
    Leave,
    Delete,
    Write(SavedMcpSecrets),
}

fn lookup_header_value(values: &BTreeMap<String, String>, key: &str) -> Option<String> {
    values.get(key).cloned().or_else(|| {
        values
            .iter()
            .find(|(existing, _)| existing.eq_ignore_ascii_case(key))
            .map(|(_, val)| val.clone())
    })
}

#[expect(
    clippy::struct_excessive_bools,
    reason = "internal secret planning flags grouped to avoid excessive bool parameters"
)]
struct McpSecretPlan {
    is_create: bool,
    is_remote: bool,
    same_target: bool,
    has_new_secrets: bool,
}

fn plan_mcp_secret_action(
    plan: &McpSecretPlan,
    edited: &BTreeMap<String, Option<String>>,
    existing: Option<&SavedMcpSecrets>,
    next_dest: Option<&str>,
) -> Result<McpSecretAction, Error> {
    if plan.is_create {
        if edited.is_empty() {
            // Clear any orphaned secret account left behind by a prior settings reset.
            return Ok(McpSecretAction::Delete);
        }
        let mut values = BTreeMap::new();
        for (key, maybe_val) in edited {
            let Some(val) = maybe_val else {
                return Err(Error::setup(
                    "invalid_secret",
                    format!("enter a value for `{key}`"),
                ));
            };
            values.insert(key.clone(), val.clone());
        }
        let dest = next_dest.ok_or_else(|| {
            Error::setup(
                "mcp_target_unresolved",
                "resolve the MCP target before saving credentials",
            )
        })?;
        return Ok(McpSecretAction::Write(SavedMcpSecrets {
            destination: dest.to_owned(),
            values,
        }));
    }
    if edited.is_empty() {
        return Ok(if existing.is_some() {
            McpSecretAction::Delete
        } else {
            McpSecretAction::Leave
        });
    }
    if !plan.same_target {
        if !plan.has_new_secrets && existing.is_some() {
            // Keep existing secrets bound to their earlier destination so reads withhold them.
            return Ok(McpSecretAction::Leave);
        }
        let mut values = BTreeMap::new();
        for (key, maybe_val) in edited {
            let Some(val) = maybe_val else {
                let message = if existing.is_some() {
                    format!("destination changed; enter a new value for `{key}` or remove it")
                } else {
                    format!("enter a value for `{key}`")
                };
                let code = if existing.is_some() {
                    "mcp_destination_changed"
                } else {
                    "invalid_secret"
                };
                return Err(Error::setup(code, message));
            };
            values.insert(key.clone(), val.clone());
        }
        let dest = next_dest.ok_or_else(|| {
            Error::setup(
                "mcp_target_unresolved",
                "resolve the MCP target before saving credentials",
            )
        })?;
        return Ok(McpSecretAction::Write(SavedMcpSecrets {
            destination: dest.to_owned(),
            values,
        }));
    }
    let Some(saved) = existing else {
        return Err(Error::setup(
            "invalid_secret",
            "stored MCP credentials are missing; re-enter values",
        ));
    };
    let mut values = BTreeMap::new();
    for (key, maybe_val) in edited {
        let val = if let Some(v) = maybe_val {
            v.clone()
        } else {
            let found = if plan.is_remote {
                lookup_header_value(&saved.values, key)
            } else {
                saved.values.get(key).cloned()
            };
            found.ok_or_else(|| {
                Error::setup(
                    "invalid_secret",
                    format!("no stored value found for `{key}`; enter a value"),
                )
            })?
        };
        values.insert(key.clone(), val);
    }
    if values == saved.values {
        Ok(McpSecretAction::Leave)
    } else {
        Ok(McpSecretAction::Write(SavedMcpSecrets {
            destination: saved.destination.clone(),
            values,
        }))
    }
}

/// Handle targeting one exact saved outbound MCP server by namespace name.
#[derive(Clone, Debug)]
pub struct McpServer {
    store: KeyStore,
    name: String,
}

impl McpServer {
    /// Returns the exact case-sensitive namespace name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns masked status using the current process environment.
    ///
    /// # Errors
    /// Returns an error if settings cannot be read or the server no longer exists.
    pub fn status(&self) -> Result<McpServerStatus, Error> {
        self.status_with(&McpEnv::from_process())
    }

    /// Returns masked status using `env` for target resolution.
    ///
    /// # Errors
    /// Returns an error if settings cannot be read or the server no longer exists.
    pub fn status_with(&self, env: &McpEnv<'_>) -> Result<McpServerStatus, Error> {
        let cfg = self.store.load_config()?;
        let Some(spec) = cfg.mcp_servers.get(&self.name) else {
            return Err(Error::setup(
                "unknown_mcp_server",
                "selected MCP server no longer exists",
            ));
        };
        Ok(self.store.mcp_status_inner(&self.name, spec, env))
    }

    /// Toggles only the enabled flag without reading or modifying stored credentials.
    ///
    /// # Errors
    /// Returns an error if settings cannot be read, the server no longer exists,
    /// or saving fails.
    pub fn set_enabled(&self, enabled: bool) -> Result<StorageKind, Error> {
        let _guard = self.store.lock_writes()?;
        let mut cfg = self.store.load_config()?;
        let Some(spec) = cfg.mcp_servers.get_mut(&self.name) else {
            return Err(Error::setup(
                "unknown_mcp_server",
                "selected MCP server no longer exists",
            ));
        };
        spec.enabled = enabled;
        Ok(self.store.save_config(&cfg)?.unwrap_or(self.store.kind))
    }

    /// Updates this server's definition and optional credential edits using the
    /// current process environment.
    ///
    /// # Errors
    /// Returns an error if the server no longer exists, validation fails, a new
    /// secret lacks a resolved destination, or storage fails.
    pub fn update(&self, input: &McpServerInput) -> Result<SavedMcpServer, Error> {
        self.update_with(input, &McpEnv::from_process())
    }

    /// Updates this server's definition and optional credential edits using `env`.
    ///
    /// # Errors
    /// Returns an error if the server no longer exists, validation fails, a new
    /// secret lacks a resolved destination, or storage fails.
    pub fn update_with(
        &self,
        input: &McpServerInput,
        env: &McpEnv<'_>,
    ) -> Result<SavedMcpServer, Error> {
        let _guard = self.store.lock_writes()?;
        self.store.save_mcp_locked(&self.name, input, false, env)
    }

    /// Resolves this server for execution using the current process environment.
    /// Returns `Ok(None)` when disabled without reading its secret account.
    ///
    /// # Errors
    /// Returns an error if the server no longer exists, settings or credentials
    /// cannot be read, or resolution fails.
    pub fn resolve(&self) -> Result<Option<ResolvedMcpServer>, Error> {
        self.resolve_with(&McpEnv::from_process())
    }

    /// Resolves this server using `env`, returning `Ok(None)` when disabled
    /// without reading its secret account.
    ///
    /// # Errors
    /// Returns an error if the server no longer exists, settings or credentials
    /// cannot be read, or resolution fails.
    pub fn resolve_with(&self, env: &McpEnv<'_>) -> Result<Option<ResolvedMcpServer>, Error> {
        let cfg = self.store.load_config()?;
        let Some(spec) = cfg.mcp_servers.get(&self.name) else {
            return Err(Error::setup(
                "unknown_mcp_server",
                "selected MCP server no longer exists",
            ));
        };
        if !spec.enabled {
            return Ok(None);
        }
        self.store
            .resolve_mcp_entry(&self.name, spec, env)
            .map(Some)
    }

    /// Deletes this server's stored credentials before removing its definition.
    ///
    /// # Errors
    /// Returns an error if the server no longer exists or storage removal fails.
    pub fn remove(&self) -> Result<bool, Error> {
        let _guard = self.store.lock_writes()?;
        let mut cfg = self.store.load_config()?;
        if !cfg.mcp_servers.contains_key(&self.name) {
            return Err(Error::setup(
                "unknown_mcp_server",
                "selected MCP server no longer exists",
            ));
        }
        let _ = self.store.delete(&mcp_secret_account(&self.name))?;
        cfg.mcp_servers.remove(&self.name);
        if let Err(err) = self.store.save_config(&cfg) {
            let detail = if reason_is(&err, WRITE_OUTCOME_UNCERTAIN) {
                "MCP credential removal completed; definition cleanup was uncertain, reload before retrying"
            } else {
                "MCP credential removal completed; definition remains for retry"
            };
            return Err(err.with_detail(detail));
        }
        Ok(true)
    }
}

fn hub_token(cfg: &StoredConfig, entry: &ProviderEntry, secret: &str) -> Result<Vec<u8>, Error> {
    let root = parse_asset_root(&saved_url(cfg, entry, false))?;
    encode_token(root.url(), secret)
}

fn validated_root(entry: &ProviderEntry, raw: &str) -> Result<String, Error> {
    if entry.kind == ProviderKind::Asset {
        parse_asset_root(raw).map(String::from)
    } else {
        validate_http_base(raw).map(String::from)
    }
}

/// Handle to a specific built-in provider or custom endpoint account.
///
/// Remembers whether the selected account is built in or custom so later
/// operations never re-run an ambiguous name lookup when a legacy custom
/// endpoint shares a built-in name or alias.
#[derive(Clone, Debug)]
pub struct Provider {
    store: KeyStore,
    entry: ProviderEntry,
    is_custom: bool,
}

impl Provider {
    /// Returns the selected account's catalog or custom entry metadata.
    #[must_use]
    pub const fn entry(&self) -> &ProviderEntry {
        &self.entry
    }

    /// Returns whether this handle refers to a user-added custom endpoint.
    #[must_use]
    pub const fn is_custom(&self) -> bool {
        self.is_custom
    }

    fn ensure_present(&self, cfg: &StoredConfig) -> Result<(), Error> {
        if !self.is_custom {
            return Ok(());
        }
        if cfg
            .custom
            .iter()
            .any(|item| item.id == self.entry.id && item.key_env() == self.entry.key_env)
        {
            Ok(())
        } else {
            Err(Error::setup(
                "unknown_provider",
                "selected custom endpoint no longer exists",
            ))
        }
    }

    /// Resolves a single provider's validated address, optional credential, and
    /// source using the environment first, then saved settings.
    ///
    /// # Errors
    /// Returns an error for unreadable settings, an obsolete custom handle, an
    /// invalid address, or an invalid credential.
    pub fn resolve(&self) -> Result<ServiceEndpoint, Error> {
        self.store.resolver().resolve_provider(self)
    }

    /// Resolves this model provider for discovery, returning `Ok(None)` when
    /// it has neither a key nor an explicit loopback address.
    ///
    /// # Errors
    /// Returns an error for non-model providers, obsolete custom handles,
    /// unreadable settings, invalid addresses, or invalid credentials.
    pub fn model_endpoint(&self) -> Result<Option<Endpoint>, Error> {
        self.store.resolver().model_endpoint(self)
    }

    /// Returns a masked status row for this exact account.
    ///
    /// # Errors
    /// Returns an error if settings are unreadable, the custom endpoint no
    /// longer exists, or the stored credential cannot be read.
    pub fn status(&self) -> Result<CredentialStatus, Error> {
        let cfg = self.store.load_config()?;
        self.ensure_present(&cfg)?;
        self.store
            .status_with_cfg(&self.entry, self.is_custom, &cfg, &non_empty_env)
    }

    /// Saves a credential for this exact account and returns the backend that
    /// accepted it.
    ///
    /// # Errors
    /// Returns an error if the custom endpoint no longer exists, the key is
    /// invalid, or storage fails.
    pub fn set_key(&self, raw_secret: &str) -> Result<StorageKind, Error> {
        let _guard = self.store.lock_writes()?;
        self.set_key_locked(raw_secret)
    }

    fn set_key_locked(&self, raw_secret: &str) -> Result<StorageKind, Error> {
        let secret = validate_secret(raw_secret)?;
        if self.entry.kind == ProviderKind::Asset {
            let cfg = self.store.load_config()?;
            return self
                .store
                .write(&self.entry.key_env, &hub_token(&cfg, &self.entry, secret)?);
        }
        if self.is_custom {
            let cfg = self.store.load_config()?;
            self.ensure_present(&cfg)?;
        }
        self.store.write(&self.entry.key_env, secret.as_bytes())
    }

    /// Saves a key and its destination under one write lock. Returns the
    /// settings backend first, then the key backend. A blank URL follows
    /// [`Self::set_base_url`]; clearing the last setting returns `None`.
    ///
    /// # Errors
    /// Invalid input or an obsolete handle leaves storage untouched. Changing
    /// destinations removes the previous unbound key before saving settings,
    /// so a storage failure can leave the account without a key. On
    /// `endpoint_saved_key_failed`, retry [`Self::set_key`] for the saved
    /// destination. On `write_outcome_uncertain`, reload before retrying.
    pub fn set_key_and_base_url(
        &self,
        raw_secret: &str,
        raw_url: &str,
    ) -> Result<(Option<StorageKind>, StorageKind), Error> {
        let _guard = self.store.lock_writes()?;
        let secret = validate_secret(raw_secret)?;
        let (cfg, changed) = self.edited_base_url(Some(raw_url))?;
        self.store
            .save_endpoint_and_key(&cfg, &self.entry, secret, changed)
    }

    /// Updates this exact account's base URL override (for built-ins) or
    /// saved endpoint URL (for custom endpoints). `None` or a blank URL clears
    /// a built-in override and leaves a custom endpoint unchanged.
    ///
    /// # Errors
    /// Returns an error if the custom endpoint no longer exists, the URL is
    /// invalid, or storage fails.
    pub fn set_base_url(&self, raw_url: Option<&str>) -> Result<Option<StorageKind>, Error> {
        let _guard = self.store.lock_writes()?;
        self.set_base_url_locked(raw_url)
    }

    fn set_base_url_locked(&self, raw_url: Option<&str>) -> Result<Option<StorageKind>, Error> {
        let (cfg, _) = self.edited_base_url(raw_url)?;
        self.store.save_config(&cfg)
    }

    fn edited_base_url(&self, raw_url: Option<&str>) -> Result<(StoredConfig, bool), Error> {
        let url = raw_url
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|url| validated_root(&self.entry, url))
            .transpose()?;
        let mut cfg = self.store.load_config()?;
        self.ensure_present(&cfg)?;
        let before = saved_url(&cfg, &self.entry, self.is_custom);
        if self.is_custom {
            if let Some(url) = url
                && let Some(endpoint) = cfg
                    .custom
                    .iter_mut()
                    .find(|item| item.id == self.entry.id && item.key_env() == self.entry.key_env)
            {
                endpoint.base_url = url;
            }
        } else if let Some(url) = url {
            cfg.urls.insert(self.entry.id.clone(), url);
        } else {
            cfg.urls.remove(&self.entry.id);
        }
        let changed = before != saved_url(&cfg, &self.entry, self.is_custom);
        Ok((cfg, changed))
    }

    /// Removes only this exact account's stored credential. Built-in URL
    /// overrides and custom endpoint definitions stay intact.
    ///
    /// # Errors
    /// Returns an error if the custom endpoint no longer exists or removal
    /// fails.
    pub fn clear_key(&self) -> Result<bool, Error> {
        let _guard = self.store.lock_writes()?;
        if self.is_custom {
            let cfg = self.store.load_config()?;
            self.ensure_present(&cfg)?;
        }
        self.store.delete(&self.entry.key_env)
    }

    /// Deletes a custom endpoint's stored credential and definition. Rejects
    /// built-in providers and obsolete handles.
    ///
    /// # Errors
    /// Returns an error for built-in providers, obsolete handles, or storage
    /// failures.
    pub fn remove_custom_endpoint(&self) -> Result<bool, Error> {
        if !self.is_custom {
            return Err(Error::setup(
                "invalid_provider",
                "only custom endpoints can be removed; use clear_key for built-in providers",
            ));
        }
        let _guard = self.store.lock_writes()?;
        let mut cfg = self.store.load_config()?;
        self.ensure_present(&cfg)?;
        let _ = self.store.delete(&self.entry.key_env)?;
        cfg.custom
            .retain(|item| !(item.id == self.entry.id && item.key_env() == self.entry.key_env));
        if let Err(err) = self.store.save_config(&cfg) {
            let detail = if reason_is(&err, WRITE_OUTCOME_UNCERTAIN) {
                "key removal completed; custom endpoint cleanup was uncertain, reload before retrying"
            } else {
                "key removal completed; custom endpoint definition remains for retry"
            };
            return Err(err.with_detail(detail));
        }
        Ok(true)
    }
}

fn record_model_error(
    out: &mut ResolvedSecrets,
    entry: &ProviderEntry,
    is_custom: bool,
    error: Error,
) {
    out.invalid_endpoint_urls.push(entry.id.clone());
    out.provider_errors.insert(entry.id.clone(), error.clone());
    if !is_custom && entry.id == "openai" && entry.key_env == "OPENAI_API_KEY" {
        let sibling = Dialect::OpenAiResponses.as_str().to_owned();
        out.invalid_endpoint_urls.push(sibling.clone());
        out.provider_errors.insert(sibling, error);
    }
}

fn saved_url(cfg: &StoredConfig, entry: &ProviderEntry, is_custom: bool) -> String {
    let saved = if is_custom {
        cfg.custom
            .iter()
            .find(|c| c.id == entry.id && c.key_env() == entry.key_env)
            .map(|c| &c.base_url)
    } else {
        cfg.urls.get(&entry.id)
    };
    saved.unwrap_or(&entry.base_url).clone()
}

fn model_name(raw: &str) -> Result<Option<&str>, Error> {
    let slug = raw.trim();
    if slug.chars().any(char::is_control) {
        return Err(Error::setup(
            "invalid_role",
            "model slug must not contain control characters",
        ));
    }
    Ok((!slug.is_empty()).then_some(slug))
}

/// Returns a masked preview. Short keys are hidden completely; longer
/// keys show three leading and four trailing characters.
#[must_use]
pub fn secret_hint(value: Option<&str>) -> Option<String> {
    let text = value.filter(|s| !s.is_empty())?;
    let count = text.chars().count();
    if count <= 10 {
        return Some("••••".to_owned());
    }
    let prefix: String = text.chars().take(3).collect();
    let suffix: String = text.chars().skip(count - 4).collect();
    Some(format!("{prefix}…{suffix}"))
}

/// Trims surrounding spaces, tabs and line endings from a provider key.
///
/// # Errors
/// Rejects empty keys, control characters and keys longer than 2,048 characters.
pub fn validate_secret(raw: &str) -> Result<&str, Error> {
    let key = raw.trim_matches(['\r', '\n', ' ', '\t']);
    if key.is_empty() {
        return Err(Error::setup("invalid_secret", "API key must not be empty"));
    }
    if key.chars().count() > 2048 {
        return Err(Error::setup(
            "invalid_secret",
            "API key exceeds 2048 characters",
        ));
    }
    if key.chars().any(char::is_control) {
        return Err(Error::setup(
            "invalid_secret",
            "API key must not contain control characters",
        ));
    }
    Ok(key)
}

fn non_empty_env(name: &str) -> Option<String> {
    env::var(name).ok().filter(|value| !value.is_empty())
}

fn default_runvil_dir() -> PathBuf {
    #[cfg(windows)]
    if let Some(profile) = env::var_os("USERPROFILE").filter(|s| !s.is_empty()) {
        return PathBuf::from(profile).join(".runvil");
    }
    if let Some(home) = env::var_os("HOME").filter(|s| !s.is_empty()) {
        return PathBuf::from(home).join(".runvil");
    }
    env::temp_dir().join("runvil-credentials")
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;
    use std::sync::Arc;

    use host_providers::Dialect;
    use runvil_types::Error;

    use super::{CONFIG_ACCOUNT, KeyStore, Memory, WINCRED_BLOB_CAP, secret_hint, validate_secret};
    use crate::endpoints::{CustomEndpoint, StoredConfig};
    use crate::vault::Vault;
    use crate::{CredentialSource, KeyBackend, ProviderEntry, StorageKind, find_provider};

    #[test]
    fn hints_and_validation_do_not_reveal_the_secret() {
        assert_eq!(secret_hint(None), None);
        assert_eq!(secret_hint(Some("")), None);
        assert_eq!(secret_hint(Some("1234567890")).as_deref(), Some("••••"));
        assert_eq!(
            secret_hint(Some("éçø123456789")).as_deref(),
            Some("éçø…6789")
        );
        assert_eq!(validate_secret("\t example \r\n").unwrap(), "example");
        assert!(validate_secret(&"x".repeat(2048)).is_ok());
        assert!(validate_secret(&"x".repeat(2049)).is_err());
        for value in [" \n", "private\ninput", "private\0input"] {
            let error = validate_secret(value).unwrap_err();
            assert!(!format!("{error:?} {error}").contains("private"));
        }
    }

    #[test]
    fn hub_status_masks_the_selected_token_and_rejects_url_secrets() -> Result<(), Error> {
        let store = KeyStore::in_memory();
        store.set("hf", "hf_saved_1234")?;
        let entry = find_provider("hf")?;
        let cfg = store.load_config()?;
        let saved = store.status_with_cfg(entry, false, &cfg, &|_| None)?;
        assert_eq!(saved.hint.as_deref(), Some("hf_…1234"));
        assert_eq!(saved.category, "tools");
        assert!(!saved.saved_for_other_url);
        let withheld = store.status_with_cfg(entry, false, &cfg, &|name| {
            (name == "HF_ENDPOINT").then(|| "https://other.test".into())
        })?;
        assert!(withheld.saved_for_other_url);
        assert!(withheld.hint.is_none());
        assert_eq!(withheld.source, CredentialSource::Unset);
        let env = store.status_with_cfg(entry, false, &cfg, &|name| {
            (name == "HF_TOKEN").then(|| "hf_env_secret_5432".into())
        })?;
        assert_eq!(env.source, CredentialSource::Env);
        assert_eq!(env.hint.as_deref(), Some("hf_…5432"));
        let bad = store.status_with_cfg(entry, false, &cfg, &|name| {
            (name == "HF_ENDPOINT").then(|| "https://hub.test/?token=secret".into())
        })?;
        assert!(bad.effective_base_url.is_empty());
        assert_eq!(bad.source, CredentialSource::Unset);
        let rows = serde_json::to_string(&[saved, env, bad]).unwrap();
        assert!(!rows.contains("secret"));
        assert!(!rows.contains("hf_saved"));
        Ok(())
    }

    #[test]
    fn status_masks_the_active_key_and_tracks_its_source() -> Result<(), Error> {
        let store = KeyStore::in_memory();
        let entry = find_provider("google")?;
        let cfg = store.load_config()?;
        let empty = store.status_with_cfg(entry, false, &cfg, &|_| None)?;
        assert_eq!(empty.source, CredentialSource::Unset);
        assert_eq!(empty.hint, None);

        store.set("google", "abc-private-key-1234")?;
        let saved = store.status_with_cfg(entry, false, &cfg, &|_| None)?;
        assert_eq!(saved.source, CredentialSource::Memory);
        assert_eq!(saved.hint.as_deref(), Some("abc…1234"));
        let active = store.status_with_cfg(entry, false, &cfg, &|name| match name {
            "GEMINI_API_KEY" => Some("env-private-key-4321".into()),
            "GEMINI_BASE_URL" => Some("https://env.test/v1".into()),
            _ => None,
        })?;
        assert_eq!(active.source, CredentialSource::Env);
        assert_eq!(active.effective_base_url, "https://env.test/v1");
        assert_eq!(active.hint.as_deref(), Some("env…4321"));
        let rows = serde_json::to_string(&[saved, active]).unwrap();
        assert!(!rows.contains("private-key"));
        Ok(())
    }

    #[test]
    fn rejected_edits_keep_the_previous_settings() -> Result<(), Error> {
        let store = KeyStore::in_memory();
        store.set_default_model(Some("nested/model/name"))?;
        let before = store.default_model()?;
        let err = store
            .set_default_model(Some(&"x".repeat(256 * 1024)))
            .unwrap_err();
        assert_eq!(
            err.facts[&runvil_types::ErrorFact::Reason],
            "edit_too_large"
        );
        assert!(err.message.contains("reduce the edit"));
        assert!(store.set_default_model(Some("bad\nmodel")).is_err());
        assert_eq!(store.default_model()?, before);
        let old = store
            .upsert_custom_endpoint(
                "lab",
                "Lab",
                "https://old.test",
                Dialect::OpenAi,
                Some("key"),
            )?
            .entry;
        assert!(
            store
                .upsert_custom_endpoint(
                    "lab",
                    "Lab",
                    "https://new.test",
                    Dialect::OpenAi,
                    Some("invalid\nkey"),
                )
                .is_err()
        );
        assert_eq!(store.lookup_provider("lab")?.0, old);
        let err = store
            .upsert_custom_endpoint(
                "lab",
                &"x".repeat(256 * 1024),
                "https://new.test",
                Dialect::OpenAi,
                Some("replacement"),
            )
            .unwrap_err();
        assert_eq!(
            err.facts[&runvil_types::ErrorFact::Reason],
            "edit_too_large"
        );
        assert_eq!(store.lookup_provider("lab")?.0, old);
        assert_eq!(
            store.primary.get_bytes(&old.key_env)?.as_deref(),
            Some(b"key".as_slice())
        );
        store.set_base_url("lab", Some("https://new.test"))?;
        let status = store.status_with_cfg(&old, true, &store.load_config()?, &|_| None)?;
        assert_eq!(status.effective_base_url, "https://new.test");
        assert!(status.is_custom);
        assert!(store.remove("lab")?);
        store.set_default_model(None)?;
        assert!(store.primary.get_bytes(CONFIG_ACCOUNT)?.is_none());
        Ok(())
    }

    #[test]
    fn conflicting_endpoint_names_cannot_replace_another_key() -> Result<(), Error> {
        let store = KeyStore::in_memory();
        let add = |id, key| {
            store.upsert_custom_endpoint(id, "", "https://lab.test", Dialect::OpenAi, key)
        };
        let entry = add("lab-box", Some("original"))?.entry;
        assert!(add("lab_box", Some("replacement")).is_err());
        assert!(add("runvil_custom_lab_box_api_key", None).is_err());
        assert_eq!(store.lookup_provider(&entry.key_env)?.0, entry);
        assert_eq!(store.load_config()?.custom.len(), 1);
        let resolved = store.resolve()?;
        let lab = resolved
            .endpoints
            .iter()
            .find(|item| item.id() == entry.id)
            .unwrap();
        assert_eq!(lab.key().unwrap().expose_secret(), "original");
        add("lab-box", Some("updated"))?;
        add("runvil_custom_other_api_key", None)?;
        assert!(add("other", None).is_err());
        Ok(())
    }

    fn store_with_reserved_id(id: &str) -> Result<(KeyStore, ProviderEntry), Error> {
        let store = KeyStore::in_memory();
        let custom = CustomEndpoint {
            id: id.into(),
            display_name: "Lab".into(),
            base_url: "https://lab.test/v1".into(),
            dialect: Dialect::Anthropic,
        };
        let entry = custom.to_provider_entry();
        // Load a saved account whose ID is now reserved by the catalog.
        store.save_config(&StoredConfig {
            custom: vec![custom],
            ..StoredConfig::default()
        })?;
        store.set(&entry.key_env, "custom-test-only")?;
        Ok((store, entry))
    }

    #[test]
    fn stored_custom_routes_keep_their_defaults_for_builtin_ids_and_aliases() -> Result<(), Error> {
        for id in ["openai", "google"] {
            let (store, entry) = store_with_reserved_id(id)?;
            let routes = store.resolver().endpoints()?;
            assert_eq!(routes.len(), 1);
            let route = &routes[0];
            assert_eq!(route.base_url().url(), entry.base_url);
            assert_eq!(route.dialect(), Dialect::Anthropic);
            assert_eq!(route.provider().name, id);
            assert_eq!(route.provider().key_env, entry.key_env);
            assert_eq!(route.key().unwrap().expose_secret(), "custom-test-only");
            let run = store.resolve()?;
            assert!(run.endpoints.contains(route));
            let builtin = find_provider(id)?;
            let status = store.status_with_cfg(builtin, false, &store.load_config()?, &|_| None)?;
            assert_eq!(status.effective_base_url, builtin.base_url);
        }
        Ok(())
    }

    #[test]
    fn saved_builtin_url_stays_with_the_builtin_during_a_name_collision() -> Result<(), Error> {
        let (store, entry) = store_with_reserved_id("openai")?;
        store.set_base_url("openai", Some("https://proxy.test"))?;
        store.set("openai", "builtin-test-only")?;
        let routes = store.resolver().with_environment(|_| None).endpoints()?;
        assert_eq!(routes.len(), 3);
        assert_eq!(routes[0].base_url().url(), "https://proxy.test");
        assert_eq!(routes[0].dialect(), Dialect::OpenAi);
        assert_eq!(
            routes[0].key().unwrap().expose_secret(),
            "builtin-test-only"
        );
        assert_eq!(routes[1].id(), "openai-responses");
        assert_eq!(routes[1].dialect(), Dialect::OpenAiResponses);
        assert_eq!(routes[1].key(), routes[0].key());
        assert_eq!(routes[1].base_url(), routes[0].base_url());
        assert_eq!(routes[2].base_url().url(), entry.base_url);
        assert_eq!(routes[2].dialect(), Dialect::Anthropic);
        assert_eq!(routes[2].key().unwrap().expose_secret(), "custom-test-only");
        let status = store.status_with_cfg(&entry, true, &store.load_config()?, &|_| None)?;
        assert_eq!(status.effective_base_url, entry.base_url);
        store.remove(&entry.key_env)?;
        assert_eq!(
            store.resolver().with_environment(|_| None).endpoints()?,
            &routes[..2]
        );
        store.remove("openai")?;
        assert!(
            store
                .resolver()
                .with_environment(|_| None)
                .endpoints()?
                .is_empty()
        );
        Ok(())
    }

    #[test]
    fn provider_handle_preserves_selected_account_across_alias_collisions() -> Result<(), Error> {
        for id in ["openai", "google"] {
            let (store, entry) = store_with_reserved_id(id)?;
            store.set(id, "builtin-test-only")?;
            let builtin = store.provider(id)?;
            let custom = store.provider(&entry.key_env)?;
            assert!(!builtin.is_custom());
            assert!(custom.is_custom());
            assert!(builtin.remove_custom_endpoint().is_err());

            let status = custom.status()?;
            assert!(status.is_custom);
            assert!(status.explicit_url);
            assert_eq!(status.kind, crate::ProviderKind::Model);
            assert_eq!(status.effective_base_url, entry.base_url);

            custom.set_base_url(Some("https://edited.test/v1"))?;
            assert_eq!(
                custom.status()?.effective_base_url,
                "https://edited.test/v1"
            );
            assert_eq!(
                store
                    .resolver()
                    .with_environment(|_| None)
                    .model_endpoint(&custom)?
                    .unwrap()
                    .base_url()
                    .url(),
                "https://edited.test/v1"
            );
            assert_eq!(
                builtin.status()?.effective_base_url,
                find_provider(id)?.base_url
            );

            custom.set_key("custom-updated")?;
            assert_eq!(
                store.resolve_entry(&entry)?.map(|(k, _)| k),
                Some("custom-updated".into())
            );
            assert_eq!(
                store.resolve_entry(find_provider(id)?)?.map(|(k, _)| k),
                Some("builtin-test-only".into())
            );

            // Clearing the key leaves the custom definition intact.
            assert!(custom.clear_key()?);
            assert!(store.resolve_entry(&entry)?.is_none());
            assert_eq!(
                custom.status()?.effective_base_url,
                "https://edited.test/v1"
            );
            assert_eq!(
                store.resolve_entry(find_provider(id)?)?.map(|(k, _)| k),
                Some("builtin-test-only".into())
            );

            custom.set_key_and_base_url("paired-custom", "https://paired.test")?;
            let saved = store
                .resolver()
                .with_environment(|_| None)
                .resolve_provider(&custom)?;
            assert_eq!(saved.base_url.url(), "https://paired.test");
            assert_eq!(saved.key.unwrap().expose_secret(), "paired-custom");

            // Removing the custom endpoint invalidates stale handles without touching built-ins.
            assert!(custom.remove_custom_endpoint()?);
            assert!(custom.status().is_err());
            assert!(custom.clear_key().is_err());
            assert!(custom.set_key("should-fail").is_err());
            assert!(
                custom
                    .set_key_and_base_url("should-fail", "https://stale.test")
                    .is_err()
            );
            assert!(custom.remove_custom_endpoint().is_err());
            assert_eq!(
                store.resolve_entry(find_provider(id)?)?.map(|(k, _)| k),
                Some("builtin-test-only".into())
            );
        }

        // Changing display metadata on a copy never changes built-in identity.
        let store = KeyStore::in_memory();
        store.set_base_url("gemini", Some("https://override.test/v1beta"))?;
        let mut renamed = find_provider("gemini")?.clone();
        renamed.display_name = "Renamed Gemini".into();
        assert!(renamed.is_builtin());
        assert_eq!(
            store.effective_base_url(&renamed)?,
            "https://override.test/v1beta"
        );
        Ok(())
    }

    #[test]
    fn responses_custom_endpoint_keeps_its_own_protocol_and_credential() -> Result<(), Error> {
        let store = KeyStore::in_memory();
        store.upsert_custom_endpoint(
            "lab",
            "Lab",
            "https://example.test",
            Dialect::OpenAiResponses,
            Some("custom-test-only"),
        )?;
        let endpoints = store.resolver().with_environment(|_| None).endpoints()?;
        assert_eq!(endpoints.len(), 1);
        assert_eq!(endpoints[0].dialect(), Dialect::OpenAiResponses);
        assert_eq!(endpoints[0].id(), "lab");
        assert_eq!(
            endpoints[0].key().unwrap().expose_secret(),
            "custom-test-only"
        );
        let (collision, _) = store_with_reserved_id("openai-responses")?;
        assert!(
            collision
                .resolver()
                .with_environment(|_| None)
                .resolve()
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn only_a_present_fallback_value_can_replace_a_read_error() -> Result<(), Error> {
        let dir = tempfile::Builder::new()
            .prefix(&format!("read_fallback-{}-0", std::process::id()))
            .rand_bytes(0)
            .tempdir()
            .expect("isolated fallback directory");
        let blocked = dir.path().join("blocked");
        std::fs::create_dir_all(blocked.join("credentials.vault.toml"))
            .expect("block the primary vault file");
        let vault = Arc::new(Vault::new(dir.path().join("fallback")));
        let store = KeyStore {
            primary: Arc::new(Vault::new(blocked)),
            kind: StorageKind::EncryptedVault,
            fallback: Some(Arc::clone(&vault)),
            write_lock: Arc::default(),
            lock_dir: None,
        };
        assert!(store.read("account").is_err());
        vault.set_bytes("account", b"test")?;
        assert_eq!(
            store.read("account")?,
            Some((b"test".to_vec(), CredentialSource::Vault))
        );
        Ok(())
    }

    #[test]
    fn deletion_attempts_both_stores_and_reports_partial_failure() -> Result<(), Error> {
        let dir = tempfile::Builder::new()
            .prefix(&format!("delete_both-{}-0", std::process::id()))
            .rand_bytes(0)
            .tempdir()
            .expect("isolated deletion test directory");
        let primary = Arc::new(Vault::new(dir.path().join("primary")));
        let fallback = Arc::new(Vault::new(dir.path().join("fallback")));
        let store = KeyStore {
            primary: primary.clone(),
            kind: StorageKind::WindowsCredentialManager,
            fallback: Some(Arc::clone(&fallback)),
            write_lock: Arc::default(),
            lock_dir: None,
        };
        let account = "GEMINI_API_KEY";
        let primary_file = dir.path().join("primary/credentials.vault.toml");
        let fallback_file = dir.path().join("fallback/credentials.vault.toml");

        primary.set_bytes(account, b"primary-test-key")?;
        fallback.set_bytes(account, b"fallback-test-key")?;
        assert!(store.remove("google")?);
        assert!(primary.get_bytes(account)?.is_none());
        assert!(fallback.get_bytes(account)?.is_none());
        assert!(!store.remove("google")?);

        fallback.set_bytes(account, b"fallback-test-key")?;
        std::fs::write(&primary_file, "[private-primary").expect("damage primary");
        let err = store.remove("google").unwrap_err();
        assert!(err.message.contains("retry keyring removal"));
        assert!(!format!("{err} {err:?}").contains("private-primary"));
        assert!(fallback.get_bytes(account)?.is_none());
        assert!(store.remove("google").is_err());

        std::fs::write(&primary_file, "").expect("reset primary");
        primary.set_bytes(account, b"primary-test-key")?;
        std::fs::write(fallback_file, "[private-fallback").expect("damage fallback");
        let err = store.remove("google").unwrap_err();
        assert!(err.message.contains("retry vault removal"));
        assert!(primary.get_bytes(account)?.is_none());

        std::fs::write(primary_file, "[private-primary").expect("damage primary again");
        let err = store.remove("google").unwrap_err();
        assert!(err.message.contains("both the keyring and vault"));
        assert!(!format!("{err} {err:?}").contains("private-"));
        Ok(())
    }

    #[test]
    fn only_oversized_config_uses_the_fallback() -> Result<(), Error> {
        let dir = tempfile::Builder::new()
            .prefix(&format!("config_fallback-{}-0", std::process::id()))
            .rand_bytes(0)
            .tempdir()
            .expect("isolated fallback directory");
        let vault = Arc::new(Vault::new(dir.path().to_owned()));
        let store = KeyStore {
            primary: Arc::new(Memory::default()),
            kind: StorageKind::WindowsCredentialManager,
            fallback: Some(Arc::clone(&vault)),
            write_lock: Arc::default(),
            lock_dir: None,
        };
        let mut blob = vec![1; WINCRED_BLOB_CAP];
        assert_eq!(store.write(CONFIG_ACCOUNT, &blob)?, store.kind);
        blob.push(2);
        assert_eq!(
            store.write(CONFIG_ACCOUNT, &blob)?,
            StorageKind::EncryptedVault
        );
        assert_eq!(StorageKind::EncryptedVault.label(), "Encrypted Vault");
        assert!(store.primary.get_bytes(CONFIG_ACCOUNT)?.is_none());
        assert_eq!(
            store.read(CONFIG_ACCOUNT)?,
            Some((blob, CredentialSource::Vault))
        );
        // An oversized settings record stays in the vault while the key lands in primary.
        let mut big = StoredConfig::default();
        let mut state = 0x1234_5678_9abc_def0_u64;
        for i in 0..120 {
            let mut label = String::with_capacity(64);
            for _ in 0..4 {
                state = state
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1);
                let _ = write!(label, "{state:016x}");
            }
            big.urls
                .insert(format!("ep-{i}"), format!("https://{label}.test/v1"));
        }
        assert!(super::encode_config(&big)?.len() > WINCRED_BLOB_CAP);
        store.save_config(&big)?;
        let saved = store.upsert_custom_endpoint(
            "lab",
            "Lab",
            "https://lab.test/v1",
            Dialect::OpenAi,
            Some("synthetic-key"),
        )?;
        assert_eq!(saved.settings_storage, StorageKind::EncryptedVault);
        assert_eq!(
            saved.key_storage,
            Some(StorageKind::WindowsCredentialManager)
        );
        assert_eq!(
            store
                .provider("lab")?
                .set_key_and_base_url("replacement", "https://new.test")?,
            (
                Some(StorageKind::EncryptedVault),
                StorageKind::WindowsCredentialManager
            )
        );
        store.write(CONFIG_ACCOUNT, b"small")?;
        assert_eq!(vault.get_bytes(CONFIG_ACCOUNT)?, None);
        Ok(())
    }

    #[test]
    fn write_cleanup_failure_marks_outcome_uncertain() -> Result<(), Error> {
        let dir = tempfile::Builder::new()
            .prefix(&format!("write_cleanup-{}-0", std::process::id()))
            .rand_bytes(0)
            .tempdir()
            .expect("isolated cleanup test directory");
        let primary = Arc::new(Vault::new(dir.path().join("primary")));
        let fallback = Arc::new(Vault::new(dir.path().join("fallback")));
        let store = KeyStore {
            primary: primary.clone(),
            kind: StorageKind::WindowsCredentialManager,
            fallback: Some(Arc::clone(&fallback)),
            write_lock: Arc::default(),
            lock_dir: None,
        };
        let account = "GEMINI_API_KEY";
        // Primary commit succeeds, fallback removal fails.
        std::fs::create_dir_all(dir.path().join("fallback")).expect("create fallback dir");
        std::fs::write(
            dir.path().join("fallback/credentials.vault.toml"),
            "[broken-fallback",
        )
        .expect("damage fallback");
        let err = store.write(account, b"new-key").unwrap_err();
        assert_eq!(
            err.facts[&runvil_types::ErrorFact::Reason],
            super::WRITE_OUTCOME_UNCERTAIN
        );
        assert!(err.message.contains("reload before retrying"));
        assert_eq!(
            primary.get_bytes(account)?.as_deref(),
            Some(b"new-key".as_slice())
        );

        // Vault commit succeeds (primary blocked), primary removal fails.
        let blocked = dir.path().join("blocked-primary");
        std::fs::create_dir_all(blocked.join("credentials.vault.toml")).expect("block primary");
        let store_fallback = KeyStore {
            primary: Arc::new(Vault::new(blocked)),
            kind: StorageKind::WindowsCredentialManager,
            fallback: Some(Arc::new(Vault::new(dir.path().join("ok-fallback")))),
            write_lock: Arc::default(),
            lock_dir: None,
        };
        let err = store_fallback.write(account, b"vault-key").unwrap_err();
        assert_eq!(
            err.facts[&runvil_types::ErrorFact::Reason],
            super::WRITE_OUTCOME_UNCERTAIN
        );
        assert!(err.message.contains("reload before retrying"));
        Ok(())
    }

    #[test]
    fn independent_vault_stores_serialize_concurrent_writes() -> Result<(), Error> {
        let dir = tempfile::Builder::new()
            .prefix(&format!("concurrent_vault-{}-0", std::process::id()))
            .rand_bytes(0)
            .tempdir()
            .expect("isolated vault directory");
        let path = dir.path().to_path_buf();
        let workers: Vec<_> = (0..6)
            .map(|idx| {
                let dir = path.clone();
                std::thread::spawn(move || {
                    let store = KeyStore::open_vault_only(dir);
                    let id = format!("ep-{idx}");
                    let url = format!("http://127.0.0.1:{}/v1", 9000 + idx);
                    store.upsert_custom_endpoint(&id, &id, &url, Dialect::OpenAi, None)?;
                    Ok::<_, Error>(())
                })
            })
            .collect();
        for handle in workers {
            handle.join().expect("worker panicked")?;
        }
        let reader = KeyStore::open_vault_only(path);
        let statuses = reader.list_status()?;
        for idx in 0..6 {
            let id = format!("ep-{idx}");
            assert!(
                statuses.iter().any(|row| row.id == id),
                "missing custom endpoint {id} after concurrent writes"
            );
        }
        Ok(())
    }
}
