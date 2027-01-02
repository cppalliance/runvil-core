//! Application installation and immutable workspace views.
use super::{
    AgentPromptFinder, Approved, DiscoveredPlugins, Host, ModelOptions, PluginOptions,
    PluginSearchConfig, PromptDiscovery, Redactor, RunRequest, Selection, SharedRuntime, Startup,
    broker, default_user_plugin_dir, discover_plugins, sys,
};
use runvil_harness::vfs::{Op, Policy, RealBackend, Verdict, VfsPath, VfsRef, Writability};
use runvil_host::keys::KeyStore;
use runvil_types::{
    BoxFuture, Error, ErrorCode, ErrorFact, SecretString, ToolDescriptor, ToolId, with_fact,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt, fs,
    num::NonZeroUsize,
    path::{Path, PathBuf},
    sync::Arc,
};

impl RunRequest {
    /// Run one Markdown file with the normal include search.
    #[must_use]
    pub fn file(path: impl Into<PathBuf>) -> Self {
        Self {
            prompt: Some(path.into()),
            ..Self::default()
        }
    }

    /// Run complete Markdown in memory. Includes cannot search the filesystem.
    #[must_use]
    pub fn source(markdown: impl Into<String>) -> Self {
        Self {
            origin: Origin::Source(markdown.into()),
            ..Self::file("inline.md")
        }
    }
}

/// Interpretation of the entry name, independent of the project workdir.
#[derive(Clone, Default, PartialEq)]
pub enum Origin {
    /// A standalone file with normal include search.
    #[default]
    File,
    /// A complete Markdown prompt with no implicit disk lookup.
    Source(String),
    /// Open a directory for one CLI invocation.
    Directory(PathBuf),
    /// An already opened collection, retained until this execution finishes.
    Workspace(Workspace),
}
impl fmt::Debug for Origin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::File => "File",
            Self::Source(_) => "Source",
            Self::Directory(_) => "Directory",
            Self::Workspace(_) => "Workspace",
        })
    }
}

#[derive(Default)]
pub(super) struct StartedState {
    pub(super) application: Option<Arc<Application>>,
    pub(super) continuation_error: Option<Error>,
    pub(super) startup: Option<Startup>,
    pub(super) requested_search_rps: Option<f64>,
}

pub(super) struct Application {
    pub(super) app_id: Arc<()>,
    pub(super) model: ModelOptions,
    pub(super) plugins: PluginOptions,
    pub(super) approved: Arc<Approved>,
    pub(super) host: Arc<Host>,
    servers: Vec<String>,
    mcp_secrets: Vec<SecretString>,
    mcp_base: Option<Value>,
    task_storage: Option<PathBuf>,
    pub(super) searched_dirs: Vec<PathBuf>,
    pub(super) live: bool,
    rag: super::rag::Settings,
}

fn compose_resources(
    mcp: Option<&Value>,
    rag: &super::rag::Settings,
    rag_hub: Option<&Value>,
    web_search: Option<&runvil_host::client::WebSearchResource>,
    offline: bool,
    prefetch: bool,
) -> Result<runvil_harness::harness::HostResources, Error> {
    let mut resources = runvil_harness::harness::HostResources::new();
    if !offline && let Some(mcp) = mcp.cloned() {
        resources.provide("runvil/mcp", move || Some(mcp.clone()))?;
    }
    rag.provide(&mut resources, offline, rag_hub, prefetch)?;
    if !offline && let Some(search) = web_search.cloned() {
        runvil_host::provide_web_search(&mut resources, move || Some(search.clone()))?;
    }
    Ok(resources)
}

impl Application {
    pub(super) fn check_plugins(&self, requested: &PluginOptions) -> Result<(), Error> {
        if *requested != PluginOptions::default() && *requested != self.plugins {
            return Err(Error::setup(
                "plugins",
                "use default plugin options or the exact options supplied at startup",
            ));
        }
        Ok(())
    }

    pub(super) fn add_secrets(&self, redactor: &mut Redactor) {
        self.model.add_secrets(redactor);
        for secret in &self.mcp_secrets {
            redactor.add_secret(secret.expose_secret());
        }
    }

    fn offline_resources(&self) -> Result<runvil_harness::harness::HostResources, Error> {
        // Reattach with an allowlist: live readers can expose credentials.
        let mut resources = runvil_harness::harness::HostResources::new();
        self.rag.provide(&mut resources, true, None, false)?;
        Ok(resources)
    }

    pub(super) fn execution_host(&self, offline: bool) -> Result<Arc<Host>, Error> {
        if offline && self.live {
            return Ok(Host::from_plugins(self.approved.set.clone())
                .with_resources(self.offline_resources()?)
                .build());
        }
        Ok(self.host.clone())
    }

    fn defaults(&self) -> BTreeMap<String, String> {
        super::precedence::resolve_role_bindings(&super::precedence::RoleLayers {
            host_default_model: self.model.model.as_deref(),
            stored_default_model: self.model.stored_default_model.as_deref(),
            ..super::precedence::RoleLayers::default()
        })
        .ok()
        .and_then(|b| {
            b.default_slug().map(|slug| {
                BTreeMap::from([(
                    String::from(runvil_types::ModelRole::DEFAULT),
                    slug.to_owned(),
                )])
            })
        })
        .unwrap_or_default()
    }
}

fn error(reason: impl Into<String>) -> Error {
    Error::setup("workspace", reason.into())
}

struct ConfiguredMcp {
    file_servers: serde_json::Map<String, Value>,
    resolved_servers: serde_json::Map<String, Value>,
    secrets: Vec<SecretString>,
}

// Only the launching application chooses the private store. A prompt, a
// workspace manifest or an imported server definition cannot redirect it.
fn task_directory() -> Result<Option<PathBuf>, Error> {
    let Some(dir) = std::env::var_os("RUNVIL_MCP_TASK_DIR").map(PathBuf::from) else {
        return Ok(None);
    };
    if !dir.is_absolute() || dir.to_str().is_none() {
        return Err(error("RUNVIL_MCP_TASK_DIR requires an absolute UTF-8 path"));
    }
    Ok(Some(dir))
}

fn protect_tasks(dir: &Path, root: &Path) -> Result<(), Error> {
    let invalid = || error("cannot resolve MCP task storage and workdir boundaries");
    let root = root.canonicalize().map_err(|_| invalid())?;
    let store = match dir.canonicalize() {
        Ok(path) => path,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => dir
            .parent()
            .ok_or_else(invalid)?
            .canonicalize()
            .map_err(|_| invalid())?
            .join(dir.file_name().ok_or_else(invalid)?),
        Err(_) => return Err(invalid()),
    };
    if store.starts_with(&root) || root.starts_with(&store) {
        return Err(error(
            "keep RUNVIL_MCP_TASK_DIR outside the workspace and workdir",
        ));
    }
    Ok(())
}

fn configured_servers(
    credentials: Option<&super::CredentialPolicy>,
) -> Result<ConfiguredMcp, Error> {
    #[derive(Deserialize)]
    struct Config {
        #[serde(rename = "mcpServers", deserialize_with = "unique_servers")]
        servers: serde_json::Map<String, Value>,
    }
    if let Some(path) = std::env::var_os("RUNVIL_MCP_CONFIG").map(PathBuf::from) {
        let bytes = fs::read(path).map_err(|_| error("cannot read application mcp.json"))?;
        let file_servers = serde_json::from_slice::<Config>(&bytes)
            .map(|c| c.servers)
            .map_err(|_| error("invalid mcp.json, expected a unique mcpServers object"))?;
        return Ok(ConfiguredMcp {
            file_servers,
            resolved_servers: serde_json::Map::default(),
            secrets: Vec::new(),
        });
    }
    let Some(policy) = credentials.filter(|policy| !policy.no_keyring) else {
        return Ok(ConfiguredMcp {
            file_servers: serde_json::Map::default(),
            resolved_servers: serde_json::Map::default(),
            secrets: Vec::new(),
        });
    };
    let store = match &policy.vault {
        Some(dir) => runvil_host::keys::KeyStore::open_vault_only(dir.clone()),
        None => runvil_host::keys::KeyStore::open_default(),
    };
    let resolved = store
        .resolve_mcp_servers()
        .map_err(|err| with_fact(err, ErrorFact::Reason, "credential_store"))?;
    let mut resolved_servers = serde_json::Map::new();
    let mut secrets = Vec::new();
    for entry in resolved {
        secrets.extend(entry.secret_values().into_iter().cloned());
        let json = entry.to_json();
        resolved_servers.insert(entry.name, json);
    }
    Ok(ConfiguredMcp {
        file_servers: serde_json::Map::default(),
        resolved_servers,
        secrets,
    })
}

fn unique_servers<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<serde_json::Map<String, Value>, D::Error> {
    struct Unique;
    impl<'de> serde::de::Visitor<'de> for Unique {
        type Value = serde_json::Map<String, Value>;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("unique MCP servers")
        }
        fn visit_map<M: serde::de::MapAccess<'de>>(
            self,
            mut map: M,
        ) -> Result<Self::Value, M::Error> {
            let mut result = serde_json::Map::new();
            while let Some((k, v)) = map.next_entry()? {
                if result.insert(k, v).is_some() {
                    return Err(serde::de::Error::custom("duplicate MCP server"));
                }
            }
            Ok(result)
        }
    }
    d.deserialize_map(Unique)
}

struct McpStartup {
    doc: Option<Value>,
    servers: Vec<String>,
    secrets: Vec<SecretString>,
    task_storage: Option<PathBuf>,
}

fn mcp_startup_doc(
    startup: Startup,
    credentials: Option<&super::CredentialPolicy>,
) -> Result<McpStartup, Error> {
    let mut mcp_doc = serde_json::Map::new();
    if startup == Startup::Continuation {
        mcp_doc.insert("deferred".into(), Value::Bool(true));
    }
    let configured = configured_servers(credentials)?;
    let mut servers = Vec::new();
    servers.extend(configured.file_servers.keys().cloned());
    servers.extend(configured.resolved_servers.keys().cloned());
    let task_storage = if servers.is_empty() {
        None
    } else {
        let dir = task_directory()?;
        if let Some(path) = &dir {
            mcp_doc.insert("taskDirectory".into(), json!(path));
        }
        dir
    };
    if !configured.file_servers.is_empty() {
        mcp_doc.insert("servers".into(), Value::Object(configured.file_servers));
    }
    if !configured.resolved_servers.is_empty() {
        mcp_doc.insert(
            "resolvedServers".into(),
            Value::Object(configured.resolved_servers),
        );
    }
    let doc = (!mcp_doc.is_empty()).then_some(Value::Object(mcp_doc));
    Ok(McpStartup {
        doc,
        servers,
        secrets: configured.secrets,
        task_storage,
    })
}

fn install(
    model: ModelOptions,
    plugins: PluginOptions,
    startup: Startup,
    credentials: Option<&super::CredentialPolicy>,
) -> Result<Application, Error> {
    let live = startup != Startup::Offline;
    let DiscoveredPlugins {
        files,
        load_builtins,
        searched_dirs,
        ..
    } = discover_plugins(&PluginSearchConfig {
        prompt_dir: None,
        cli_dirs: plugins.dirs.clone(),
        cli_files: plugins.files.clone(),
        user_dir: default_user_plugin_dir(),
        system_dir: sys::default_system_plugin_dir(),
        allow_user_dir: !plugins.no_default && !plugins.no_user,
        allow_system_dir: !plugins.no_default && !plugins.no_system,
        allow_builtins: !plugins.no_default,
    })?;
    let mut servers = Vec::new();
    let mut mcp_secrets = Vec::new();
    let mut mcp_base = None;
    let mut rag_hub = None;
    let mut web_search = None;
    let mut task_storage = None;
    if live {
        let mcp = mcp_startup_doc(startup, credentials)?;
        mcp_base = mcp.doc;
        servers = mcp.servers;
        mcp_secrets = mcp.secrets;
        task_storage = mcp.task_storage;
        if let Some((base_url, token)) = &model.hub {
            let mut hub = json!({"base_url":base_url});
            if let Some(token) = token {
                hub["token"] = json!(token.expose_secret());
            }
            rag_hub = Some(hub);
        } else if model
            .invalid_endpoint_urls
            .iter()
            .any(|id| id == "huggingface")
        {
            rag_hub = Some(json!({"base_url":""}));
        }
        web_search = broker::direct_search(&model, model.search_rps, &mut Redactor::default())?;
    }
    let rag = super::rag::Settings::for_process(live);
    // Keep offline startup load resources empty so Web stays open to per-run
    // search credentials if an offline replay transitions to a live continuation.
    let install_resources = if live {
        compose_resources(
            mcp_base.as_ref(),
            &rag,
            rag_hub.as_ref(),
            web_search.as_ref(),
            false,
            load_builtins && startup == Startup::Live,
        )?
    } else {
        runvil_harness::harness::HostResources::new()
    };
    let approved = Selection::new(files, load_builtins)
        .and_then(|s| s.install(install_resources))
        .map_err(|errs| {
            errs.into_iter()
                .next()
                .unwrap_or_else(|| error("installation failed"))
        })?;
    let host_resources = compose_resources(
        mcp_base.as_ref(),
        &rag,
        rag_hub.as_ref(),
        web_search.as_ref(),
        !live,
        false,
    )?;
    let host = Host::from_plugins(approved.set.clone())
        .with_resources(host_resources)
        .build();
    Ok(Application {
        app_id: Arc::new(()),
        model,
        plugins,
        approved,
        host,
        servers,
        mcp_secrets,
        mcp_base,
        task_storage,
        searched_dirs,
        live,
        rag,
    })
}

fn rebuild_live(
    current: &Application,
    model: ModelOptions,
    startup: Startup,
    credentials: Option<&super::CredentialPolicy>,
) -> Result<Application, Error> {
    let mcp = mcp_startup_doc(startup, credentials)?;
    let mcp_base = mcp.doc;
    let servers = mcp.servers;
    let mcp_secrets = mcp.secrets;
    let task_storage = mcp.task_storage;
    let mut rag_hub = None;
    if let Some((base_url, token)) = &model.hub {
        let mut hub = json!({"base_url":base_url});
        if let Some(token) = token {
            hub["token"] = json!(token.expose_secret());
        }
        rag_hub = Some(hub);
    } else if model
        .invalid_endpoint_urls
        .iter()
        .any(|id| id == "huggingface")
    {
        rag_hub = Some(json!({"base_url":""}));
    }
    let web_search = broker::direct_search(&model, model.search_rps, &mut Redactor::default())?;
    let host_resources = compose_resources(
        mcp_base.as_ref(),
        &current.rag,
        rag_hub.as_ref(),
        web_search.as_ref(),
        false,
        false,
    )?;
    let host = Host::from_plugins(current.approved.set.clone())
        .with_resources(host_resources)
        .build();
    Ok(Application {
        app_id: Arc::clone(&current.app_id),
        model,
        plugins: current.plugins.clone(),
        approved: Arc::clone(&current.approved),
        host,
        servers,
        mcp_secrets,
        mcp_base,
        task_storage,
        searched_dirs: current.searched_dirs.clone(),
        live: true,
        rag: current.rag.clone(),
    })
}

async fn resolve_options_from_store(
    credentials: Option<super::CredentialPolicy>,
    mut options: ModelOptions,
    mut redactor: Redactor,
) -> Result<ModelOptions, Error> {
    let Some(policy) = credentials else {
        options.capture_brave_env(broker::non_empty_env);
        return Ok(options);
    };
    tokio::task::spawn_blocking(move || {
        let store = if policy.no_keyring {
            KeyStore::in_memory()
        } else if let Some(dir) = policy.vault {
            KeyStore::open_vault_only(dir)
        } else {
            KeyStore::open_default()
        };
        options
            .resolve_credentials(&store, policy.no_keyring)
            .map_err(|err| {
                if matches!(
                    err.facts.get(&ErrorFact::Reason).and_then(Value::as_str),
                    Some("brave_base_url" | "brave_auth")
                ) {
                    err
                } else {
                    with_fact(err, ErrorFact::Reason, "credential_store")
                }
            })?;
        options.add_secrets(&mut redactor);
        Ok(options)
    })
    .await
    .map_err(|_| Error::specific(ErrorCode::Internal, "credential lookup task failed"))?
}

impl SharedRuntime {
    pub(super) fn current_application(&self) -> Option<Arc<Application>> {
        self.started
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .application
            .clone()
    }

    pub(super) async fn resolve_options(
        &self,
        options: ModelOptions,
        mut redactor: Redactor,
    ) -> Result<ModelOptions, Error> {
        if options.offline {
            return Ok(options);
        }
        let application = {
            let state = self
                .started
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(error) = &state.continuation_error {
                return Err(error.clone());
            }
            state.application.clone()
        };
        if let Some(app) = application.filter(|app| app.live) {
            let mut snapshot = app.model.clone();
            snapshot.offline = false;
            snapshot.role_models = options.role_models;
            snapshot.workspace_roles = options.workspace_roles;
            snapshot.catalog_models = options.catalog_models;
            snapshot.model = options.model;
            if snapshot.model.is_some() || app.model.model.is_some() {
                snapshot.stored_default_model = None;
            }
            snapshot.add_secrets(&mut redactor);
            return Ok(snapshot);
        }
        resolve_options_from_store(self.credentials.clone(), options, redactor).await
    }

    pub(super) fn search_rate(&self, requested: Option<f64>) -> Result<Option<f64>, Error> {
        if let Some(app) = self.current_application().filter(|app| app.live) {
            // A running Web Plugin shares its limiter across all requests.
            broker::resolve_search_rps_with(requested, |_| None)?;
            return Ok(app.model.search_rps);
        }
        broker::resolve_search_rps(requested)
    }

    pub(super) fn default_model(&self, request: &ModelOptions) -> Option<String> {
        let host_default = if let Some(app) = self.current_application() {
            app.model.model.clone()
        } else {
            broker::non_empty_env("RUNVIL_MODEL")
        };
        let resolved = super::precedence::resolve_role_bindings(&super::precedence::RoleLayers {
            request_model: request.model.as_deref(),
            request_roles: Some(&request.role_models),
            workspace_roles: Some(&request.workspace_roles),
            host_default_model: host_default.as_deref(),
            ..super::precedence::RoleLayers::default()
        })
        .ok()?;
        resolved.default_slug().map(str::to_owned)
    }

    /// Resolve credentials and install trusted Plugins once, before serving jobs.
    /// Select [`Startup::Offline`] for checks and complete recorded playback.
    /// Startup ignores `model.model` and `model.role_models`. It captures
    /// `RUNVIL_MODEL` and stored roles as defaults. Set overrides on each
    /// [`RunRequest`] so they apply only to that execution.
    ///
    /// # Errors
    /// Rejects a second start, offline model options with live or continuation
    /// startup, and Plugin installation errors. Continuations retain credential
    /// errors for live inference; live startup reports them immediately.
    pub async fn start(
        self,
        plugins: PluginOptions,
        mut model: ModelOptions,
        startup: Startup,
    ) -> Result<Self, Error> {
        if self.current_application().is_some() {
            return Err(error("application already started"));
        }
        if startup != Startup::Offline && model.offline {
            return Err(Error::setup(
                "startup",
                "offline model options require offline startup",
            ));
        }
        let requested_search_rps = model.search_rps;
        model.model = broker::non_empty_env("RUNVIL_MODEL");
        model.role_models.clear();
        let mut continuation_error = None;
        let model = if startup == Startup::Offline {
            // Playback can describe the current default without opening the
            // credential store or providing secrets to installed Plugins.
            ModelOptions {
                model: model.model,
                ..ModelOptions::default()
            }
        } else {
            model.search_rps = broker::resolve_search_rps(model.search_rps)?;
            match resolve_options_from_store(
                self.credentials.clone(),
                model.clone(),
                Redactor::default(),
            )
            .await
            {
                Ok(snapshot) => snapshot,
                Err(error) if startup == Startup::Continuation => {
                    // Install independent tools even if the model store failed.
                    continuation_error = Some(error);
                    model.capture_brave_env(broker::non_empty_env);
                    model
                }
                Err(error) => return Err(error),
            }
        };
        let credentials = self.credentials.clone();
        let app = tokio::task::spawn_blocking(move || {
            install(model, plugins, startup, credentials.as_ref())
        })
        .await
        .map_err(|_| error("application startup failed"))??;
        let mut state = self
            .started
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.application.is_some() {
            return Err(error("application already started"));
        }
        state.application = Some(Arc::new(app));
        state.continuation_error = continuation_error;
        state.startup = Some(startup);
        state.requested_search_rps = requested_search_rps;
        drop(state);
        Ok(self)
    }

    /// Reload stored credentials, custom endpoints, role defaults, and Host
    /// resources into a started live application, discarding cached model
    /// catalogs and tool-calling probes.
    ///
    /// Concurrent reload calls serialize atomically. Jobs already in flight
    /// retain the snapshot they started with; subsequent runs, workspace opens,
    /// and model listings observe the reloaded settings immediately.
    ///
    /// # Errors
    /// Returns an error if credentials or updated Host resources cannot be
    /// resolved. The previous live snapshot remains active on error.
    pub async fn reload(&self) -> Result<(), Error> {
        let _guard = self.reload_lock.lock().await;
        let (current_app, startup, requested_search_rps) = {
            let state = self
                .started
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (
                state.application.clone(),
                state.startup,
                state.requested_search_rps,
            )
        };
        let Some(current_app) = current_app else {
            *self.default_broker.lock().await = None;
            self.probes.clear();
            return Ok(());
        };
        let startup = startup.unwrap_or(if current_app.live {
            Startup::Live
        } else {
            Startup::Offline
        });
        if startup == Startup::Offline {
            *self.default_broker.lock().await = None;
            self.probes.clear();
            return Ok(());
        }
        let fresh = ModelOptions {
            model: broker::non_empty_env("RUNVIL_MODEL"),
            search_rps: broker::resolve_search_rps(requested_search_rps)?,
            ..ModelOptions::default()
        };
        let fresh =
            resolve_options_from_store(self.credentials.clone(), fresh, Redactor::default())
                .await?;
        let credentials = self.credentials.clone();
        let rebuilt = tokio::task::spawn_blocking(move || {
            rebuild_live(&current_app, fresh, startup, credentials.as_ref())
        })
        .await
        .map_err(|_| error("application reload failed"))??;
        {
            let mut state = self
                .started
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.application = Some(Arc::new(rebuilt));
            state.continuation_error = None;
        }
        *self.default_broker.lock().await = None;
        self.probes.clear();
        Ok(())
    }

    /// Role bindings currently active in this runtime, before workspace or request overrides.
    #[must_use]
    pub fn role_defaults(&self) -> BTreeMap<String, String> {
        self.current_application()
            .map_or_default(|app| app.defaults())
    }

    /// Read one directory and bind its immutable prompt, Plugin and policy view.
    /// Reopen to see edits. Existing handles and admitted jobs retain their snapshot.
    /// # Errors
    /// Invalid names, configuration, settings or file access fail the entire open.
    pub async fn open_workspace(&self, directory: impl AsRef<Path>) -> Result<Workspace, Error> {
        let app = self
            .current_application()
            .ok_or_else(|| error("start the application before opening a workspace"))?;
        let dir = directory.as_ref().to_owned();
        tokio::task::spawn_blocking(move || open(&app, &dir))
            .await
            .map_err(|_| error("workspace open failed"))?
    }
}

/// Public workspace properties. Contains no prompt text, commands or credentials.
#[derive(Debug, Serialize)]
pub struct WorkspaceInfo {
    /// Directory supplied at open.
    pub directory: PathBuf,
    /// Name of the loaded manifest if one was present.
    pub config: Option<String>,
    /// Task ceiling at open, before applying the application's limit.
    pub max_concurrency: Option<NonZeroUsize>,
    /// Sorted filenames accepted as entry names, including helpers.
    pub prompts: Vec<String>,
    /// Entry prompt names published when mounted as a prompt-catalog MCP endpoint.
    pub published: Vec<String>,
    /// Merged role bindings (and any caller invocation defaults) before request overrides.
    pub models: BTreeMap<String, super::RoleAssignment>,
    /// Selected application Plugins.
    pub plugins: Vec<String>,
    /// Selected Pack names. Tools become available during execution.
    pub packs: Vec<String>,
    mcp: Servers,
    /// Explicit grants. An absent table inherits the application's file access.
    pub files: Option<FileGrants>,
}

/// A published workspace prompt compiled into its callable tool metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishedPrompt {
    /// Exact finder name inside the workspace (for example `"check-overloads.md"`).
    pub prompt_name: String,
    /// Unified tool metadata compiled from `Prompt::tool_info()`.
    pub tool: Arc<ToolDescriptor>,
}

impl WorkspaceInfo {
    /// Names of permitted MCP servers, independent of current availability.
    #[must_use]
    pub fn servers(&self) -> &[String] {
        &self.mcp.servers
    }
}

/// A reusable collection. Clones share files and attachments, never execution state.
#[derive(Clone)]
pub struct Workspace(Arc<Opened>);
impl fmt::Debug for Workspace {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Workspace").field(self.info()).finish()
    }
}
impl PartialEq for Workspace {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}
struct Opened {
    explicit_servers: bool,
    info: WorkspaceInfo,
    host: Arc<Host>,
    application: Arc<Application>,
    finder: Arc<AgentPromptFinder>,
    roles: BTreeMap<String, super::RoleAssignment>,
}
impl Workspace {
    /// Select a filename from [`WorkspaceInfo::prompts`] in this snapshot.
    /// The request keeps the workspace open and validates the name on execution.
    #[must_use]
    pub fn prompt(&self, name: impl Into<PathBuf>) -> RunRequest {
        RunRequest {
            origin: Origin::Workspace(self.clone()),
            ..RunRequest::file(name)
        }
    }

    /// Inspect the same snapshot used by execution without any I/O.
    #[must_use]
    pub fn info(&self) -> &WorkspaceInfo {
        &self.0.info
    }

    /// Parse every published entry prompt in this workspace snapshot and return
    /// its callable tool metadata in publication order.
    ///
    /// # Errors
    /// Returns an error if any published prompt fails to parse, fails version or
    /// Pack checks, or declares the same MCP tool `name` as another published
    /// prompt in this workspace.
    pub fn published_prompts(&self) -> Result<Vec<PublishedPrompt>, Error> {
        let mut published = Vec::with_capacity(self.0.info.published.len());
        let mut seen_tools = BTreeSet::new();
        for name in &self.0.info.published {
            let prompt = self
                .0
                .host
                .parse(name)
                .map_err(|err| error(format!("published prompt {name}: {}", err.message)))?;
            let tool = Arc::clone(prompt.tool_info());
            if !seen_tools.insert(tool.name().to_owned()) {
                return Err(error(format!(
                    "duplicate published tool name `{}` in workspace (from {name})",
                    tool.name()
                )));
            }
            published.push(PublishedPrompt {
                prompt_name: name.clone(),
                tool,
            });
        }
        Ok(published)
    }
    pub(super) fn execution_host(&self, offline: bool) -> Result<Arc<Host>, Error> {
        let app = &self.0.application;
        if offline && app.live {
            let resources = app.offline_resources()?;
            return Host::from_plugins(app.approved.set.clone())
                .with_prompts(self.0.finder.clone())
                .with_resources(resources)
                .build_selected(&self.0.info.plugins);
        }
        Ok(self.0.host.clone())
    }
    pub(super) fn vfs(&self, path: Option<&Path>) -> Result<Option<VfsRef>, Error> {
        let Some(files) = &self.info().files else {
            return Ok(None);
        };
        let mut builder = VfsRef::builder().policy(files.clone());
        if let Some(workdir) = path {
            let root = workdir
                .canonicalize()
                .map_err(|_| error("invalid workdir"))?;
            for prefix in files.read.iter().chain(&files.write) {
                let mut path = root.clone();
                path.extend(prefix.split('/'));
                let real = path
                    .canonicalize()
                    .map_err(|_| error(format!("missing workdir grant directory {prefix}")))?;
                if !real.starts_with(&root) || real != path {
                    return Err(error(
                        "workspace grant must be a directory inside workdir without links",
                    ));
                }
                let writable = files.write.iter().any(|p| Path::new(prefix).starts_with(p));
                let backend = RealBackend::rooted(real)
                    .map_err(|_| error("invalid workspace grant directory"))?
                    .with_writability(if writable {
                        Writability::ReadWrite
                    } else {
                        Writability::ReadOnly
                    });
                builder = builder.mount(&format!("/{prefix}"), backend);
            }
        } else {
            builder = builder.mount("/", runvil_harness::vfs::MemoryBackend::default());
        }
        Ok(Some(builder.build()))
    }
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Manifest {
    max_concurrency: Option<NonZeroUsize>,
    publish: Option<Vec<String>>,
    models: BTreeMap<String, super::RoleAssignment>,
    plugins: Option<Plugins>,
    mcp: Option<Servers>,
    files: Option<RawFileGrants>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Plugins {
    enable: Vec<String>,
}
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Servers {
    servers: Vec<String>,
}
#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct RawFileGrants {
    read: Vec<String>,
    write: Vec<String>,
}

/// File permissions applied to a run inside its own workdir or memory filesystem.
#[derive(Clone, Default, Debug, Serialize)]
pub struct FileGrants {
    read: Vec<String>,
    write: Vec<String>,
}

impl FileGrants {
    /// Grant access to relative directories separated by `/`. A write grant
    /// includes read access. Empty lists deny all access.
    ///
    /// # Errors
    /// Rejects duplicates within a list, empty names, absolute paths,
    /// traversal and ambiguous directory components.
    pub fn new(read: Vec<String>, write: Vec<String>) -> Result<Self, Error> {
        let mut read = sorted(read)?;
        let write = sorted(write)?;
        for name in read.iter().chain(&write) {
            if name.contains(['\\', ':', '\0'])
                || name.split('/').any(|part| {
                    part.is_empty() || part == "." || part == ".." || part.ends_with([' ', '.'])
                })
            {
                return Err(error(
                    "file grants require relative directory names without traversal",
                ));
            }
        }
        read.retain(|path| !write.contains(path));
        Ok(Self { read, write })
    }

    /// Read-only virtual directory prefixes relative to the project root.
    #[must_use]
    pub fn read(&self) -> &[String] {
        &self.read
    }

    /// Read-write virtual directory prefixes relative to the project root.
    #[must_use]
    pub fn write(&self) -> &[String] {
        &self.write
    }
}

impl Policy for FileGrants {
    fn check(&self, op: Op, path: &VfsPath) -> Verdict {
        let path = Path::new(path.as_str().trim_start_matches('/'));
        if self.write.iter().any(|p| path.starts_with(p))
            || (op.is_read_only() && self.read.iter().any(|p| path.starts_with(p)))
        {
            Verdict::Allow
        } else {
            Verdict::Deny("outside workspace file grants".into())
        }
    }
}

fn sorted(mut list: Vec<String>) -> Result<Vec<String>, Error> {
    list.sort();
    if list.windows(2).any(|pair| pair[0] == pair[1]) {
        return Err(error("duplicate workspace setting"));
    }
    Ok(list)
}

fn manifest(text: Option<&String>) -> Result<Manifest, Error> {
    let text = text.map_or("", String::as_str);
    let mut track = serde_path_to_error::Track::new();
    let config = toml::de::Deserializer::parse(text)
        .and_then(|de| {
            Manifest::deserialize(serde_path_to_error::Deserializer::new(de, &mut track))
        })
        .map_err(|e| {
            // Untagged decoding loses the failing index. Recover just the location
            // on malformed input, without echoing settings or raw TOML.
            if let Ok(table) = toml::from_str::<toml::Table>(text)
                && let Some(models) = table.get("models").and_then(toml::Value::as_table)
            {
                for (role, value) in models {
                    if let Some(list) = value.as_array()
                        && let Some(i) = list
                            .iter()
                            .position(|v| super::RoleBindingSpec::deserialize(v.clone()).is_err())
                    {
                        return error(format!(
                            "invalid model binding in runvil.toml: {role}[{}]",
                            i + 1
                        ));
                    }
                }
            }
            let byte = e.span().map_or(0, |s| s.start);
            let path = track.path();
            // Never print arbitrary map keys or unknown fields.
            let location = if path.iter().next().is_some()
                && path.iter().all(|part| match part {
                    serde_path_to_error::Segment::Seq { .. } => true,
                    serde_path_to_error::Segment::Map { key } => matches!(
                        key.as_str(),
                        "files"
                            | "read"
                            | "write"
                            | "plugins"
                            | "enable"
                            | "mcp"
                            | "servers"
                            | "publish"
                            | "max_concurrency"
                    ),
                    _ => false,
                }) {
                format!(" ({path})")
            } else {
                String::new()
            };
            error(format!("invalid runvil.toml at byte {byte}{location}"))
        })?;
    for (role, value) in &config.models {
        if runvil_types::ModelRole::new(role.as_str()).is_err() {
            return Err(error(format!(
                "invalid model role `{role}` in runvil.toml: expected 1 to 64 lowercase ASCII characters matching [a-z][a-z0-9_-]{{0,63}}"
            )));
        }
        if role == runvil_types::ModelRole::DEFAULT && value.as_scalar().is_none() {
            return Err(error("default requires a scalar model in runvil.toml"));
        }
        for (i, spec) in super::role_spec::members(value).iter().enumerate() {
            if broker::direct_parts(spec.model()).is_none() {
                let suffix = if value.as_scalar().is_some() {
                    String::new()
                } else {
                    format!("[{}]", i + 1)
                };
                return Err(error(format!("expected endpoint/model for {role}{suffix}")));
            }
        }
    }
    Ok(config)
}

const MAX_WORKSPACE_DEPTH: usize = 8;

fn read_files(dir: &Path) -> Result<BTreeMap<String, String>, Error> {
    let mut names = BTreeSet::new();
    let mut files = BTreeMap::new();
    let mut total = 0u64;
    read_files_in(dir, "", 0, &mut names, &mut files, &mut total)?;
    Ok(files)
}

fn read_files_in(
    dir: &Path,
    prefix: &str,
    depth: usize,
    names: &mut BTreeSet<String>,
    files: &mut BTreeMap<String, String>,
    total: &mut u64,
) -> Result<(), Error> {
    for item in fs::read_dir(dir).map_err(|_| error("cannot read workspace directory"))? {
        let item = item.map_err(|_| error("cannot read workspace entry"))?;
        let name = item
            .file_name()
            .into_string()
            .map_err(|_| error("workspace file name must be UTF-8"))?;
        let is_md = Path::new(&name)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("md"));
        let is_manifest = prefix.is_empty() && name == "runvil.toml";
        let path = item.path();
        let meta =
            fs::symlink_metadata(&path).map_err(|_| error("cannot inspect workspace entry"))?;
        if meta.is_dir() {
            if !is_md
                && !name.starts_with('.')
                && !name.contains(['/', '\\', ':'])
                && !name.chars().any(char::is_control)
                && depth < MAX_WORKSPACE_DEPTH
            {
                let child_prefix = if prefix.is_empty() {
                    name
                } else {
                    format!("{prefix}/{name}")
                };
                read_files_in(&path, &child_prefix, depth + 1, names, files, total)?;
            }
            continue;
        }
        if !is_md && !is_manifest {
            continue;
        }
        let rel_name = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{prefix}/{name}")
        };
        if !meta.is_file()
            || name.contains(['/', '\\', ':'])
            || name.chars().any(char::is_control)
            || !names.insert(rel_name.to_lowercase())
        {
            return Err(error(
                "workspace entries must be unique regular files without links",
            ));
        }
        *total = total.saturating_add(meta.len());
        if files.len() >= 1024 || *total > 16 * 1024 * 1024 || rel_name.len() > 255 {
            return Err(error(
                "workspace exceeds 1024 files, 255-byte names or 16 MiB",
            ));
        }
        let text = fs::read_to_string(&path)
            .map_err(|_| error(format!("cannot read UTF-8 workspace entry {rel_name}")))?;
        files.insert(rel_name, text);
    }
    Ok(())
}

fn resolve_published(
    configured: Option<Vec<String>>,
    prompts: &[String],
    files: &BTreeMap<String, String>,
) -> Result<Vec<String>, Error> {
    let Some(list) = configured else {
        return Ok(prompts
            .iter()
            .filter(|name| !name.contains('/') && !name.starts_with('_'))
            .cloned()
            .collect());
    };
    let mut seen = BTreeSet::new();
    let mut published = Vec::with_capacity(list.len());
    for name in list {
        if name.is_empty() {
            return Err(error("publish entries in runvil.toml must not be empty"));
        }
        if !seen.insert(name.clone()) {
            return Err(error(format!(
                "duplicate publish entry `{name}` in runvil.toml"
            )));
        }
        if !files.contains_key(&name) {
            return Err(error(format!(
                "unknown publish prompt `{name}` in runvil.toml. Choose one of {}",
                prompts.join(", ")
            )));
        }
        published.push(name);
    }
    Ok(published)
}

fn open(app: &Arc<Application>, dir: &Path) -> Result<Workspace, Error> {
    let mut files = read_files(dir)?;
    let toml = files.remove("runvil.toml");
    let config = manifest(toml.as_ref())?;
    let grants = config
        .files
        .map(|raw| FileGrants::new(raw.read, raw.write))
        .transpose()?;
    let prompts: Vec<_> = files.keys().cloned().collect();
    let first = prompts
        .first()
        .ok_or_else(|| error("workspace needs at least one .md file"))?;
    let published = resolve_published(config.publish, &prompts, &files)?;
    let finder = AgentPromptFinder::archived(first.clone(), files)?.finder;
    let plugins = sorted(config.plugins.map_or_else(
        || {
            app.approved
                .active
                .iter()
                .map(|p| p.name().to_string())
                .collect()
        },
        |p| p.enable,
    ))?;
    let mut mcp_doc = app.mcp_base.clone();
    let mut servers = Vec::new();
    let explicit_servers = config.mcp.is_some();
    if let Some(selection) = config.mcp {
        servers = sorted(selection.servers)?;
        if app.live && servers.iter().any(|s| !app.servers.contains(s)) {
            return Err(error("workspace names an unconfigured MCP server"));
        }
        if !plugins.iter().any(|p| p == "mcp") {
            return Err(error("workspace must enable mcp to select servers"));
        }
        let mut obj = match mcp_doc.unwrap_or_else(|| json!({})) {
            Value::Object(map) => map,
            _ => serde_json::Map::new(),
        };
        obj.insert("allowed".into(), json!(servers));
        mcp_doc = Some(Value::Object(obj));
    } else if plugins.iter().any(|p| p == "mcp") {
        servers.clone_from(&app.servers);
    }
    if plugins.iter().any(|p| p == "mcp")
        && let Some(store) = &app.task_storage
    {
        protect_tasks(store, dir)?;
        let scope = dir
            .canonicalize()
            .ok()
            .and_then(|path| path.into_os_string().into_string().ok())
            .ok_or_else(|| error("cannot resolve MCP task workspace identity"))?;
        let mut obj = match mcp_doc.unwrap_or_else(|| json!({})) {
            Value::Object(map) => map,
            _ => serde_json::Map::new(),
        };
        obj.insert("taskScope".into(), Value::String(scope));
        mcp_doc = Some(Value::Object(obj));
    }
    let mut resources = app.host.resources().clone();
    if app.live
        && let Some(doc) = mcp_doc
    {
        resources.set("runvil/mcp", move || Some(doc.clone()))?;
    }
    let host = Host::from_plugins(app.approved.set.clone())
        .with_prompts(finder.clone())
        .with_resources(resources)
        .build_selected(&plugins)?;
    let models = super::precedence::resolve_role_bindings(&super::precedence::RoleLayers {
        workspace_roles: Some(&config.models),
        host_default_model: app.model.model.as_deref(),
        stored_default_model: app.model.stored_default_model.as_deref(),
        ..super::precedence::RoleLayers::default()
    })?
    .into_role_map();
    let info = WorkspaceInfo {
        directory: dir.to_owned(),
        config: toml.map(|_| "runvil.toml".into()),
        max_concurrency: config.max_concurrency,
        prompts,
        published,
        models,
        plugins,
        packs: super::collect_pack_fqns(&host),
        mcp: Servers { servers },
        files: grants,
    };
    Ok(Workspace(Arc::new(Opened {
        explicit_servers,
        info,
        host,
        application: app.clone(),
        finder,
        roles: config.models,
    })))
}

pub(super) async fn resolve(
    runtime: &SharedRuntime,
    request: &mut RunRequest,
    discovery: &mut Option<PromptDiscovery>,
) -> Result<(), Error> {
    if let Some(store) = runtime
        .current_application()
        .as_deref()
        .and_then(|app| app.task_storage.as_deref())
        && let Some(workdir) = &request.workdir
    {
        protect_tasks(store, workdir)?;
    }
    if let Origin::Directory(path) = &request.origin {
        request.origin = Origin::Workspace(runtime.open_workspace(path).await?);
    }
    if matches!(request.origin, Origin::File) {
        return Ok(());
    }
    if !request.include_dirs.is_empty() {
        return Err(error(
            "include directories require a standalone prompt file",
        ));
    }
    if let Origin::Source(source) = &request.origin {
        let name = "inline.md".to_owned();
        *discovery = Some(AgentPromptFinder::archived(
            name.clone(),
            BTreeMap::from([(name, source.clone())]),
        )?);
    } else if let Origin::Workspace(ws) = &request.origin {
        if !runtime
            .current_application()
            .is_some_and(|app| Arc::ptr_eq(&app.app_id, &ws.0.application.app_id))
        {
            return Err(error("workspace belongs to another application"));
        }
        if discovery.is_none() {
            *discovery = Some(ws.discover_member(request.prompt.as_deref())?);
        }
        request.model.workspace_roles.clone_from(&ws.0.roles);
    }
    Ok(())
}

pub(super) fn discover_static(
    dir: &Path,
    prompt_name: Option<&Path>,
) -> Result<PromptDiscovery, Error> {
    let mut files = read_files(dir)?;
    let toml = files.remove("runvil.toml");
    let config = manifest(toml.as_ref())?;
    let _grants = config
        .files
        .map(|raw| FileGrants::new(raw.read, raw.write))
        .transpose()?;
    let prompts: Vec<_> = files.keys().cloned().collect();
    let first = prompts
        .first()
        .ok_or_else(|| error("workspace needs at least one .md file"))?;
    let _published = resolve_published(config.publish, &prompts, &files)?;
    if let Some(plugins) = config.plugins {
        let enabled = sorted(plugins.enable)?;
        if let Some(selection) = config.mcp {
            let _servers = sorted(selection.servers)?;
            if !enabled.iter().any(|p| p == "mcp") {
                return Err(error("workspace must enable mcp to select servers"));
            }
        }
    } else if let Some(selection) = config.mcp {
        let _servers = sorted(selection.servers)?;
    }
    let finder = AgentPromptFinder::archived(first.clone(), files)?.finder;
    select_workspace_prompt(&prompts, finder, prompt_name)
}

impl Workspace {
    pub(super) fn discover_member(
        &self,
        prompt_name: Option<&Path>,
    ) -> Result<PromptDiscovery, Error> {
        select_workspace_prompt(&self.info().prompts, self.0.finder.clone(), prompt_name)
    }
}

fn select_workspace_prompt(
    prompts: &[String],
    finder: Arc<AgentPromptFinder>,
    prompt_name: Option<&Path>,
) -> Result<PromptDiscovery, Error> {
    let name = prompt_name
        .and_then(Path::to_str)
        .ok_or_else(|| error("missing workspace prompt name"))?;
    if !prompts.iter().any(|p| p == name) {
        return Err(error(format!(
            "unknown workspace prompt. Choose one of {}",
            prompts.join(", ")
        )));
    }
    Ok(PromptDiscovery {
        entry_name: name.into(),
        prompt_display: name.into(),
        finder,
        searched_dirs: vec![],
        warnings: vec![],
    })
}

pub(super) fn grants(origin: &Origin) -> Value {
    if let Origin::Workspace(ws) = origin {
        let info = ws.info();
        json!({"plugins":info.plugins,"mcp":ws.0.explicit_servers.then_some(&info.mcp),"files":info.files})
    } else {
        Value::Null
    }
}

pub(super) struct Offline;
impl runvil_harness::harness::LiveServices for Offline {
    fn prepare_tool<'a>(&'a self, tool: &'a ToolId) -> BoxFuture<'a, Result<(), Error>> {
        Box::pin(async move {
            if tool.pack().to_string() == "mcp" || tool.to_string() == "web/search" {
                return Err(Error::new(
                    runvil_types::ErrorCode::Unavailable,
                    format!("{tool} is disabled offline"),
                    format!("{tool} is disabled offline. Run online to use this tool."),
                ));
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::RunOutcome;

    #[test]
    fn workspace_inherits_readers_but_offline_attachments_start_restricted() {
        // Supply synthetic live readers without consulting machine credentials.
        let mut app = install(
            ModelOptions::default(),
            PluginOptions {
                no_default: true,
                ..Default::default()
            },
            Startup::Offline,
            None,
        )
        .unwrap();
        app.live = true;
        app.mcp_base = Some(json!({}));
        let mut defaults = app.host.resources().clone();
        defaults
            .provide("vendor/private", || Some(json!(1)))
            .unwrap();
        defaults.provide("runvil/mcp", || Some(json!({}))).unwrap();
        app.host = Host::from_plugins(app.approved.set.clone())
            .with_resources(defaults)
            .build();
        let app = Arc::new(app);
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("test.md"),
            "---\nrunvil: 0\nname: test\ndescription: Test\n---\n\n## Run\n\nHello\n",
        )
        .unwrap();
        let workspace = open(&app, dir.path()).unwrap();
        let live = workspace.execution_host(false).unwrap();
        let mut inherited = live.resources().clone();
        assert!(inherited.remove("vendor/private"));
        assert!(inherited.remove("runvil/mcp"));
        for host in [
            app.execution_host(true).unwrap(),
            workspace.execution_host(true).unwrap(),
        ] {
            assert!(!Arc::ptr_eq(&host, &live));
            let mut restricted = host.resources().clone();
            assert!(restricted.remove("runvil/rag"));
            assert!(!restricted.remove("vendor/private"));
            assert!(!restricted.remove("runvil/mcp"));
        }
    }

    #[test]
    fn workspace_concurrency_requires_a_positive_integer() {
        for invalid in ["0", "-1", "1.5", "'20'"] {
            assert!(manifest(Some(&format!("max_concurrency = {invalid}"))).is_err());
        }
    }

    #[test]
    fn grants_validate_both_lists_and_normalize_write_access() {
        for name in [
            "",
            "/docs",
            "../src",
            "src//public",
            "src\\private",
            "C:src",
            "src/.",
        ] {
            assert!(FileGrants::new(vec![name.into()], vec![]).is_err());
            assert!(FileGrants::new(vec![], vec![name.into()]).is_err());
        }
        assert!(FileGrants::new(vec!["src".into(), "src".into()], vec![]).is_err());
        let grants = FileGrants::new(vec!["src".into(), "out".into()], vec!["out".into()]).unwrap();
        assert_eq!(grants.read(), ["src"]);
        assert_eq!(grants.write(), ["out"]);
    }

    #[tokio::test]
    async fn nested_grants_read_only_the_selected_subdirectory() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let project = root.join("project");
        fs::create_dir_all(project.join("src/public")).unwrap();
        fs::write(project.join("src/public/note.txt"), "allowed").unwrap();
        fs::write(project.join("src/other.txt"), "outside").unwrap();
        for (name, path) in [
            ("read.md", "/src/public/note.txt"),
            ("deny.md", "/src/other.txt"),
        ] {
            fs::write(root.join(name), format!(
                "---\nrunvil: 0\nname: test\ndescription: Test\nuses: [std]\n---\n\n## Run\n\n```lua\nreturn tools.call('std/read', {{path='{path}'}})\n```\n"
            )).unwrap();
        }
        let runtime = SharedRuntime::new()
            .start(
                PluginOptions {
                    no_user: true,
                    no_system: true,
                    ..Default::default()
                },
                ModelOptions::default(),
                Startup::Offline,
            )
            .await
            .unwrap();
        let config = root.join("runvil.toml");
        fs::write(&config, "[files]\nread = ['']").unwrap();
        let err = runtime.open_workspace(root).await.unwrap_err();
        assert!(
            err.message
                .contains("file grants require relative directory names without traversal")
        );
        fs::write(
            config,
            "[plugins]\nenable = ['std']\n[files]\nread = ['src/public']",
        )
        .unwrap();
        let workspace = runtime.open_workspace(root).await.unwrap();
        let request = |name: &str| {
            let mut req = workspace.prompt(name);
            req.model.offline = true;
            req.workdir = Some(project.clone());
            req
        };
        let result = runtime.execute(request("read.md")).await.unwrap();
        assert!(
            matches!(result, RunOutcome::Completed { output: Some(text), .. } if text == "allowed")
        );
        let failure = runtime.execute(request("deny.md")).await.unwrap_err();
        assert!(
            failure
                .error()
                .unwrap()
                .message
                .contains("outside workspace file grants")
        );
    }

    fn write_publish_fixtures(root: &Path) {
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::write(
            root.join("_helper.md"),
            "---\nrunvil: 0\nname: helper\ndescription: Private helper\n---\n\n## Run\n\n```lua\nreturn 'H:' .. tostring(args.text)\n```\n",
        )
        .unwrap();
        fs::write(
            root.join("sub/helper.md"),
            "---\nrunvil: 0\nname: nested_helper\ndescription: Nested helper\n---\n\n## Run\n\n```lua\nreturn 'N:' .. tostring(args.text)\n```\n",
        )
        .unwrap();
        fs::write(
            root.join("alpha.md"),
            concat!(
                "---\n",
                "runvil: 0\n",
                "name: check_overloads\n",
                "title: Check C++ overloads\n",
                "description: Verify const& and && lifetime wording.\n",
                "prompts: [_helper.md, sub/helper.md]\n",
                "args:\n",
                "  type: object\n",
                "  properties:\n",
                "    declaration:\n",
                "      type: string\n",
                "      description: Declaration block\n",
                "  required: [declaration]\n",
                "annotations:\n",
                "  readOnlyHint: true\n",
                "  destructiveHint: false\n",
                "  idempotentHint: true\n",
                "  openWorldHint: false\n",
                "---\n\n",
                "## Run\n\n",
                "```lua\n",
                "local a = execute('_helper.md', { text = args.declaration })\n",
                "local b = execute('sub/helper.md', { text = args.declaration })\n",
                "return a .. '|' .. b\n",
                "```\n",
            ),
        )
        .unwrap();
        fs::write(
            root.join("beta.md"),
            concat!(
                "---\n",
                "runvil: 0\n",
                "name: summarize_note\n",
                "description: Summarize plain text.\n",
                "annotations:\n",
                "  readOnlyHint: true\n",
                "---\n\n",
                "## Run\n\n",
                "```lua\n",
                "return 'B'\n",
                "```\n",
            ),
        )
        .unwrap();
    }

    #[tokio::test]
    async fn publish_filtering_defaults_explicit_order_validation_and_tool_info_fidelity() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write_publish_fixtures(root);

        let runtime = SharedRuntime::new()
            .start(
                PluginOptions {
                    no_default: true,
                    ..Default::default()
                },
                ModelOptions::default(),
                Startup::Offline,
            )
            .await
            .unwrap();

        // 1. Default `publish` omits `_helper.md` and `sub/helper.md` while keeping them executable.
        let ws = runtime.open_workspace(root).await.unwrap();
        assert_eq!(
            ws.info().prompts,
            vec!["_helper.md", "alpha.md", "beta.md", "sub/helper.md"]
        );
        assert_eq!(ws.info().published, vec!["alpha.md", "beta.md"]);
        let published = ws.published_prompts().unwrap();
        assert_eq!(published.len(), 2);
        assert_eq!(published[0].prompt_name, "alpha.md");
        assert_eq!(published[0].tool.name(), "check_overloads");
        assert_eq!(published[0].tool.title(), Some("Check C++ overloads"));
        assert_eq!(
            published[0].tool.description(),
            "Verify const& and && lifetime wording."
        );
        assert_eq!(
            published[0].tool.input_schema()["required"],
            json!(["declaration"])
        );
        assert_eq!(published[0].tool.read_only_hint(), Some(true));
        assert_eq!(published[0].tool.destructive_hint(), Some(false));
        assert_eq!(published[0].tool.idempotent_hint(), Some(true));
        assert_eq!(published[0].tool.open_world_hint(), Some(false));

        // Omitted hints remain None (no MCP defaults invented).
        assert_eq!(published[1].prompt_name, "beta.md");
        assert_eq!(published[1].tool.name(), "summarize_note");
        assert_eq!(published[1].tool.title(), None);
        assert_eq!(published[1].tool.read_only_hint(), Some(true));
        assert_eq!(published[1].tool.destructive_hint(), None);
        assert_eq!(published[1].tool.idempotent_hint(), None);
        assert_eq!(published[1].tool.open_world_hint(), None);

        // Published entry prompt can still execute private `_helper.md` and `sub/helper.md`.
        let mut req = ws.prompt("alpha.md");
        req.model.offline = true;
        req.input = Some(crate::InputSource::Inline(
            json!({"declaration": "int f();"}).to_string(),
        ));
        let result = runtime.execute(req).await.unwrap();
        assert!(
            matches!(result, RunOutcome::Completed { output: Some(text), .. } if text == "H:int f();|N:int f();")
        );

        // 2. Explicit `publish = [...]` preserves declared order and allows nested prompts.
        let config = root.join("runvil.toml");
        fs::write(&config, "publish = ['beta.md', 'sub/helper.md']\n").unwrap();
        let explicit = runtime.open_workspace(root).await.unwrap();
        assert_eq!(explicit.info().published, vec!["beta.md", "sub/helper.md"]);
        let explicit_tools = explicit.published_prompts().unwrap();
        assert_eq!(
            explicit_tools
                .iter()
                .map(|p| p.tool.name())
                .collect::<Vec<_>>(),
            vec!["summarize_note", "nested_helper"]
        );

        // 3. Explicit `publish` rejects empty, duplicate, and unknown entries.
        for (bad_toml, expected) in [
            ("publish = ['']\n", "must not be empty"),
            ("publish = ['alpha.md', 'alpha.md']\n", "duplicate publish"),
            ("publish = ['missing.md']\n", "unknown publish prompt"),
        ] {
            fs::write(&config, bad_toml).unwrap();
            let err = runtime.open_workspace(root).await.unwrap_err();
            assert!(
                err.message.contains(expected),
                "for `{bad_toml}`: {}",
                err.message
            );
        }

        // 4. Duplicate published MCP tool names are rejected by `published_prompts()`.
        fs::remove_file(&config).unwrap();
        fs::write(
            root.join("gamma.md"),
            "---\nrunvil: 0\nname: check_overloads\ndescription: Colliding tool\n---\n\n## Run\n\n```lua\nreturn 'dup'\n```\n",
        )
        .unwrap();
        let colliding = runtime.open_workspace(root).await.unwrap();
        let dup_err = colliding.published_prompts().unwrap_err();
        assert!(
            dup_err.message.contains("duplicate published tool name"),
            "{dup_err}"
        );
    }

    #[test]
    fn workspace_lists_preserve_order_empty_and_singleton_assignments() {
        let text = "[models]\nclerks = ['a/m', {model = 'a/m', effort = 'high'}]\nempty = []\none = ['a/m']";
        let config = manifest(Some(&text.to_owned())).unwrap();
        let roles = super::super::precedence::resolve_role_bindings(
            &super::super::precedence::RoleLayers {
                workspace_roles: Some(&config.models),
                ..Default::default()
            },
        )
        .unwrap()
        .into_role_map();
        assert_eq!(
            json!(roles),
            json!({"clerks":["a/m",{"model":"a/m","effort":"high"}],"empty":[],"one":["a/m"]})
        );
        for bad in ["'bare'", "['b/m']", "{model = 'b/m', unknown = true}"] {
            let text = format!("[models]\nclerks = ['a/m', {bad}]");
            let err = manifest(Some(&text)).err().unwrap();
            assert!(err.message.contains("clerks[2]"), "{err}");
        }
    }

    #[test]
    fn manifest_reports_nested_index_without_input() {
        let text = "[files]\nread = ['ok', { secret = 'private' }]".to_owned();
        let message = manifest(Some(&text)).err().unwrap().to_string();
        assert!(message.contains("files.read[1]"), "{message}");
        assert!(!message.contains("private"));
    }

    #[test]
    fn manifest_validates_custom_lowercase_model_roles_and_rejects_malformed_keys() {
        let valid = manifest(Some(
            &"[models]\ndefault = 'openai/gpt-5'\nwriter = 'anthropic/claude'\njudge_1 = 'unsloth/qwen'\n"
                .to_owned(),
        ))
        .expect("valid custom roles");
        assert_eq!(
            valid.models["writer"].as_scalar().unwrap().model(),
            "anthropic/claude"
        );
        assert_eq!(
            valid.models["judge_1"].as_scalar().unwrap().model(),
            "unsloth/qwen"
        );

        for bad in [
            "[models]\nWriter = 'openai/gpt-5'\n",
            "[models]\n'1bad' = 'openai/gpt-5'\n",
            "[models]\n' bad ' = 'openai/gpt-5'\n",
            "[models]\nwriter = 'bare-model'\n",
            "[models]\ndefault = ['a/m']\n",
        ] {
            assert!(
                manifest(Some(&bad.to_owned())).is_err(),
                "expected invalid manifest `{bad}`"
            );
        }
    }

    #[test]
    fn default_model_honors_role_default_and_workspace_default() {
        let runtime = SharedRuntime::new();

        let ws_only = ModelOptions {
            workspace_roles: BTreeMap::from([(
                String::from("default"),
                crate::RoleAssignment::Scalar("ws/model".into()),
            )]),
            ..ModelOptions::default()
        };
        assert_eq!(runtime.default_model(&ws_only).as_deref(), Some("ws/model"));

        let req_model_beats_ws = ModelOptions {
            model: Some(String::from("req/model")),
            workspace_roles: BTreeMap::from([(
                String::from("default"),
                crate::RoleAssignment::Scalar("ws/model".into()),
            )]),
            ..ModelOptions::default()
        };
        assert_eq!(
            runtime.default_model(&req_model_beats_ws).as_deref(),
            Some("req/model")
        );

        let req_role_default_beats_req_model = ModelOptions {
            model: Some(String::from("req/model")),
            role_models: BTreeMap::from([(
                String::from("default"),
                crate::RoleAssignment::Scalar("req/role-def".into()),
            )]),
            workspace_roles: BTreeMap::from([(
                String::from("default"),
                crate::RoleAssignment::Scalar("ws/model".into()),
            )]),
            ..ModelOptions::default()
        };
        assert_eq!(
            runtime
                .default_model(&req_role_default_beats_req_model)
                .as_deref(),
            Some("req/role-def")
        );
    }

    #[tokio::test]
    async fn reload_updates_live_credentials_roles_and_keeps_open_workspaces_valid() {
        let vault = tempfile::tempdir().unwrap();
        let ws_dir = tempfile::tempdir().unwrap();
        std::fs::write(
            ws_dir.path().join("hello.md"),
            "---\nname: hello\ndescription: Hi\nrunvil: 0\n---\n\n## Run\n\nHi\n",
        )
        .unwrap();

        let store = KeyStore::open_vault_only(vault.path().to_path_buf());
        store
            .set_base_url("unsloth", Some("http://127.0.0.1:8888"))
            .unwrap();
        store.set_default_model(Some("unsloth/initial")).unwrap();

        let runtime = SharedRuntime::new()
            .with_run_credentials(false, Some(vault.path().to_path_buf()))
            .start(
                PluginOptions {
                    no_default: true,
                    no_user: true,
                    no_system: true,
                    ..PluginOptions::default()
                },
                ModelOptions::default(),
                Startup::Live,
            )
            .await
            .unwrap();
        let cloned = runtime.clone();
        assert_eq!(
            runtime.role_defaults().get("default").map(String::as_str),
            Some("unsloth/initial")
        );

        let ws = runtime.open_workspace(ws_dir.path()).await.unwrap();

        store
            .set_base_url("unsloth", Some("http://127.0.0.1:8888/v1"))
            .unwrap();
        store.set_default_model(Some("unsloth/reloaded")).unwrap();

        runtime.reload().await.unwrap();

        assert_eq!(
            cloned.role_defaults().get("default").map(String::as_str),
            Some("unsloth/reloaded")
        );
        let opts = cloned
            .resolve_options(ModelOptions::default(), Redactor::default())
            .await
            .unwrap();
        let unsloth = opts
            .endpoints
            .iter()
            .find(|ep| ep.id() == "unsloth")
            .expect("unsloth endpoint");
        assert_eq!(unsloth.base_url().url(), "http://127.0.0.1:8888/v1");
        assert!(cloned.default_broker.try_lock().unwrap().is_none());

        // Workspaces opened before reload stay valid on the same runtime.
        let mut req = RunRequest {
            origin: Origin::Workspace(ws),
            prompt: Some(PathBuf::from("hello.md")),
            ..RunRequest::default()
        };
        let mut discovery = None;
        resolve(&cloned, &mut req, &mut discovery).await.unwrap();
    }
}
