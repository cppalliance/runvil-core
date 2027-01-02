//! End-to-end prompt verification, recording, replay, and execution driver.

mod broker;
mod describe;
mod gateway;
mod help;
mod journal;
mod live;
mod metadata;
mod output;
mod plugin_sets;
mod precedence;
mod probe;
mod rag;
mod role_spec;
mod worker;
mod workspace;
pub use describe::{
    DescribeRequest, DescribedCapability, DescribedLocation, DescribedModelRole, PromptAnnotations,
    PromptSignature, describe_prompt,
};
pub use probe::{ToolProbeReport, active_tool_probes, gateway_probe_tools, shutdown_probes};
pub use role_spec::{RoleAssignment, RoleBindingSpec};
pub use runvil_host::client::{ProbeConsent, ToolProbeOutcome};
pub use workspace::{FileGrants, Origin, PublishedPrompt, Workspace, WorkspaceInfo};
#[cfg(test)]
mod routing_tests;

use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::num::{NonZeroU64, NonZeroUsize};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use runvil_harness::harness::{RecordObserver, RunId};
use runvil_harness::vfs::{RealBackend, VfsRef};
use runvil_harness::{Harness, Host, Prompt, RunReport, RunSetup};
use runvil_harness_journal::{BreakpointHit, Journal, JournalError, Launch, Session, TokenTotals};
use runvil_host::client::{BrokerPool, GatewayConfig, WebSearchClient};
use runvil_types::{BoxFuture, Error, ErrorCode, ErrorFact, make_failure_error, with_fact};
use serde_json::Value;

use crate::args::{self, InputSource, OmittedArgsPolicy};
use crate::plugins::{
    DiscoveredPlugins, PluginOptions, PluginSearchConfig, default_user_plugin_dir, discover_plugins,
};
use crate::progress::{ProgressObserver, RunCancel, RunProgress};
use crate::prompts::{AgentPromptFinder, PromptDiscovery};
use crate::redact::Redactor;
use crate::sys;
use crate::trace::{TraceRecorder, TraceRunHeader, TraceTarget};

pub use self::broker::ModelOptions;
pub use self::journal::{
    JournalOptions, ReplaySpec, configured_journal_path, resolve_journal_path,
};
use self::plugin_sets::{Approved, HostScopeId, PluginSets, Selection};

const CANCEL_GRACE_WINDOW: Duration = Duration::from_secs(2);
const DROP_GRACE_WINDOW: Duration = Duration::from_millis(250);
pub(crate) const CHECKPOINT_PENDING: &str =
    "journal checkpoint pending; keep the WAL files with the database until checkpointing succeeds";

/// Decide once which external services may start for this application.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Startup {
    /// Start configured connections immediately for a daemon or a new run.
    Live,
    /// Check, render help, or play recorded work without loading credentials.
    Offline,
    /// Resolve credentials now but wait for live work before contacting MCP servers.
    Continuation,
}

#[derive(Clone)]
struct CredentialPolicy {
    no_keyring: bool,
    vault: Option<PathBuf>,
}

#[derive(Clone)]
struct GatewayConnector {
    connect: Arc<dyn Fn() -> BoxFuture<'static, Result<GatewayConfig, Error>> + Send + Sync>,
}

/// Process-wide shared runtime state hoisted across concurrent
/// [`crate::execute_shared`] prompt runs:
/// - After [`Self::start`], standalone requests share a default Host and each
///   open workspace retains its own Host. Unstarted callers can opt into
///   shared attachments with [`Self::open_host_scope`].
/// - One direct broker for the current defaults. Overrides and replay share
///   its HTTP connections and credential-scoped pacing through [`BrokerPool`].
/// - Explicit tool checks share pending attempts and confirmed results across clones.
/// - A started application shares Plugin instances and credentials across Hosts.
///   Workspaces restrict access when they attach. Each run gets its own catalog.
/// - In-process active SQLite journal path guard preventing intra-process
///   lock races when two concurrent runs target the same journal file.
#[derive(Clone, Default)]
pub struct SharedRuntime {
    plugins: Arc<PluginSets>,
    started: Arc<std::sync::RwLock<workspace::StartedState>>,
    reload_lock: Arc<tokio::sync::Mutex<()>>,
    scope: Option<Arc<HostScopeId>>,
    credentials: Option<CredentialPolicy>,
    gateway: Option<GatewayConnector>,
    pool: BrokerPool,
    probes: probe::ProbeCache,
    default_broker: Arc<tokio::sync::Mutex<Option<Arc<broker::DirectBroker>>>>,
    search_client: Arc<Mutex<Option<WebSearchClient>>>,
    active_journals: Arc<Mutex<HashSet<PathBuf>>>,
}

impl fmt::Debug for SharedRuntime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let active_journals = self
            .active_journals
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len();
        f.debug_struct("SharedRuntime")
            .field("pool", &self.pool)
            .field("active_journals", &active_journals)
            .field("scoped", &self.scope.is_some())
            .field("gateway", &self.gateway.is_some())
            .finish_non_exhaustive()
    }
}

impl SharedRuntime {
    /// Creates an empty [`SharedRuntime`] pool.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Select the credential store before [`Self::start`]. A started application
    /// retains its snapshot for its entire lifetime, including cloned handles.
    #[must_use]
    pub fn with_run_credentials(mut self, no_keyring: bool, vault: Option<PathBuf>) -> Self {
        self.credentials = Some(CredentialPolicy { no_keyring, vault });
        self
    }

    /// Lazily resolve a [`GatewayConfig`] when a run reaches live model routing.
    ///
    /// `--check`, `--offline`, and unchanged journal playback skip this callback
    /// so they never auto-start a local daemon.
    #[must_use]
    pub fn with_gateway_connector<F>(mut self, connect: F) -> Self
    where
        F: Fn() -> BoxFuture<'static, Result<GatewayConfig, Error>> + Send + Sync + 'static,
    {
        self.gateway = Some(GatewayConnector {
            connect: Arc::new(connect),
        });
        self
    }

    fn acquire_journal_path(&self, path: &Path) -> Result<JournalPathGuard, JournalError> {
        if path.as_os_str() == ":memory:" {
            return Ok(JournalPathGuard {
                set: Arc::clone(&self.active_journals),
                key: None,
            });
        }
        let key = normalize_journal_key(path);
        let mut guard = self
            .active_journals
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if !guard.insert(key.clone()) {
            return Err(JournalError::InUse);
        }
        Ok(JournalPathGuard {
            set: Arc::clone(&self.active_journals),
            key: Some(key),
        })
    }
}

struct JournalPathGuard {
    set: Arc<Mutex<HashSet<PathBuf>>>,
    key: Option<PathBuf>,
}

impl Drop for JournalPathGuard {
    fn drop(&mut self) {
        if let Some(ref key) = self.key {
            let mut guard = self.set.lock().unwrap_or_else(PoisonError::into_inner);
            guard.remove(key);
        }
    }
}

fn normalize_journal_key(path: &Path) -> PathBuf {
    if let Ok(canon) = std::fs::canonicalize(path) {
        return canon;
    }
    if let (Some(parent), Some(name)) = (path.parent(), path.file_name())
        && let Ok(canon_parent) = std::fs::canonicalize(parent)
    {
        return canon_parent.join(name);
    }
    path.to_path_buf()
}

/// Request parameters for executing, checking, or replaying a Runvil prompt.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RunRequest {
    /// How to interpret the prompt name. The default is an ordinary file.
    pub origin: Origin,
    /// Entry `.md` prompt path (`Some` on `run`; optional override on `replay`).
    pub prompt: Option<PathBuf>,
    /// Validate prompts (including their versions), plugins, and input without running.
    pub check: bool,
    /// Prompt `args:` input source.
    pub input: Option<InputSource>,
    /// Optional destination path for atomic markdown output writing.
    pub output: Option<PathBuf>,
    /// Extra directories searched for `prompts:` includes.
    pub include_dirs: Vec<PathBuf>,
    /// Real filesystem directory mounted as `/` for tool VFS operations.
    pub workdir: Option<PathBuf>,
    /// Hard wall-clock timeout in seconds.
    pub timeout: Option<NonZeroU64>,
    /// Application task ceiling. The smaller configured ceiling wins; neither set uses 8.
    pub max_concurrency: Option<NonZeroUsize>,
    /// Optional JSONL trace destination.
    pub trace: Option<TraceTarget>,
    /// Plugin search and allowlist options. A started runtime accepts the
    /// default to inherit its installation, or an exact match for startup.
    /// Replay checks the recorded roster and permissions against that installation.
    pub plugins: PluginOptions,
    /// Model, provider, and web-search options.
    pub model: ModelOptions,
    /// SQLite journal, breakpoint, store-dump, and replay options.
    pub journal: JournalOptions,
}

impl RunRequest {
    /// Apply the Host's credential sources before launching a CLI or daemon run.
    /// An explicit model takes priority over a stored default role.
    ///
    /// # Errors
    /// Returns a store error if settings or credentials cannot be resolved.
    pub fn resolve_credentials(
        &mut self,
        store: &runvil_host::keys::KeyStore,
        no_keyring: bool,
    ) -> Result<(), Error> {
        if self.check {
            return Ok(());
        }
        self.model.resolve_credentials(store, no_keyring)
    }

    /// Scrub standalone diagnostics. For a started application, use
    /// [`SharedRuntime::redactor_for`] to include its startup credentials.
    #[must_use]
    pub fn redactor(&self) -> Redactor {
        let mut redactor = Redactor::from_env(None);
        self.model.add_secrets(&mut redactor);
        redactor
    }
}

/// Successful completion state of [`execute`].
#[derive(Debug, PartialEq)]
pub enum RunOutcome {
    /// `--check` validation succeeded without executing model or tool calls.
    CheckPassed {
        /// Entry prompt filename.
        prompt_name: String,
        /// Number of transitive `prompts:` includes parsed.
        included_prompts: usize,
        /// Number of active plugins loaded into the Host.
        plugins_loaded: usize,
        /// Non-fatal duplicate prompt or plugin warnings.
        warnings: Vec<String>,
    },
    /// Prompt executed to completion.
    Completed {
        /// Final output text when not written directly to `request.output`.
        output: Option<String>,
        /// Recorded SQLite run id when journaling was active.
        run_id: Option<RunId>,
        /// Aggregated model token and timing totals when journaling was active.
        usage: Option<TokenTotals>,
        /// Materialized store/VFS export directory if `--dump-store` ran.
        dumped_dir: Option<PathBuf>,
        /// Count of exported files under `dumped_dir`.
        dumped_files: usize,
        /// Non-fatal warnings emitted during discovery or journal startup.
        warnings: Vec<String>,
    },
    /// Execution paused cleanly at a configured section or effect breakpoint.
    Paused {
        /// Recorded SQLite run id of the paused run.
        run_id: RunId,
        /// Parent run id when forked via `replay`, `step`, or `continue`.
        parent_run_id: Option<RunId>,
        /// Number of prefix records replayed from `parent_run_id`.
        replayed_records: u64,
        /// Breakpoint hit metadata.
        hit: BreakpointHit,
        /// Materialized store/VFS export directory if `--dump-store` ran.
        dumped_dir: Option<PathBuf>,
        /// Count of exported files under `dumped_dir`.
        dumped_files: usize,
        /// Non-fatal warnings emitted during discovery or journal startup.
        warnings: Vec<String>,
    },
}

/// Categorized failure produced by [`execute`], preserving [`runvil_types::Error`]
/// and its model-facing `Error::prose` text.
#[derive(Debug)]
pub enum HostError {
    /// Parse, input-validation, or configuration failure before execution.
    Parse {
        /// Underlying Runvil error with `at` resolved to local prompt paths.
        error: Box<Error>,
        /// Extra diagnostic notes (`searched`, `installed_packs`, etc.).
        notes: Vec<(&'static str, String)>,
        /// Extra JSON facts (`installed_packs`, `searched_plugin_dirs`).
        extra_facts: Vec<(&'static str, Value)>,
    },
    /// Plugin discovery or C-ABI load failure.
    Plugin {
        /// Underlying plugin load error.
        error: Box<Error>,
        /// Extra diagnostic notes (`plugin`, `additional_plugin_error`).
        notes: Vec<(&'static str, String)>,
        /// Extra JSON facts.
        extra_facts: Vec<(&'static str, Value)>,
    },
    /// Live runtime, model, tool, VFS, recorder, or output failure.
    Runtime {
        /// Underlying Runvil error with `at` resolved to local prompt paths.
        error: Box<Error>,
        /// Extra diagnostic notes (`installed_packs`, `searched_plugin_dirs`).
        notes: Vec<(&'static str, String)>,
        /// Structured JSON facts for the same diagnostic.
        extra_facts: Vec<(&'static str, Value)>,
    },
    /// SQLite journal open, read, fork, or export failure.
    Journal {
        /// Stable CLI diagnostic code (`journal.open_failed`, etc.).
        code: &'static str,
        /// Underlying journal error.
        source: Box<JournalError>,
    },
    /// Expected existing SQLite journal file did not exist on `replay`.
    JournalNotFound(PathBuf),
    /// Run exceeded `--timeout` seconds and was canceled.
    TimedOut {
        /// Configured timeout in seconds.
        seconds: u64,
    },
    /// An OS signal or explicit cancellation stopped the run. Once cancellation
    /// wins, the caller receives this error even if the run completes during
    /// the cleanup grace period. The journal keeps that completed result.
    Interrupted {
        /// `"SIGINT"`, `"SIGTERM"` or `"CANCEL"` for [`RunCancel::cancel`].
        signal: &'static str,
    },
}

/// Failure bundle returned by [`execute`], pairing [`HostError`] with the
/// active secret [`Redactor`] and display context.
#[derive(Debug)]
pub struct HostFailure(Box<HostFailureInner>);

#[derive(Debug)]
struct HostFailureInner {
    kind: HostError,
    recording: Option<(RunId, PathBuf)>,
    checkpoint_pending: bool,
    redactor: Redactor,
    prompt_display: String,
    offline: bool,
}

impl HostFailure {
    /// Builds a [`HostFailure`] with its error kind, redactor, and prompt context.
    #[must_use]
    pub fn new(kind: HostError, redactor: Redactor, prompt_display: String, offline: bool) -> Self {
        Self(Box::new(HostFailureInner {
            kind,
            recording: None,
            checkpoint_pending: false,
            redactor,
            prompt_display,
            offline,
        }))
    }

    /// The run and journal available for inspection after a failed execution.
    #[must_use]
    pub fn recording(&self) -> Option<(RunId, &Path)> {
        self.0
            .recording
            .as_ref()
            .map(|(id, path)| (*id, path.as_path()))
    }

    fn with_recording(mut self, state: &JournalState) -> Self {
        if let Some(path) = &state.durable_path
            && let Some(id) = state.session.as_ref().and_then(Session::run_id)
        {
            self.0.recording = Some((id, path.clone()));
            self.0.checkpoint_pending = state.checkpoint_pending();
        }
        self
    }

    pub(crate) fn checkpoint_pending(&self) -> bool {
        self.0.checkpoint_pending
    }

    /// Categorized host failure.
    #[must_use]
    pub fn kind(&self) -> &HostError {
        &self.0.kind
    }

    /// Secret redactor populated with CLI, environment, and stored keys.
    #[must_use]
    pub fn redactor(&self) -> &Redactor {
        &self.0.redactor
    }

    /// Entry prompt display path for fix-hint rendering.
    #[must_use]
    pub fn prompt_display(&self) -> &str {
        &self.0.prompt_display
    }

    /// Whether `--offline` was enabled on the request.
    #[must_use]
    pub fn offline(&self) -> bool {
        self.0.offline
    }

    /// Returns the underlying [`runvil_types::Error`] (including model-facing
    /// `error.prose`) when this failure originated from a Runvil error.
    #[must_use]
    pub fn error(&self) -> Option<&Error> {
        match &self.0.kind {
            HostError::Parse { error, .. }
            | HostError::Plugin { error, .. }
            | HostError::Runtime { error, .. } => Some(error),
            HostError::Journal { .. }
            | HostError::JournalNotFound(_)
            | HostError::TimedOut { .. }
            | HostError::Interrupted { .. } => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CancelCause {
    Timeout(u64),
    Signal(&'static str),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HostDropMode {
    WaitGracefully,
    BoundedTimeout,
}

struct PreparedAssets {
    discovery: PromptDiscovery,
    plugins: Arc<Approved>,
    searched_plugin_dirs: Vec<PathBuf>,
    warnings: Vec<String>,
    raw_model: Option<String>,
}

#[derive(Default)]
struct JournalState {
    durable_path: Option<PathBuf>,
    handle: Option<Journal>,
    session: Option<Session>,
    playback: bool,
    pinned: Option<journal::Pinned>,
    abandon_pending: bool,
    prepared: Option<(Arc<Prompt>, String)>,
    _path_guard: Option<JournalPathGuard>,
}

impl JournalState {
    fn checkpoint_pending(&self) -> bool {
        self.abandon_pending
            || self
                .session
                .as_ref()
                .is_some_and(Session::checkpoint_pending)
    }

    fn abandon(&mut self, reason: &str) {
        if let (Some(journal), Some(id)) = (
            &self.handle,
            self.session.as_ref().and_then(Session::run_id),
        ) {
            // A forced close goes through Journal, not Session. The first
            // checkpoint can report busy even when abandon itself succeeds.
            self.abandon_pending = match journal.abandon(id, reason) {
                Ok(()) => !matches!(journal.checkpoint(), Ok(true)),
                Err(JournalError::RunEnded(_)) => false,
                Err(_) => true,
            };
        }
    }
}

struct SharedHooks {
    runtime: SharedRuntime,
    cancel: Option<RunCancel>,
    caller_drop: Option<worker::CallerDrop>,
    progress: Option<RunProgress>,
}

impl SharedHooks {
    fn check_cancel(&self) -> Result<(), HostError> {
        if self.cancel.as_ref().is_some_and(RunCancel::is_canceled)
            || self
                .caller_drop
                .as_ref()
                .is_some_and(worker::CallerDrop::is_canceled)
        {
            return Err(HostError::Interrupted { signal: "CANCEL" });
        }
        Ok(())
    }
}

struct ExecEnv {
    request: RunRequest,
    assets: PreparedAssets,
    jstate: JournalState,
    redactor: Redactor,
    hooks: SharedHooks,
}

/// Renders Markdown documentation for `topics` (defaulting an empty slice to
/// [`runvil_harness::HelpScope::Index`]) over the Plugins configured by `plugins`.
///
/// # Errors
/// Returns [`HostFailure`] if plugin discovery fails or any requested help
/// scope is unknown or unavailable.
pub fn render_help(plugins: &PluginOptions, topics: &[String]) -> Result<String, HostFailure> {
    SharedRuntime::new().render_help(plugins, topics)
}

/// Render a validated snapshot with only the linked Plugins. An empty query
/// selects the index. This skips filesystem discovery and Host attachment.
///
/// # Errors
/// Returns the first Plugin installation error or the original query error.
pub fn render_help_with_pages(
    pages: &runvil_harness::HelpPages,
    topics: &[String],
) -> Result<String, Error> {
    let approved = install_help_plugins(Vec::new(), true).map_err(|errors| {
        errors
            .into_iter()
            .next()
            .unwrap_or_else(|| Error::setup("plugins", "Plugin installation failed"))
    })?;
    help::render(&approved.set, topics, Some(pages))
}

fn install_help_plugins(
    files: Vec<crate::plugins::DiscoveredPluginFile>,
    linked: bool,
) -> Result<Arc<Approved>, Vec<Error>> {
    Selection::new(files, linked)?.install(runvil_harness::harness::HostResources::new())
}

impl SharedRuntime {
    /// Create independent redaction rules for a new operation. Clones of
    /// this result share later additions only within that operation.
    #[must_use]
    pub fn redactor(&self) -> Redactor {
        let mut redactor = Redactor::from_env(None);
        self.add_startup_secrets(&mut redactor);
        redactor
    }

    /// Include request credentials before exposing even a queued job label.
    #[must_use]
    pub fn redactor_for(&self, request: &RunRequest) -> Redactor {
        let mut redactor = self.redactor();
        request.model.add_secrets(&mut redactor);
        redactor
    }

    fn add_startup_secrets(&self, redactor: &mut Redactor) {
        if let Some(app) = self.current_application() {
            app.add_secrets(redactor);
        }
    }

    /// Renders documentation from an approved selection without attaching a Host.
    ///
    /// # Errors
    /// Returns a failure for plugin discovery, loading or unknown help topics.
    pub fn render_help(
        &self,
        plugins: &PluginOptions,
        topics: &[String],
    ) -> Result<String, HostFailure> {
        let redactor = self.redactor();
        self.check_scope()
            .map_err(|error| parse_failure(error, redactor.clone(), String::new(), true))?;

        let approved = if let Some(app) = self.current_application() {
            app.approved.clone()
        } else {
            let discovered = discover_plugins(&PluginSearchConfig {
                prompt_dir: None,
                cli_dirs: plugins.dirs.clone(),
                cli_files: plugins.files.clone(),
                user_dir: default_user_plugin_dir(),
                system_dir: sys::default_system_plugin_dir(),
                allow_user_dir: !plugins.no_user && !plugins.no_default,
                allow_system_dir: !plugins.no_system && !plugins.no_default,
                allow_builtins: !plugins.no_default,
            })
            .map_err(|error| {
                HostFailure::new(
                    HostError::Plugin {
                        error: Box::new(error),
                        notes: Vec::new(),
                        extra_facts: Vec::new(),
                    },
                    redactor.clone(),
                    String::new(),
                    true,
                )
            })?;
            install_help_plugins(discovered.files, discovered.load_builtins).map_err(|errors| {
                HostFailure::new(
                    plugin_failure(errors, None),
                    redactor.clone(),
                    String::new(),
                    true,
                )
            })?
        };
        help::render(&approved.set, topics, None)
            .map_err(|error| parse_failure(error, redactor, String::new(), true))
    }

    /// Executes a request using this application and OS signal cancellation.
    ///
    /// # Errors
    /// Returns the same failures as [`execute`].
    pub async fn execute(&self, request: RunRequest) -> Result<RunOutcome, HostFailure> {
        execute_with_hooks(
            request,
            SharedHooks {
                runtime: self.clone(),
                cancel: None,
                caller_drop: None,
                progress: None,
            },
        )
        .await
    }
}

/// Executes, checks, or replays a Runvil prompt according to `request`.
///
/// # Errors
/// Returns [`HostFailure`] if CLI/environment setup, prompt or plugin
/// discovery, journal opening/forking, prompt parsing, model/tool execution,
/// or output writing fails, or if the run is canceled by timeout or signal.
pub async fn execute(request: RunRequest) -> Result<RunOutcome, HostFailure> {
    SharedRuntime::new().execute(request).await
}

/// Executes, checks, or replays a Runvil prompt using a process-wide
/// [`SharedRuntime`] (sharing the direct broker, loaded Plugins and
/// in-process journal path locking), external [`RunCancel`], and
/// optional live [`RunProgress`] observer.
///
/// Unlike [`execute`], this does not install per-run OS signal cancellation
/// listeners; callers steer cancellation explicitly via `cancel`.
///
/// # Errors
/// Returns [`HostFailure`] on setup, parse, plugin, journal, runtime, timeout,
/// or explicit cancellation failure.
pub async fn execute_shared(
    request: RunRequest,
    runtime: &SharedRuntime,
    cancel: RunCancel,
    progress: Option<RunProgress>,
) -> Result<RunOutcome, HostFailure> {
    let hooks = SharedHooks {
        runtime: runtime.clone(),
        cancel: Some(cancel),
        caller_drop: None,
        progress,
    };
    execute_with_hooks(request, hooks).await
}

async fn execute_with_hooks(
    mut request: RunRequest,
    hooks: SharedHooks,
) -> Result<RunOutcome, HostFailure> {
    let redactor = request_redactor(&request, &hooks);
    // Resolve once so the worker decision and the actual open use the same path.
    let journal = &mut request.journal;
    if journal.replay.is_some() || journal.stop.is_some() || journal.dump_store.is_some() {
        journal.journal = Some(resolve_journal_path(journal.journal.as_deref()));
    } else if !request.check {
        journal.journal = configured_journal_path(journal.journal.as_deref());
    }
    if journal.replay.is_some() || (!request.check && journal.journal.is_some()) {
        return worker::execute(request, hooks, redactor).await;
    }
    execute_local(request, hooks, redactor).await
}

async fn execute_local(
    request: RunRequest,
    hooks: SharedHooks,
    redactor: Redactor,
) -> Result<RunOutcome, HostFailure> {
    let (host, env) = prepare_host_and_env(request, hooks, redactor).await?;
    let mut guard = ExecutionHost(None);
    let (result, drop_mode) = execute_with_host(guard.0.insert(host), env).await;
    if let Some(task) = plugin_sets::retire(guard.0.take()) {
        wait_for_release(task, drop_mode).await;
    }
    result
}

fn request_redactor(request: &RunRequest, hooks: &SharedHooks) -> Redactor {
    let Some(mut redactor) = hooks
        .progress
        .as_ref()
        .and_then(|progress| progress.redactor.clone())
    else {
        return hooks.runtime.redactor_for(request);
    };
    hooks.runtime.add_startup_secrets(&mut redactor);
    request.model.add_secrets(&mut redactor);
    redactor
}

fn replay_preflight(
    request: &RunRequest,
    runtime: &SharedRuntime,
) -> Result<Option<(journal::ReplayPreflight, JournalPathGuard)>, HostError> {
    let Some(spec) = request.journal.replay.clone() else {
        return Ok(None);
    };
    let path = journal::resolve_journal_path(request.journal.journal.as_deref());
    let guard = runtime
        .acquire_journal_path(&path)
        .map_err(|source| HostError::Journal {
            code: "journal.in_use",
            source: Box::new(source),
        })?;
    let preflight = journal::load_replay_preflight(&path, spec, request.prompt.is_some())?;
    Ok(Some((preflight, guard)))
}

async fn prepare_host_and_env(
    mut request: RunRequest,
    mut hooks: SharedHooks,
    mut redactor: Redactor,
) -> Result<(Arc<Host>, ExecEnv), HostFailure> {
    let offline = request.model.offline;
    let initial_display = request
        .prompt
        .as_ref()
        .map_or_else(String::new, |p| p.to_string_lossy().into_owned());

    if let Err(kind) = hooks.check_cancel() {
        return Err(HostFailure::new(kind, redactor, initial_display, offline));
    }
    if let Err(error) = hooks.runtime.check_scope() {
        return Err(parse_failure(error, redactor, initial_display, offline));
    }
    if let Some(app) = hooks.runtime.current_application()
        && let Err(error) = app.check_plugins(&request.plugins)
    {
        return Err(parse_failure(error, redactor, initial_display, offline));
    }
    let (mut replay_preflight, replay_guard) = match replay_preflight(&request, &hooks.runtime) {
        Ok(pair) => pair.unzip(),
        Err(kind) => return Err(HostFailure::new(kind, redactor, initial_display, offline)),
    };

    let mut archived = replay_preflight
        .as_mut()
        .and_then(|pre| pre.archived.take());
    // Parent restrictions narrow discovery, not an existing installation.
    if hooks.runtime.current_application().is_none()
        && let Some(preflight) = &replay_preflight
    {
        preflight.constrain_plugins(&mut request.plugins);
    }
    if hooks.runtime.current_application().is_none()
        && hooks.runtime.credentials.is_some()
        && replay_preflight.is_some()
    {
        let startup = if offline || replay_preflight.as_ref().is_some_and(|p| p.playback) {
            Startup::Offline
        } else {
            Startup::Continuation
        };
        hooks.runtime = hooks
            .runtime
            .start(request.plugins.clone(), request.model.clone(), startup)
            .await
            .map_err(|error| {
                if error.code == ErrorCode::PluginLoadFailed {
                    HostFailure::new(
                        plugin_failure(vec![error], None),
                        redactor.clone(),
                        initial_display.clone(),
                        offline,
                    )
                } else {
                    parse_failure(error, redactor.clone(), initial_display.clone(), offline)
                }
            })?;
        hooks.runtime.add_startup_secrets(&mut redactor);
    }
    let app = hooks.runtime.current_application();
    if let Err(error) = workspace::resolve(&hooks.runtime, &mut request, &mut archived).await {
        return Err(parse_failure(error, redactor, initial_display, offline));
    }
    let prompt_display = archived
        .as_ref()
        .map_or(initial_display, |a| a.prompt_display.clone());
    let (discovery, discovered_plugins) = match discover_all(
        app.is_some(),
        request.prompt.clone(),
        archived,
        request.include_dirs.clone(),
        request.plugins.clone(),
    )
    .await
    {
        Ok(pair) => pair,
        Err(kind) => return Err(HostFailure::new(kind, redactor, prompt_display, offline)),
    };

    if let Err(kind) = hooks.check_cancel() {
        return Err(HostFailure::new(kind, redactor, prompt_display, offline));
    }
    assemble_host(
        request,
        discovery,
        discovered_plugins,
        (replay_preflight, replay_guard),
        redactor,
        hooks,
    )
    .await
}

async fn assemble_host(
    request: RunRequest,
    discovery: PromptDiscovery,
    discovered_plugins: DiscoveredPlugins,
    replay: (Option<journal::ReplayPreflight>, Option<JournalPathGuard>),
    redactor: Redactor,
    hooks: SharedHooks,
) -> Result<(Arc<Host>, ExecEnv), HostFailure> {
    let offline = request.model.offline;
    let mut warnings = discovery.warnings.clone();
    warnings.extend(discovered_plugins.warnings.clone());
    let raw_model = hooks.runtime.default_model(&request.model);
    let jstate = match prepare_journal_state(
        &request,
        &discovery,
        raw_model.as_deref(),
        replay.0,
        replay.1,
        &hooks.runtime,
    ) {
        Ok((state, j_warns)) => {
            warnings.extend(j_warns);
            state
        }
        Err(kind) => {
            return Err(HostFailure::new(
                kind,
                redactor,
                discovery.prompt_display,
                offline,
            ));
        }
    };

    let searched_plugin_dirs = hooks
        .runtime
        .current_application()
        .map_or(discovered_plugins.searched_dirs, |app| {
            app.searched_dirs.clone()
        });
    let runtime = hooks.runtime.clone();
    let origin = request.origin.clone();
    let (host, plugins) = match tokio::task::spawn_blocking(move || {
        if let Some(app) = runtime.current_application() {
            let host = if let Origin::Workspace(ws) = origin {
                ws.execution_host(offline).map_err(|err| vec![err])?
            } else {
                app.execution_host(offline).map_err(|err| vec![err])?
            };
            return Ok((host, app.approved.clone()));
        }
        let selection = Selection::new(discovered_plugins.files, discovered_plugins.load_builtins)?;
        runtime.host_for_policy(&selection, !offline)
    })
    .await
    {
        Ok(Ok(pair)) => pair,
        Ok(Err(errors)) => {
            return Err(HostFailure::new(
                plugin_failure(errors, Some(&discovery)),
                redactor,
                discovery.prompt_display,
                offline,
            ));
        }
        Err(join_err) => {
            let err = make_failure_error(
                ErrorCode::Internal,
                format!("host initialization failed: {join_err}"),
            );
            return Err(HostFailure::new(
                HostError::Runtime {
                    error: Box::new(with_fact(err, ErrorFact::Reason, "host_init")),
                    notes: Vec::new(),
                    extra_facts: Vec::new(),
                },
                redactor,
                discovery.prompt_display,
                offline,
            ));
        }
    };

    warnings.extend_from_slice(&plugins.warnings);
    let assets = PreparedAssets {
        discovery,
        plugins,
        searched_plugin_dirs,
        warnings,
        raw_model,
    };
    Ok((
        host,
        ExecEnv {
            request,
            assets,
            jstate,
            redactor,
            hooks,
        },
    ))
}

// Aborting the execution future skips the normal wait, but the last Host
// reference must still be released off the async worker.
struct ExecutionHost(Option<Arc<Host>>);

impl Drop for ExecutionHost {
    fn drop(&mut self) {
        if let Some(host) = self.0.take() {
            drop(plugin_sets::retire(host));
        }
    }
}

async fn wait_for_release(task: tokio::task::JoinHandle<()>, mode: HostDropMode) {
    match mode {
        HostDropMode::WaitGracefully => {
            let _ = task.await;
        }
        HostDropMode::BoundedTimeout => {
            let _ = tokio::time::timeout(DROP_GRACE_WINDOW, task).await;
        }
    }
}

async fn discover_all(
    installed: bool,
    prompt: Option<PathBuf>,
    archived: Option<PromptDiscovery>,
    include_dirs: Vec<PathBuf>,
    plugins: PluginOptions,
) -> Result<(PromptDiscovery, DiscoveredPlugins), HostError> {
    tokio::task::spawn_blocking(move || {
        let discovery = match archived {
            Some(graph) => graph,
            None => AgentPromptFinder::discover(&prompt.unwrap_or_default(), &include_dirs)
                .map_err(|error| HostError::Parse {
                    error: Box::new(error),
                    notes: Vec::new(),
                    extra_facts: Vec::new(),
                })?,
        };
        if installed {
            return Ok((
                discovery,
                DiscoveredPlugins {
                    files: Vec::new(),
                    searched_dirs: Vec::new(),
                    warnings: Vec::new(),
                    load_builtins: false,
                },
            ));
        }
        let discovered = discover_plugins(&PluginSearchConfig {
            prompt_dir: None,
            cli_dirs: plugins.dirs,
            cli_files: plugins.files,
            user_dir: default_user_plugin_dir(),
            system_dir: sys::default_system_plugin_dir(),
            allow_user_dir: !plugins.no_user && !plugins.no_default,
            allow_system_dir: !plugins.no_system && !plugins.no_default,
            allow_builtins: !plugins.no_default,
        })
        .map_err(|error| HostError::Plugin {
            error: Box::new(error),
            notes: Vec::new(),
            extra_facts: Vec::new(),
        })?;
        Ok((discovery, discovered))
    })
    .await
    .map_err(|join_err| HostError::Runtime {
        error: Box::new(with_fact(
            make_failure_error(
                ErrorCode::Internal,
                format!("discovery task failed: {join_err}"),
            ),
            ErrorFact::Reason,
            "host_init",
        )),
        notes: Vec::new(),
        extra_facts: Vec::new(),
    })?
}

fn prepare_journal_state(
    request: &RunRequest,
    discovery: &PromptDiscovery,
    raw_model: Option<&str>,
    replay_preflight: Option<journal::ReplayPreflight>,
    replay_guard: Option<JournalPathGuard>,
    runtime: &SharedRuntime,
) -> Result<(JournalState, Vec<String>), HostError> {
    let Some(jpath) = request
        .journal
        .journal
        .as_deref()
        .filter(|_| !request.check)
    else {
        return Ok((JournalState::default(), Vec::new()));
    };
    let pre_parsed = Prompt::parse(&*discovery.finder, &discovery.entry_name)
        .and_then(|prompt| {
            prompt.check_version()?;
            Ok(Arc::new(prompt))
        })
        .map_err(|error| enrich_parse_error(error, discovery, &[], &[]))?;

    let resolved_args = resolve_run_args(
        &pre_parsed,
        request.input.as_ref(),
        replay_preflight
            .as_ref()
            .map(|pre| pre.fallback_args.as_str()),
        OmittedArgsPolicy::Validate,
    )
    .map_err(|error| enrich_parse_error(error, discovery, &[], &[]))?;

    precedence::scope_roles_for_prompt(
        &request.model.role_models,
        &request.model.workspace_roles,
        pre_parsed.model_requirements(),
    )
    .map_err(|error| enrich_parse_error(error, discovery, &[], &[]))?;

    let path_guard = if replay_guard.is_some() {
        replay_guard
    } else {
        Some(
            runtime
                .acquire_journal_path(jpath)
                .map_err(|source| HostError::Journal {
                    code: "journal.in_use",
                    source: Box::new(source),
                })?,
        )
    };

    let launch = Launch {
        prompt: discovery.prompt_display.clone(),
        args: resolved_args.clone(),
        model: raw_model.map(str::to_owned),
    };
    let playback = replay_preflight.as_ref().is_some_and(|p| p.playback);
    let opened = journal::start_or_fork_session(
        jpath,
        replay_preflight,
        launch,
        request.journal.stop.clone(),
    )?;

    Ok((
        JournalState {
            durable_path: (jpath.as_os_str() != ":memory:").then(|| jpath.to_path_buf()),
            handle: Some(opened.journal),
            session: Some(opened.session),
            playback,
            pinned: opened.pinned,
            abandon_pending: false,
            prepared: Some((pre_parsed, resolved_args)),
            _path_guard: path_guard,
        },
        opened.warnings,
    ))
}

async fn execute_with_host(
    host: &Arc<Host>,
    mut env: ExecEnv,
) -> (Result<RunOutcome, HostFailure>, HostDropMode) {
    let prompt_display = env.assets.discovery.prompt_display.clone();
    let offline = env.request.model.offline;
    let fail = |kind: HostError, redactor: Redactor| {
        (
            Err(HostFailure::new(
                kind,
                redactor,
                prompt_display.clone(),
                offline,
            )),
            HostDropMode::WaitGracefully,
        )
    };

    let (parsed, args_json) = match prepare_prompt(host, &mut env).await {
        Ok(pair) => pair,
        Err(kind) => return fail(kind, env.redactor),
    };
    let included_prompts = parsed.linked().count();

    if env.request.check {
        return (
            Ok(RunOutcome::CheckPassed {
                prompt_name: env.assets.discovery.entry_name,
                included_prompts,
                plugins_loaded: env.assets.plugins.active.len(),
                warnings: env.assets.warnings,
            }),
            HostDropMode::WaitGracefully,
        );
    }

    let (setup, recorder) =
        match build_run_setup(host, &mut env, &parsed, included_prompts, args_json).await {
            Ok(pair) => pair,
            Err(kind) => return fail(kind, env.redactor),
        };

    drive_and_finalize(host, parsed, setup, recorder, env).await
}

async fn prepare_prompt(
    host: &Arc<Host>,
    env: &mut ExecEnv,
) -> Result<(Arc<Prompt>, String), HostError> {
    let assets = &env.assets;
    let diagnostic = |error| {
        enrich_parse_error(
            error,
            &assets.discovery,
            &assets.searched_plugin_dirs,
            &collect_pack_fqns(host),
        )
    };
    // A recording must execute the exact graph used to validate its launch arguments.
    if let Some((prompt, args)) = env.jstate.prepared.take() {
        host.check_prompt(&prompt).map_err(diagnostic)?;
        return Ok((prompt, args));
    }
    let parse_host = Arc::clone(host);
    let parse_name = assets.discovery.entry_name.clone();
    let finder = Arc::clone(&assets.discovery.finder);
    let parsed_result =
        tokio::task::spawn_blocking(move || parse_host.parse_with(&*finder, &parse_name))
            .await
            .map_err(|join_err| HostError::Runtime {
                error: Box::new(with_fact(
                    make_failure_error(
                        ErrorCode::Internal,
                        format!("prompt parse task failed: {join_err}"),
                    ),
                    ErrorFact::Reason,
                    "host_parse",
                )),
                notes: Vec::new(),
                extra_facts: Vec::new(),
            })?;
    let parsed = parsed_result.map_err(diagnostic)?;
    let policy = if env.request.check {
        OmittedArgsPolicy::AllowEmpty
    } else {
        OmittedArgsPolicy::Validate
    };
    let args =
        resolve_run_args(&parsed, env.request.input.as_ref(), None, policy).map_err(diagnostic)?;
    Ok((parsed, args))
}

fn run_resources_override(
    env: &ExecEnv,
    routing: &live::Routing,
) -> Result<Option<runvil_harness::harness::HostResources>, Error> {
    if env
        .hooks
        .runtime
        .current_application()
        .is_some_and(|app| app.live)
    {
        return Ok(None);
    }
    let offline = env.request.model.offline
        || env
            .hooks
            .runtime
            .current_application()
            .is_some_and(|app| !app.live);
    routing.resources(offline).map(Some)
}

fn scope_env_roles(env: &mut ExecEnv, parsed: &Prompt) -> Result<(), HostError> {
    let scoped = precedence::scope_roles_for_prompt(
        &env.request.model.role_models,
        &env.request.model.workspace_roles,
        parsed.model_requirements(),
    )
    .map_err(|error| enrich_parse_error(error, &env.assets.discovery, &[], &[]))?;
    env.request.model.role_models = scoped.request_roles;
    env.request.model.workspace_roles = scoped.workspace_roles;
    Ok(())
}

async fn build_run_setup(
    host: &Host,
    env: &mut ExecEnv,
    parsed: &Prompt,
    included_prompts: usize,
    args_json: String,
) -> Result<(RunSetup, Option<Arc<TraceRecorder>>), HostError> {
    let vfs = live::vfs(env)
        .map_err(|error| enrich_parse_error(error, &env.assets.discovery, &[], &[]))?;
    scope_env_roles(env, parsed)?;
    let routing = live::Routing::new(env).await.map_err(|error| {
        if error.code == ErrorCode::Canceled {
            return HostError::Interrupted { signal: "CANCEL" };
        }
        let packs = collect_pack_fqns(host);
        enrich_parse_error(
            error,
            &env.assets.discovery,
            &env.assets.searched_plugin_dirs,
            &packs,
        )
    })?;

    // Keep installed application resources when startup was live.
    let resources = run_resources_override(env, &routing)
        .map_err(|error| plugin_failure(vec![error], Some(&env.assets.discovery)))?;
    env.hooks.check_cancel()?;
    if let Some(session) = &env.jstate.session {
        let metadata = metadata::snapshot(env);
        session
            .set_metadata(metadata)
            .map_err(|source| HostError::Journal {
                code: "journal.metadata_failed",
                source: Box::new(source),
            })?;
    }
    env.hooks.check_cancel()?;
    let trace_recorder = open_trace_recorder(
        env,
        parsed.frontmatter().name(),
        included_prompts,
        routing.trace_origin(),
    )
    .map_err(|error| HostError::Runtime {
        error: Box::new(error),
        notes: Vec::new(),
        extra_facts: Vec::new(),
    })?;

    let trace = trace_recorder
        .as_ref()
        .map(|rec| rec.clone() as Arc<dyn RecordObserver>);
    let observer = match (&env.hooks.progress, trace) {
        (Some(progress), trace) => Some(Arc::new(ProgressObserver::new(
            trace,
            progress.clone(),
            env.redactor.clone(),
        )) as Arc<dyn RecordObserver>),
        (None, Some(trace)) => Some(trace),
        (None, None) => None,
    };
    if let Some(session) = &env.jstate.session {
        if let Some(observer) = &observer {
            session.set_observer(Arc::clone(observer));
        }
        if let Some(rec) = &trace_recorder {
            let rec = Arc::clone(rec);
            session.on_admit(move |run, meta| rec.activate(run, meta));
        }
    }
    let setup = routing.setup(env.jstate.session.as_ref(), args_json);
    let setup = match (&env.jstate.session, observer) {
        (None, Some(observer)) => setup.observe(observer),
        _ => setup,
    };
    let setup = if env.request.model.offline || env.jstate.playback {
        setup.live_services(Arc::new(workspace::Offline))
    } else {
        setup
    };
    let setup = match vfs {
        Some(files) => setup.vfs(files),
        None => setup,
    };
    let setup = if let Some(progress) = env.hooks.progress.clone() {
        let redactor = env.redactor.clone();
        setup.tool_output(move |id, text| progress.tool_output(id.get(), text, &redactor))
    } else {
        setup
    };
    let setup = match resources {
        Some(resources) => setup.resources(resources),
        None => setup,
    };
    let workspace_limit = match &env.request.origin {
        Origin::Workspace(ws) => ws.info().max_concurrency,
        _ => None,
    };
    let limit = env
        .request
        .max_concurrency
        .into_iter()
        .chain(workspace_limit)
        .min();
    let setup = apply_max_concurrency(setup, limit);
    Ok((setup, trace_recorder))
}

fn apply_max_concurrency(setup: RunSetup, max_concurrency: Option<NonZeroUsize>) -> RunSetup {
    match max_concurrency {
        Some(max) => {
            let mut limits = setup.limits;
            limits.max_concurrency = max;
            setup.limits(limits)
        }
        None => setup,
    }
}

async fn drive_and_finalize(
    host: &Arc<Host>,
    parsed: Arc<Prompt>,
    setup: RunSetup,
    trace_recorder: Option<Arc<TraceRecorder>>,
    mut env: ExecEnv,
) -> (Result<RunOutcome, HostFailure>, HostDropMode) {
    let prompt_display = env.assets.discovery.prompt_display.clone();
    let offline = env.request.model.offline;
    let harness = Harness::new(Arc::clone(host), parsed, setup);
    let control = harness.control();

    let timeout = env
        .request
        .timeout
        .map(|secs| Duration::from_secs(secs.get()));
    let report_result = match worker::drive(
        harness.run(),
        control,
        timeout,
        env.hooks.cancel.take(),
        env.hooks.caller_drop.take(),
    )
    .await
    {
        Ok(result) => result,
        Err((cause, grace)) => {
            return handle_cancel(cause, grace.as_ref(), trace_recorder.as_ref(), env);
        }
    };

    let report = match report_result {
        Ok(report) => report,
        Err(error) => {
            if recording_interrupted(&error, &env.jstate) {
                let reason = env.redactor.redact_str(&error.message);
                env.jstate.abandon(&reason);
            }
            let kind = enrich_runtime_error(error, host, &env.assets);
            return (
                Err(
                    HostFailure::new(kind, env.redactor, prompt_display, offline)
                        .with_recording(&env.jstate),
                ),
                HostDropMode::WaitGracefully,
            );
        }
    };

    for warning in &mut env.assets.warnings {
        *warning = env.redactor.redact_str(warning).into_owned();
    }
    let outcome = finalize_report(report, host, &env.request, env.assets, &env.jstate).await;
    let mapped = outcome.map_err(|kind| {
        HostFailure::new(kind, env.redactor, prompt_display, offline).with_recording(&env.jstate)
    });
    (mapped, HostDropMode::WaitGracefully)
}

fn recording_interrupted(error: &Error, jstate: &JournalState) -> bool {
    error.code == ErrorCode::RecorderFailed
        && jstate.session.as_ref().and_then(Session::run_id).is_some()
}

fn handle_cancel(
    cause: CancelCause,
    grace: Option<&Result<RunReport, Error>>,
    trace_recorder: Option<&Arc<TraceRecorder>>,
    mut env: ExecEnv,
) -> (Result<RunOutcome, HostFailure>, HostDropMode) {
    let prompt_display = env.assets.discovery.prompt_display;
    let offline = env.request.model.offline;
    if let Some(recorder) = trace_recorder {
        let reason = match cause {
            CancelCause::Timeout(_) => "timeout",
            CancelCause::Signal(name) => name,
        };
        recorder.emit_forced_cancel(reason);
    }
    let (kind, abandon_msg) = match cause {
        CancelCause::Timeout(seconds) => (
            HostError::TimedOut { seconds },
            format!("run exceeded wall-clock timeout of {seconds}s and was canceled"),
        ),
        CancelCause::Signal(signal) => (
            HostError::Interrupted { signal },
            format!("run canceled by {signal}"),
        ),
    };
    if grace.is_none()
        || matches!(grace, Some(Err(error)) if recording_interrupted(error, &env.jstate))
    {
        env.jstate.abandon(&abandon_msg);
    }
    let drop_mode = if grace.is_some() {
        HostDropMode::WaitGracefully
    } else {
        HostDropMode::BoundedTimeout
    };
    (
        Err(
            HostFailure::new(kind, env.redactor, prompt_display, offline)
                .with_recording(&env.jstate),
        ),
        drop_mode,
    )
}

async fn finalize_report(
    report: RunReport,
    host: &Host,
    request: &RunRequest,
    mut assets: PreparedAssets,
    jstate: &JournalState,
) -> Result<RunOutcome, HostError> {
    if jstate.checkpoint_pending() {
        assets.warnings.push(CHECKPOINT_PENDING.into());
    }
    if let Some(ref session) = jstate.session
        && let Some(hit) = session.breakpoint_hit()
    {
        let run_id = report.run_id;
        let pause_cutoff = usize::try_from(hit.pause_seq).ok();
        let (dumped_dir, dumped_files) = journal::maybe_dump_store(
            jstate.handle.as_ref(),
            run_id,
            pause_cutoff,
            request.journal.dump_store.as_deref(),
        )?;
        let (parent_run_id, replayed_records) = jstate
            .handle
            .as_ref()
            .and_then(|journal| journal.run_info(run_id).ok())
            .map_or((None, 0), |info| {
                (info.parent_run_id, info.replayed_records)
            });
        return Ok(RunOutcome::Paused {
            run_id,
            parent_run_id,
            replayed_records,
            hit,
            dumped_dir,
            dumped_files,
            warnings: assets.warnings,
        });
    }

    let recorded_run_id = jstate.session.as_ref().and_then(Session::run_id);
    let output = match report.result {
        Ok(output) => output,
        Err(error) => {
            // Documented best-effort store export on runtime failure so the primary
            // runtime error is always surfaced cleanly.
            if let Some(run_id) = recorded_run_id {
                let _ = journal::maybe_dump_store(
                    jstate.handle.as_ref(),
                    run_id,
                    None,
                    request.journal.dump_store.as_deref(),
                );
            }
            return Err(enrich_runtime_error(error, host, &assets));
        }
    };

    let (dumped_dir, dumped_files, usage) =
        if let (Some(journal), Some(run_id)) = (jstate.handle.as_ref(), recorded_run_id) {
            let (dir, files) = journal::maybe_dump_store(
                Some(journal),
                run_id,
                None,
                request.journal.dump_store.as_deref(),
            )?;
            let usage = journal
                .usage_report(run_id, None, None)
                .ok()
                .map(|rep| rep.totals);
            (dir, files, usage)
        } else {
            (None, 0, None)
        };

    let output = if let Some(output_path) = &request.output {
        output::write_output_atomic_async(output_path.clone(), output)
            .await
            .map_err(|error| HostError::Runtime {
                error: Box::new(error),
                notes: Vec::new(),
                extra_facts: Vec::new(),
            })?;
        None
    } else {
        Some(output)
    };

    Ok(RunOutcome::Completed {
        output,
        run_id: recorded_run_id,
        usage,
        dumped_dir,
        dumped_files,
        warnings: assets.warnings,
    })
}

fn open_trace_recorder(
    env: &ExecEnv,
    prompt_name: &str,
    included_prompts: usize,
    model_origin: Option<String>,
) -> Result<Option<Arc<TraceRecorder>>, Error> {
    let Some(target) = env.request.trace.as_ref() else {
        return Ok(None);
    };
    let active_plugins = &env.assets.plugins.active;
    let plugins = active_plugins
        .iter()
        .map(|plugin| format!("{}@{}", plugin.name(), plugin.version()))
        .collect::<Vec<_>>();
    let header = TraceRunHeader {
        prompt: env.assets.discovery.prompt_display.clone(),
        model_origin,
        offline: env.request.model.offline,
        plugins,
    };
    let recorder = TraceRecorder::open(
        target,
        env.redactor.clone(),
        header,
        env.jstate.session.is_some(),
    )?;
    for plugin in active_plugins {
        recorder.emit_plugin_loaded(plugin.name(), plugin.version(), plugin.source())?;
    }
    recorder.emit_prompt_parsed(
        &env.assets.discovery.prompt_display,
        prompt_name,
        included_prompts,
    )?;
    Ok(Some(Arc::new(recorder)))
}

fn resolve_run_args(
    prompt: &Prompt,
    input: Option<&InputSource>,
    fallback_args: Option<&str>,
    policy: OmittedArgsPolicy,
) -> Result<String, Error> {
    if input.is_none()
        && let Some(raw_json) = fallback_args
    {
        return args::resolve_args(
            prompt,
            Some(&InputSource::Inline(raw_json.to_owned())),
            policy,
        );
    }
    args::resolve_args(prompt, input, policy)
}

fn plugin_failure(errors: Vec<Error>, discovery: Option<&PromptDiscovery>) -> HostError {
    let mut failures = errors.into_iter();
    let mut primary = failures
        .next()
        .unwrap_or_else(|| Error::specific(ErrorCode::Internal, "missing plugin error"));
    if let Some(discovery) = discovery {
        resolve_error_file_in_place(&mut primary, &discovery.finder.to_prompt_paths());
    }
    let mut notes = Vec::new();
    if let Some(path) = primary.facts.get(&ErrorFact::Path).and_then(Value::as_str) {
        notes.push(("plugin", path.to_owned()));
    }
    for extra in failures {
        notes.push(("additional_plugin_error", extra.message));
    }
    HostError::Plugin {
        error: Box::new(primary),
        notes,
        extra_facts: Vec::new(),
    }
}

fn enrich_parse_error(
    mut error: Error,
    discovery: &PromptDiscovery,
    searched_plugin_dirs: &[PathBuf],
    installed_packs: &[String],
) -> HostError {
    if error.code == ErrorCode::UnsupportedVersion
        && let Some(at) = &error.at
    {
        error.facts.insert(ErrorFact::Path, at.file.clone().into());
    }
    let prompt_paths = discovery.finder.to_prompt_paths();
    resolve_error_file_in_place(&mut error, &prompt_paths);

    let is_missing_include = error.code == ErrorCode::NotFound
        && error.at.is_some()
        && error.facts.contains_key(&ErrorFact::Name);
    let mut notes = Vec::new();
    let mut extra_facts = Vec::new();

    if is_missing_include && !discovery.searched_dirs.is_empty() {
        let searched = discovery
            .searched_dirs
            .iter()
            .map(|dir| dir.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(", ");
        notes.push(("searched", searched));
    }

    append_pack_notes(
        &error,
        searched_plugin_dirs,
        installed_packs,
        &mut notes,
        &mut extra_facts,
    );

    HostError::Parse {
        error: Box::new(error),
        notes,
        extra_facts,
    }
}

fn enrich_runtime_error(error: Error, host: &Host, assets: &PreparedAssets) -> HostError {
    let mut error = error;
    let prompt_paths = assets.discovery.finder.to_prompt_paths();
    resolve_error_file_in_place(&mut error, &prompt_paths);

    let installed_packs = collect_pack_fqns(host);
    let mut notes = Vec::new();
    let mut extra_facts = Vec::new();
    append_pack_notes(
        &error,
        &assets.searched_plugin_dirs,
        &installed_packs,
        &mut notes,
        &mut extra_facts,
    );
    HostError::Runtime {
        error: Box::new(error),
        notes,
        extra_facts,
    }
}

fn append_pack_notes(
    error: &Error,
    searched_plugin_dirs: &[PathBuf],
    installed_packs: &[String],
    notes: &mut Vec<(&'static str, String)>,
    extra_facts: &mut Vec<(&'static str, Value)>,
) {
    let show = !installed_packs.is_empty()
        && ((error.code == ErrorCode::RequirementsUnmet
            && error.facts.get(&ErrorFact::Reason).and_then(Value::as_str)
                == Some("packs_unavailable"))
            || error.code == ErrorCode::UnboundTool);
    if !show {
        return;
    }
    extra_facts.push((
        "installed_packs",
        Value::Array(installed_packs.iter().cloned().map(Value::String).collect()),
    ));
    notes.push(("installed_packs", installed_packs.join(", ")));

    if !searched_plugin_dirs.is_empty() {
        let dirs: Vec<String> = searched_plugin_dirs
            .iter()
            .map(|dir| dir.to_string_lossy().into_owned())
            .collect();
        let joined = dirs.join(", ");
        extra_facts.push((
            "searched_plugin_dirs",
            Value::Array(dirs.into_iter().map(Value::String).collect()),
        ));
        notes.push(("searched_plugin_dirs", joined));
    }
}

fn resolve_error_file_in_place(error: &mut Error, prompt_paths: &BTreeMap<String, PathBuf>) {
    if let Some(at) = &mut error.at
        && let Some(resolved) = prompt_paths.get(&at.file)
    {
        at.file = resolved.to_string_lossy().into_owned();
    }
}

fn parse_failure(
    error: Error,
    redactor: Redactor,
    prompt_display: String,
    offline: bool,
) -> HostFailure {
    HostFailure::new(
        HostError::Parse {
            error: Box::new(error),
            notes: Vec::new(),
            extra_facts: Vec::new(),
        },
        redactor,
        prompt_display,
        offline,
    )
}

fn collect_pack_fqns(host: &Host) -> Vec<String> {
    host.packs().map(|pack| pack.fqn.to_string()).collect()
}

fn build_vfs(workdir: &Path) -> Result<VfsRef, Error> {
    let backend = RealBackend::rooted(workdir).map_err(|vfs_err| {
        let err = make_failure_error(
            ErrorCode::InvalidPath,
            format!("invalid --workdir {}: {vfs_err}", workdir.display()),
        );
        let err = with_fact(err, ErrorFact::Path, workdir.to_string_lossy().into_owned());
        with_fact(err, ErrorFact::Reason, "workdir_invalid")
    })?;
    Ok(VfsRef::builder().mount("/", backend).build())
}

#[cfg(test)]
mod tests {
    use std::fs;

    use runvil_harness_journal::{ForkPoint, StopCondition};
    use serde_json::json;
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn pack_notes_require_a_positive_reason() {
        for reason in [
            None,
            Some("model_absent"),
            Some("model_requirements"),
            Some("user_required"),
            Some("packs_unavailable"),
        ] {
            let mut error = Error::specific(ErrorCode::RequirementsUnmet, "refused");
            if let Some(reason) = reason {
                error.facts.insert(ErrorFact::Reason, reason.into());
            }
            let mut facts = Vec::new();
            let mut notes = Vec::new();
            append_pack_notes(&error, &[], &["acme/demo".into()], &mut notes, &mut facts);
            assert_eq!(!facts.is_empty(), reason == Some("packs_unavailable"));
            assert_eq!(!notes.is_empty(), reason == Some("packs_unavailable"));
        }
    }

    #[tokio::test]
    async fn journal_uses_the_graph_that_validated_its_arguments() {
        let dir = TempDir::new().unwrap();
        let prompt = dir.path().join("test.md");
        fs::write(
            &prompt,
            "---\nname: test\ndescription: Test\nrunvil: 0\n---\n",
        )
        .unwrap();
        let mut request = test_request(prompt.clone());
        request.model.offline = true;
        request.journal.journal = Some(dir.path().join("test.db"));
        let hooks = SharedHooks {
            runtime: SharedRuntime::new(),
            cancel: None,
            caller_drop: None,
            progress: None,
        };
        let redactor = request_redactor(&request, &hooks);
        let (host, mut env) = prepare_host_and_env(request, hooks, redactor)
            .await
            .unwrap();
        let original = Arc::clone(&env.jstate.prepared.as_ref().unwrap().0);
        fs::write(&prompt, "changed after argument validation").unwrap();
        let (parsed, _) = prepare_prompt(&host, &mut env).await.unwrap();
        assert!(Arc::ptr_eq(&original, &parsed));
    }

    #[tokio::test]
    async fn unbound_runtime_tool_keeps_structured_plugin_facts() {
        let dir = TempDir::new().unwrap();
        let prompt = dir.path().join("test.md");
        fs::write(
            &prompt,
            "---\nname: test\ndescription: Test\nrunvil: 0\n---\n",
        )
        .unwrap();
        let mut request = test_request(prompt);
        request.model.offline = true;
        request.plugins.dirs.push(dir.path().into());
        let hooks = SharedHooks {
            runtime: SharedRuntime::new(),
            cancel: None,
            caller_drop: None,
            progress: None,
        };
        let redactor = request_redactor(&request, &hooks);
        let (host, env) = prepare_host_and_env(request, hooks, redactor)
            .await
            .unwrap();
        let error = Error::specific(ErrorCode::UnboundTool, "missing tool");
        let kind = enrich_runtime_error(error, &host, &env.assets);
        let failure = HostFailure::new(kind, env.redactor, "test.md".into(), true);
        let diag = crate::Diagnostic::from_host_failure(&failure);
        let payload = diag.to_json_value(failure.redactor());
        assert_eq!(
            payload["facts"]["installed_packs"],
            json!(collect_pack_fqns(&host))
        );
        assert!(!env.assets.searched_plugin_dirs.is_empty());
        assert_eq!(
            payload["facts"]["searched_plugin_dirs"],
            json!(env.assets.searched_plugin_dirs)
        );
        assert!(
            diag.render_text(failure.redactor())
                .contains("installed_packs: ")
        );
    }

    #[tokio::test]
    async fn runs_model_free_prompt_with_inline_input_and_check_mode() {
        let temp = TempDir::new().unwrap();
        let prompt = temp.path().join("diligence.md");
        fs::write(
            &prompt,
            "---\nname: diligence\ndescription: Echo input\nrunvil: 0\n---\n\n## Answer\n\n```lua\nreturn 'Target: ' .. args.text\n```\n",
        )
        .unwrap();

        let mut check_req = test_request(prompt.clone());
        check_req.check = true;
        check_req.input = Some(InputSource::Inline(String::from("Alphabet Inc.")));
        let checked = execute(check_req).await.unwrap();
        assert_eq!(
            checked,
            RunOutcome::CheckPassed {
                prompt_name: String::from("diligence.md"),
                included_prompts: 0,
                plugins_loaded: 6,
                warnings: Vec::new(),
            }
        );

        let mut run_req = test_request(prompt);
        run_req.model.offline = true;
        run_req.input = Some(InputSource::Inline(String::from("Alphabet Inc.")));
        let ran = execute(run_req).await.unwrap();
        assert_eq!(
            ran,
            RunOutcome::Completed {
                output: Some(String::from("Target: Alphabet Inc.")),
                run_id: None,
                usage: None,
                dumped_dir: None,
                dumped_files: 0,
                warnings: Vec::new(),
            }
        );
    }

    #[tokio::test]
    async fn scoped_runs_isolate_root_linked_prompts_workdirs_and_journals() {
        let temp = TempDir::new().unwrap();
        let runtime = SharedRuntime::new().open_host_scope();
        let run = |name: &'static str| {
            let dir = temp.path().join(name);
            fs::create_dir(&dir).unwrap();
            let prompt = dir.join("main.md");
            fs::write(&prompt, format!(
                "---\nname: main\ndescription: Main\nrunvil: 0\nuses: [std]\nprompts: [worker.md]\n---\n\n\
                 ## Run\n\n```lua\nlocal child = execute('worker.md', {{}})\nlocal text = tools.call('std/read', {{ path = '/note.txt' }})\nreturn '{name}:' .. child .. ':' .. text\n```\n"
            )).unwrap();
            fs::write(dir.join("worker.md"), format!(
                "---\nname: worker\ndescription: Worker\nrunvil: 0\n---\n\n## Run\n\n```lua\nreturn '{name}'\n```\n"
            )).unwrap();
            fs::write(dir.join("note.txt"), name).unwrap();
            let mut req = test_request(prompt);
            req.model.offline = true;
            req.journal.journal = Some(dir.join("journal.db"));
            req.workdir = Some(dir);
            let runtime = runtime.clone();
            async move {
                let journal = req.journal.journal.clone();
                let RunOutcome::Completed {
                    output,
                    run_id: Some(id),
                    ..
                } = execute_shared(req, &runtime, RunCancel::new(), None)
                    .await
                    .unwrap()
                else {
                    panic!("expected recorded completion");
                };
                assert_eq!(output.unwrap(), format!("{name}:{name}:{name}"));
                let query = crate::inspect::InspectQuery::summary(id, journal);
                let summary = crate::inspect::inspect_run_json(&query, &Redactor::default())
                    .await
                    .unwrap();
                assert_eq!(summary["usage"]["tool_calls"], 1);
            }
        };
        tokio::join!(run("left"), run("right"));
    }

    #[tokio::test]
    async fn help_check_retry_and_active_run_share_an_owner_but_not_credentials() {
        if !routing_tests::isolated_test(
            "runner::tests::help_check_retry_and_active_run_share_an_owner_but_not_credentials",
            &[],
        ) {
            return;
        }
        let temp = TempDir::new().unwrap();
        let prompt = temp.path().join("search.md");
        fs::write(
            &prompt,
            "---\nname: search\ndescription: Search\nrunvil: 0\nuses: [web]\n---\n\n\
             ## Run\n\n```lua\nreturn tools.call('web/search', { query = 'local' })\n```\n",
        )
        .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut req = test_request(prompt);
        req.model.endpoints = runvil_host::keys::KeyStore::in_memory()
            .resolver()
            .environment_only()
            .with_environment(|_| None)
            .resolve()
            .unwrap()
            .endpoints;
        req.model.model = Some("unsloth/unused".into());
        req.model.stored_brave_url =
            Some(format!("http://{}/res/v1", listener.local_addr().unwrap()));
        let app = SharedRuntime::new();
        let scope = app.open_host_scope();
        let other = app.open_host_scope();
        let help = scope
            .render_help(&req.plugins, &[String::from("web/search")])
            .unwrap();
        assert!(help.contains("web/search"));
        req.check = true;
        scope.execute(req.clone()).await.unwrap();
        req.check = false;

        let brave = async {
            use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

            for key in ["bad", "first", "second"] {
                let (stream, _) = listener.accept().await.unwrap();
                let mut reader = BufReader::new(stream);
                let mut headers = String::new();
                while !headers.ends_with("\r\n\r\n") {
                    assert_ne!(reader.read_line(&mut headers).await.unwrap(), 0);
                }
                let headers = headers.to_ascii_lowercase();
                assert!(headers.contains(&format!("x-subscription-token: {key}\r\n")));
                assert!(!headers.contains("authorization:"));
                assert!(headers.starts_with("get /res/v1/web/search?"));
                assert!(headers.contains("q=local"));
                let (status, body) = if key == "bad" {
                    ("401 Unauthorized", json!({"error": {"message": "retry"}}))
                } else {
                    if key == "second" {
                        scope.close_host_scope();
                    }
                    (
                        "200 OK",
                        json!({"web":{"results":[{"url":"https://example.org", "title":key,"description":"ok"}]}}),
                    )
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.to_string().len()
                );
                reader
                    .get_mut()
                    .write_all(response.as_bytes())
                    .await
                    .unwrap();
            }
        };
        let exercise = async {
            req.model.brave_key = Some(String::from("bad"));
            assert!(scope.execute(req.clone()).await.is_err());
            for key in ["first", "second"] {
                req.model.brave_key = Some(key.to_owned());
                let RunOutcome::Completed {
                    output: Some(text), ..
                } = scope.execute(req.clone()).await.unwrap()
                else {
                    panic!("expected search output");
                };
                assert!(text.contains(key));
            }
            req.check = true;
            assert!(scope.execute(req.clone()).await.is_err());
            other.execute(req).await.unwrap();
        };
        tokio::time::timeout(Duration::from_secs(15), async {
            tokio::join!(brave, Box::pin(exercise));
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn resolves_include_dirs_in_cli_priority_order_with_duplicate_warning() {
        let temp = TempDir::new().unwrap();
        let dir = temp.path();
        let entry_dir = dir.join("entry");
        let first_inc = dir.join("inc1");
        let second_inc = dir.join("inc2");
        for sub in [&entry_dir, &first_inc, &second_inc] {
            fs::create_dir_all(sub).unwrap();
        }

        fs::write(
            first_inc.join("worker.md"),
            "---\nname: worker\ndescription: First\nrunvil: 0\n---\n\n## Run\n\n```lua\nreturn 'from-first'\n```\n",
        )
        .unwrap();
        fs::write(
            second_inc.join("worker.md"),
            "---\nname: worker\ndescription: Second\nrunvil: 0\n---\n\n## Run\n\n```lua\nreturn 'from-second'\n```\n",
        )
        .unwrap();
        let main = entry_dir.join("main.md");
        fs::write(
            &main,
            "---\nname: main\ndescription: Main\nrunvil: 0\nprompts: [worker.md]\n---\n\n## Run\n\n```lua\nreturn execute('worker.md', {})\n```\n",
        )
        .unwrap();

        let mut req = test_request(main);
        req.model.offline = true;
        req.include_dirs = vec![first_inc.clone(), second_inc.clone()];
        let RunOutcome::Completed {
            output, warnings, ..
        } = execute(req).await.unwrap()
        else {
            panic!("expected Completed");
        };
        assert_eq!(output, Some(String::from("from-first")));
        assert_eq!(
            warnings,
            vec![format!(
                "duplicate prompt \"worker.md\" found in {}; using {}",
                second_inc.to_string_lossy(),
                first_inc.to_string_lossy(),
            )]
        );
    }

    #[tokio::test]
    async fn streams_redacted_jsonl_trace_and_writes_output_atomically() {
        let temp = TempDir::new().unwrap();
        let dir = temp.path();
        let workdir = dir.join("work");
        fs::create_dir_all(&workdir).unwrap();
        fs::write(workdir.join("note.txt"), "hello world").unwrap();

        let prompt = dir.join("main.md");
        fs::write(
            &prompt,
            "---\nname: main\ndescription: Uses plugins\nrunvil: 0\nuses: [std, urls, lexical]\n---\n\n## Run\n\n```lua\nlocal parsed = urls.parse('https://abc.xyz/investor')\nassert(lexical.normalize('  a\u{2014}b  ') == 'a - b')\nlocal text = tools.call('std/read', { path = '/note.txt' })\ntools.call('std/write', { path = '/secret.txt', contents = 'super-secret-key-xyz' })\nlocal sec = tools.call('std/read', { path = '/secret.txt' })\nreturn parsed.host .. '|' .. text .. '|' .. (sec:find('super-secret', 1, true) and 'ok' or 'no')\n```\n",
        )
        .unwrap();

        let out_path = dir.join("out/report.md");
        let trace_path = dir.join("traces/run.jsonl");

        let mut req = test_request(prompt);
        req.model.offline = true;
        req.output = Some(out_path.clone());
        req.trace = Some(TraceTarget::File(trace_path.clone()));
        req.workdir = Some(workdir);
        req.model.brave_key = Some(String::from("super-secret-key-xyz"));
        let outcome = execute(req).await.unwrap();
        assert!(matches!(
            outcome,
            RunOutcome::Completed { output: None, .. }
        ));
        assert_eq!(
            fs::read_to_string(&out_path).unwrap(),
            "abc.xyz|hello world|ok"
        );

        let trace_text = fs::read_to_string(&trace_path).unwrap();
        assert!(!trace_text.contains("super-secret-key-xyz"), "{trace_text}");
        let records: Vec<Value> = trace_text
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(records.first().unwrap()["kind"], json!("plugin_loaded"));
        assert_eq!(records.last().unwrap()["kind"], json!("run_end"));
        assert_eq!(
            records.last().unwrap()["payload"]["status"],
            json!("succeeded")
        );
    }

    #[tokio::test]
    async fn explicit_plugin_failure_surfaces_plugin_load_error_and_prose() {
        let temp = TempDir::new().unwrap();
        let prompt = temp.path().join("p.md");
        fs::write(
            &prompt,
            "---\nname: p\ndescription: P\nrunvil: 0\n---\n\n## Run\n\n```lua\nreturn 'ok'\n```\n",
        )
        .unwrap();

        let mut req = test_request(prompt);
        req.check = true;
        req.plugins.files = vec![temp.path().join("missing_plugin.dylib")];
        let failure = execute(req).await.unwrap_err();
        assert!(matches!(failure.kind(), HostError::Plugin { .. }));
        let err = failure.error().unwrap();
        assert_eq!(err.code, ErrorCode::PluginLoadFailed);
        assert!(!err.prose.is_empty());
    }

    #[test]
    fn direct_provider_slug_without_api_key_preserves_prose() {
        let options = ModelOptions {
            endpoints: runvil_host::keys::KeyStore::in_memory()
                .resolver()
                .environment_only()
                .with_environment(|_| None)
                .resolve()
                .unwrap()
                .endpoints,
            ..Default::default()
        };
        let err = broker::resolve_endpoint(&options, "stepfun/step-2").unwrap_err();
        assert_eq!(err.code, ErrorCode::InvalidValue);
        assert!(err.message.contains("STEPFUN_API_KEY"));
        assert!(!err.prose.is_empty());
    }

    #[test]
    fn invalid_override_rejects_only_the_selected_endpoint_including_aliases() {
        let options = ModelOptions {
            invalid_endpoint_urls: vec!["gemini".into(), "lab".into()],
            ..Default::default()
        };
        for slug in ["gemini/test", "google/test", "lab/private"] {
            let err = broker::resolve_endpoint(&options, slug).unwrap_err();
            assert_eq!(err.facts[&ErrorFact::Reason], "provider_config");
            assert!(err.message.contains("URL"));
        }
    }

    #[test]
    fn endpoint_routes_keep_model_paths_and_local_ports() {
        let options = ModelOptions {
            endpoints: runvil_host::keys::KeyStore::in_memory()
                .resolver()
                .environment_only()
                .with_environment(|key| match key {
                    "UNSLOTH_BASE_URL" => Some("http://localhost:9999/v1".into()),
                    "GEMINI_API_KEY" | "OPENROUTER_API_KEY" | "RUNPOD_API_KEY" => {
                        Some("test-only".into())
                    }
                    _ => None,
                })
                .resolve()
                .unwrap()
                .endpoints,
            ..Default::default()
        };
        let route = |slug| broker::resolve_endpoint(&options, slug).unwrap();
        let (local, model) = route("unsloth-desktop/qwen3");
        assert_eq!((local.id(), model.name()), ("unsloth", "qwen3"));
        assert_eq!(local.base_url().url(), "http://localhost:9999/v1");
        assert!(local.key().is_none());
        assert_eq!(route("google/model").0.id(), "gemini");
        assert_eq!(route("openrouter/google/model").1.name(), "google/model");
        let (pod, model) = route("runpod/lab/team/model");
        assert_eq!(
            pod.base_url().url(),
            "https://api.runpod.ai/v2/lab/openai/v1"
        );
        assert_eq!(model.name(), "team/model");
        assert!(broker::resolve_endpoint(&options, "runpod/model").is_err());
        assert!(!format!("{options:?}").contains("test-only"));
    }

    #[tokio::test]
    async fn records_journal_pauses_at_breakpoint_dumps_store_and_replays_single_open() {
        let temp = TempDir::new().unwrap();
        let dir = temp.path();
        let journal_path = dir.join("runs.db");
        let dump_dir = dir.join("snap");
        let prompt = dir.join("pipe.md");
        fs::write(
            &prompt,
            "---\nname: pipe\ndescription: Pipeline\nrunvil: 0\n---\n\n\
             ## Step1\n\n```lua\nstore.write('s1.md', 'stage-1-ok')\nvar.s1 = 'stage-1-ok'\n```\n\n\
             ## Step2\n\n```lua\nstore.write('s2.md', var.s1 .. '+stage-2')\nvar.s2 = store.read('s2.md')\n```\n\n\
             ## Step3\n\n```lua\nstore.write('s3.md', 'old-step-3')\nreturn store.read('s3.md')\n```\n",
        )
        .unwrap();

        let mut pause_req = test_request(prompt.clone());
        pause_req.model.offline = true;
        pause_req.journal.journal = Some(journal_path.clone());
        pause_req.journal.stop = Some(StopCondition::AfterSection {
            section: String::from("Step2"),
            task_id: None,
        });
        pause_req.journal.dump_store = Some(dump_dir.clone());
        let RunOutcome::Paused {
            run_id,
            hit,
            dumped_files,
            ..
        } = execute(pause_req).await.unwrap()
        else {
            panic!("expected Paused");
        };
        assert_eq!(hit.section.as_deref(), Some("Step2"));
        assert_eq!(dumped_files, 2);
        assert_eq!(
            fs::read_to_string(dump_dir.join("store/0/s1.md")).unwrap(),
            "stage-1-ok"
        );
        assert!(!dump_dir.join("store/0/s3.md").exists());

        fs::write(
            &prompt,
            "---\nname: pipe\ndescription: Pipeline\nrunvil: 0\n---\n\n\
             ## Step1\n\n```lua\nstore.write('s1.md', 'stage-1-ok')\nvar.s1 = 'stage-1-ok'\n```\n\n\
             ## Step2\n\n```lua\nstore.write('s2.md', var.s1 .. '+stage-2')\nvar.s2 = store.read('s2.md')\n```\n\n\
             ## Step3\n\n```lua\nstore.write('s3.md', store.read('s2.md') .. '+EDITED-3')\nreturn store.read('s3.md')\n```\n",
        )
        .unwrap();

        // Only an explicit prompt selects the edited source.
        let mut replay_req = test_request(prompt);
        replay_req.model.offline = true;
        replay_req.journal.journal = Some(journal_path);
        replay_req.journal.dump_store = Some(dump_dir.clone());
        replay_req.journal.replay = Some(ReplaySpec {
            parent_run_id: run_id,
            fork_point: ForkPoint::PauseOrEnd,
        });
        let RunOutcome::Completed {
            output,
            run_id: run2_id,
            dumped_files: files2,
            ..
        } = execute(replay_req).await.unwrap()
        else {
            panic!("expected Completed");
        };
        assert_ne!(run2_id, Some(run_id));
        assert_eq!(output.as_deref(), Some("stage-1-ok+stage-2+EDITED-3"));
        assert_eq!(files2, 3);
    }

    #[tokio::test]
    async fn fresh_offline_inference_escapes_pcall_even_with_an_empty_catalog() {
        let temp = TempDir::new().unwrap();
        let prompt = temp.path().join("offline.md");
        fs::write(
            &prompt,
            "---\nname: offline\ndescription: Test\nrunvil: 0\n---\n\n## Ask\n\n```lua\npcall(function() models.infer('hello') end)\nreturn 'caught'\n```\n",
        )
        .unwrap();
        let mut request = test_request(prompt);
        request.model.offline = true;
        request.journal.journal = None;
        assert!(matches!(
            execute(request).await.err().unwrap().kind(),
            HostError::Runtime { error, .. } if error.code == ErrorCode::Unavailable
        ));
    }

    #[tokio::test]
    async fn offline_playback_accepts_new_models_and_roles_without_recording_routes() {
        let temp = TempDir::new().unwrap();
        let prompt = temp.path().join("local.md");
        fs::write(
            &prompt,
            "---\nname: local\ndescription: Test\nrunvil: 0\nmodels:\n  fast: {}\n---\n\n## Answer\n\n```lua\nreturn 'ok'\n```\n",
        )
        .unwrap();
        let path = temp.path().join("local.db");
        let mut req = test_request(prompt);
        req.journal.journal = Some(path.clone());
        let trace = temp.path().join("live.jsonl");
        req.trace = Some(TraceTarget::File(trace.clone()));
        req.model.endpoints = runvil_host::keys::KeyStore::in_memory()
            .resolver()
            .environment_only()
            .with_environment(|k| match k {
                "GEMINI_API_KEY" => Some("private-test-key".into()),
                "GEMINI_BASE_URL" => Some("https://test.invalid/private-path".into()),
                _ => None,
            })
            .resolve()
            .unwrap()
            .endpoints;
        req.model.model = Some("google/selected".into());
        req.model.role_models.insert(
            "fast".into(),
            runvil_types::RoleAssignment::Scalar("google/fast".into()),
        );
        req.model.stored_default_model = Some("google/test".into());
        let RunOutcome::Completed {
            run_id: Some(id), ..
        } = execute(req.clone()).await.unwrap()
        else {
            panic!("expected recording");
        };
        let metadata = |run| {
            let journal = Journal::open_existing(&path).unwrap().unwrap();
            let manifest = journal.manifest(run).unwrap().unwrap();
            assert_eq!(manifest["config"]["vfs"], "memory");
            manifest["agent"].clone()
        };
        let parent = metadata(id);
        for text in [
            parent.to_string(),
            fs::read_to_string(trace).unwrap(),
            format!("{:?}", req.model),
        ] {
            assert!(!text.contains("private-test-key") && !text.contains("private-path"));
        }
        assert!(parent.get("routes").is_none());
        req.trace = None;
        req.prompt = None;
        req.model = ModelOptions {
            offline: true,
            ..ModelOptions::default()
        };
        req.journal.replay = Some(ReplaySpec {
            parent_run_id: id,
            fork_point: ForkPoint::PauseOrEnd,
        });
        req.model.model = Some("gemini/test".into());
        let RunOutcome::Completed {
            run_id: Some(child),
            ..
        } = execute(req.clone()).await.unwrap()
        else {
            panic!("expected replay");
        };
        assert_eq!(metadata(child), parent);
        req.model.model = None;
        req.model.role_models.insert(
            "default".into(),
            runvil_types::RoleAssignment::Scalar("google/other".into()),
        );
        execute(req.clone()).await.unwrap();
        req.model.role_models.clear();
        req.model.model = Some("openai/selected".into());
        execute(req).await.unwrap();
        let journal = Journal::open_existing(&path).unwrap().unwrap();
        let child = journal.run_info(child).unwrap();
        assert_eq!(child.launch.model.as_deref(), Some("gemini/test"));
    }

    #[test]
    fn rejects_alias_collision_before_attaching_a_provider() {
        let defaults = runvil_host::keys::KeyStore::in_memory()
            .resolver()
            .environment_only()
            .with_environment(|_| None)
            .resolve()
            .unwrap();
        let gemini = defaults
            .endpoints
            .into_iter()
            .find(|ep| ep.id() == "gemini")
            .unwrap();
        let google = runvil_host::client::Endpoint::new(
            "google",
            Arc::clone(gemini.provider()),
            runvil_host::client::BaseUrl::new("http://localhost:7890/v1").unwrap(),
            None,
        )
        .unwrap();
        let mut options = ModelOptions {
            endpoints: vec![google, gemini],
            ..Default::default()
        };
        for slug in ["google/test", "gemini/test"] {
            let error = broker::resolve_endpoint(&options, slug).unwrap_err();
            assert!(error.message.contains("multiple endpoints"), "{error}");
            options.endpoints.reverse();
        }
    }

    #[test]
    fn refuses_ambiguous_runpod_deployments_even_for_optional_daemon_roles() {
        let options = ModelOptions {
            endpoints: runvil_host::keys::KeyStore::in_memory()
                .resolver()
                .environment_only()
                .with_environment(|k| (k == "RUNPOD_API_KEY").then(|| "private-test-key".into()))
                .resolve()
                .unwrap()
                .endpoints,
            ..Default::default()
        };
        let daemon_selection = runvil_types::ModelSelection {
            selected_model: None,
            roles: BTreeMap::from([(
                runvil_types::ModelRole::new("fast").unwrap(),
                runvil_types::RoleAssignment::Scalar(runvil_types::ModelRoleMember {
                    id: runvil_types::ModelId::new("runpod", "b/model").unwrap(),
                    options: runvil_types::ModelBindingOptions::new(),
                }),
            )]),
        };
        assert!(
            broker::resolve_gateway_broker(
                &options,
                &broker::gateway_bindings(&options, Some("runpod/a/model"), &daemon_selection)
                    .unwrap(),
                None,
                &mut Redactor::default(),
                &BrokerPool::default(),
                GatewayConfig::from_url("http://127.0.0.1:8190").unwrap(),
                &runvil_types::ModelCatalog::default(),
            )
            .is_err()
        );
    }

    #[test]
    fn current_endpoints_keep_private_paths_and_rotated_keys_out_of_diagnostics() {
        let options = |base: &str, key: &str| ModelOptions {
            endpoints: runvil_host::keys::KeyStore::in_memory()
                .resolver()
                .environment_only()
                .with_environment(|name| match name {
                    "GEMINI_BASE_URL" => Some(base.to_owned()),
                    "GEMINI_API_KEY" => Some(key.to_owned()),
                    _ => None,
                })
                .resolve()
                .unwrap()
                .endpoints,
            ..Default::default()
        };
        let runtime = SharedRuntime::new();
        let mut redactor = Redactor::default();
        let observer = redactor.clone();
        for (base, key) in [
            ("https://test.invalid/private-marker", "old-key"),
            ("https://test.invalid/different", "rotated-key"),
        ] {
            let resolved = broker::resolve_broker(
                &options(base, key),
                Some("google/model"),
                None,
                &mut redactor,
                &runtime,
                None,
                None,
            )
            .unwrap();
            assert_eq!(
                resolved.model_origin.as_deref(),
                Some("https://test.invalid")
            );
            assert_eq!(observer.redact_str(key), "[REDACTED]");
        }
        assert!(runtime.default_broker.try_lock().unwrap().is_none());
    }

    #[test]
    fn validates_search_rps_from_cli_and_env() {
        assert_eq!(
            broker::resolve_search_rps_with(None, |_| None).unwrap(),
            None
        );
        assert_eq!(
            broker::resolve_search_rps_with(None, |k| {
                (k == "RUNVIL_SEARCH_RPS").then(|| String::from("0.5"))
            })
            .unwrap(),
            Some(0.5)
        );
        assert_eq!(
            broker::resolve_search_rps_with(Some(2.0), |k| {
                (k == "RUNVIL_SEARCH_RPS").then(|| String::from("0"))
            })
            .unwrap(),
            Some(2.0)
        );

        for bad_cli in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            let err = broker::resolve_search_rps_with(Some(bad_cli), |_| None).unwrap_err();
            assert_eq!(
                err.facts.get(&ErrorFact::Reason).and_then(Value::as_str),
                Some("cli_search_rps")
            );
        }

        for bad_env in ["0", "-1", "NaN", "inf", "abc", "1e300", "1e-300"] {
            let err = broker::resolve_search_rps_with(None, |k| {
                (k == "RUNVIL_SEARCH_RPS").then(|| String::from(bad_env))
            })
            .unwrap_err();
            assert_eq!(
                err.facts.get(&ErrorFact::Reason).and_then(Value::as_str),
                Some("env_search_rps"),
                "env={bad_env}"
            );
        }
    }

    #[test]
    fn resolves_brave_web_search_and_redacts_cli_and_env_secrets() {
        let env_red = Redactor::from_env_with(Some("cli-brave-tok-1"), |k| match k {
            "BRAVE_API_KEY" => Some(String::from("env-brave-tok-2")),
            _ => None,
        });
        assert_eq!(
            env_red.redact_str("cli=cli-brave-tok-1 env=env-brave-tok-2"),
            "cli=[REDACTED] env=[REDACTED]"
        );

        let mut redactor = Redactor::default();
        let mut options = ModelOptions::default();
        assert!(
            broker::direct_search(&options, None, &mut redactor)
                .unwrap()
                .is_none()
        );
        options.brave_key = Some("override-brave-key-99".into());
        options.stored_brave_url = Some("https://saved.invalid".into());
        options.capture_brave_env(|k| match k {
            "BRAVE_API_KEY" => Some("ignored-env-brave-key".into()),
            "BRAVE_SEARCH_BASE_URL" => Some("http://127.0.0.1:18080/res/v1/".into()),
            _ => None,
        });
        let resource = broker::direct_search(&options, Some(3.0), &mut redactor)
            .unwrap()
            .expect("expected brave resource");
        assert_eq!(
            redactor.redact_str("leaked override-brave-key-99!"),
            "leaked [REDACTED]!"
        );
        let serialized = serde_json::to_value(&resource).unwrap();
        assert_eq!(serialized["provider"], json!("brave"));
        assert_eq!(serialized["base_url"], "http://127.0.0.1:18080/res/v1");
        assert_eq!(serialized["api_key"], "override-brave-key-99");
        assert_eq!(serialized["max_rps"], json!(3.0));

        options.stored_brave_url = Some("ftp://bad.example.com".into());
        let bad_base = broker::direct_search(&options, None, &mut redactor).unwrap_err();
        assert!(!bad_base.prose.is_empty());
    }

    #[tokio::test]
    async fn offline_mode_keeps_web_search_disabled_and_redacts_brave_key_in_trace() {
        let temp = TempDir::new().unwrap();
        let prompt = temp.path().join("offline_search.md");
        let trace_path = temp.path().join("trace.jsonl");
        let secret = "offline-brave-secret-token-777";
        fs::write(
            &prompt,
            format!(
                "---\nname: offline_search\ndescription: Offline search\nrunvil: 0\nuses: [web]\n---\n\n\
                 ## Run\n\n```lua\nlog('using {secret}')\nlocal ok, err = pcall(tools.call, 'web/search', {{ query = 'rust' }})\nassert(not ok and err.kind == 'tool')\nreturn tostring(err)\n```\n"
            ),
        )
        .unwrap();

        let mut req = test_request(prompt);
        req.model.offline = true;
        req.trace = Some(TraceTarget::File(trace_path.clone()));
        req.model.brave_key = Some(String::from(secret));
        req.model.search_rps = Some(5.0);
        let RunOutcome::Completed { output, .. } = execute(req).await.unwrap() else {
            panic!("expected Completed");
        };
        let output = output.unwrap();
        assert!(
            output.contains("web/search is disabled offline"),
            "{output}"
        );
        let trace_text = fs::read_to_string(&trace_path).unwrap();
        assert!(!trace_text.contains(secret), "{trace_text}");
    }

    #[tokio::test]
    async fn grep_previews_reach_only_live_progress() {
        let temp = TempDir::new().unwrap();
        let workdir = temp.path().join("project");
        fs::create_dir(&workdir).unwrap();
        for n in 0..64 {
            fs::write(workdir.join(format!("{n}.rs")), "// TODO").unwrap();
        }
        let prompt = temp.path().join("search.md");
        fs::write(
            &prompt,
            "---\nname: search\ndescription: Search\nrunvil: 0\nuses: [std]\n---\n\n## Run\n\n```lua\nreturn tools.call('std/grep', {pattern='TODO', glob='*.rs'})\n```\n",
        )
        .unwrap();
        let path = temp.path().join("search.db");
        let trace = temp.path().join("search.jsonl");
        let mut req = test_request(prompt);
        req.model.offline = true;
        req.workdir = Some(workdir.clone());
        req.journal.journal = Some(path.clone());
        req.trace = Some(TraceTarget::File(trace.clone()));
        let runtime = SharedRuntime::new();
        let progress = RunProgress::new();
        let RunOutcome::Completed {
            output: Some(matches),
            run_id: Some(id),
            ..
        } = execute_shared(
            req.clone(),
            &runtime,
            RunCancel::new(),
            Some(progress.clone()),
        )
        .await
        .unwrap()
        else {
            panic!("expected a recorded search");
        };
        {
            let journal = Journal::open_existing(&path).unwrap().unwrap();
            assert_eq!(
                journal.manifest(id).unwrap().unwrap()["config"]["vfs"],
                "external"
            );
        }
        let snap = progress.snapshot();
        assert_eq!(snap.tool_calls, 1);
        assert!(
            snap.recent_logs.iter().any(|line| {
                line.starts_with("Tool ")
                    && line.contains("(untrusted): ")
                    && line.ends_with(" files searched")
            }),
            "{snap:?}"
        );
        assert_eq!(matches.matches("// TODO").count(), 64);
        assert!(!matches.contains("files searched"));
        assert!(
            !fs::read_to_string(trace)
                .unwrap()
                .contains("files searched")
        );
        let journal = Journal::open_existing(&path).unwrap().unwrap();
        for record in journal.records(id).unwrap() {
            assert!(!record.payload.to_string().contains("files searched"));
        }
        drop(journal);

        fs::write(workdir.join("0.rs"), "changed").unwrap();
        req.prompt = None;
        req.trace = None;
        req.journal.replay = Some(ReplaySpec {
            parent_run_id: id,
            fork_point: ForkPoint::PauseOrEnd,
        });
        let replay = RunProgress::new();
        let RunOutcome::Completed { output, .. } =
            execute_shared(req, &runtime, RunCancel::new(), Some(replay.clone()))
                .await
                .unwrap()
        else {
            panic!("expected replay");
        };
        assert_eq!(output, Some(matches));
        assert!(
            !replay
                .snapshot()
                .recent_logs
                .iter()
                .any(|line| line.contains("files searched"))
        );
    }

    #[tokio::test]
    async fn shared_runtime_tracks_progress_guards_journal_and_inspects_failure_digest() {
        let temp = TempDir::new().unwrap();
        let prompt = temp.path().join("fail_after_write.md");
        let journal = temp.path().join("j.db");
        fs::write(
            &prompt,
            "---\nname: fail_probe\ndescription: Fail probe\nrunvil: 0\n---\n\n\
             ## Step1\n\n```lua\nstore.write('notes.txt', 'hello from step 1')\nlog('step1 done')\n```\n\n\
             ## Step2\n\n```lua\nerror('boom in step 2')\n```\n",
        )
        .unwrap();

        let runtime = SharedRuntime::new();
        let progress = RunProgress::new();
        let mut req = test_request(prompt);
        req.model.offline = true;
        req.journal.journal = Some(journal.clone());

        // Guard rejects duplicate in-process journal writer on same path.
        let held = runtime.acquire_journal_path(&journal).expect("first lock");
        let err = execute_shared(req.clone(), &runtime, RunCancel::new(), None)
            .await
            .unwrap_err();
        let diag = crate::diagnostics::Diagnostic::from_host_failure(&err);
        assert_eq!(diag.code(), "journal.in_use");
        drop(held);

        // Now run cleanly to failure and inspect live progress + failure digest + store file.
        let err = execute_shared(req, &runtime, RunCancel::new(), Some(progress.clone()))
            .await
            .unwrap_err();
        let diag = crate::diagnostics::Diagnostic::from_host_failure(&err);
        assert_eq!(diag.code(), "lua.runtime");
        let snap = progress.snapshot();
        assert!(snap.sequence >= 2);
        assert_eq!(snap.current_section.as_deref(), Some("Step2"));

        let runs = crate::inspect::list_runs_json(Some(&journal), &Redactor::default())
            .await
            .expect("list runs");
        assert_eq!(runs.as_array().unwrap().len(), 1);
        let run_id = RunId::from_raw(runs[0]["run_id"].as_i64().unwrap());

        let mut query = crate::inspect::InspectQuery::summary(run_id, Some(journal.clone()));
        query.read_store = Some(String::from("notes.txt"));
        let summary = crate::inspect::inspect_run_json(&query, &Redactor::default())
            .await
            .expect("summary");
        assert_eq!(summary["failure"]["failing_section"], "Step2");
        assert!(
            summary["failure"]["replay_hint"]
                .as_str()
                .unwrap()
                .contains("until_before=\"Step2\"")
        );
        assert_eq!(summary["store_file"]["text"], "hello from step 1");

        let mut tail_q = crate::inspect::InspectQuery::summary(run_id, Some(journal));
        tail_q.kind = crate::inspect::InspectKind::Events;
        tail_q.tail = Some(2);
        let events = crate::inspect::inspect_run_json(&tail_q, &Redactor::default())
            .await
            .expect("events");
        assert_eq!(events["events"]["returned"], 2);
    }

    async fn recorded_replay(runtime: &SharedRuntime, journal: &Path) -> RunRequest {
        let mut request = RunRequest::source(
            "---\nname: test\ndescription: Test\nrunvil: 0\n---\n\n## Run\n\n```lua\nreturn 'ok'\n```\n",
        );
        request.model.offline = true;
        request.plugins.no_default = true;
        request.journal.journal = Some(journal.into());
        let RunOutcome::Completed {
            run_id: Some(id), ..
        } = runtime.execute(request.clone()).await.unwrap()
        else {
            panic!("expected a recording");
        };
        request.origin = Origin::File;
        request.prompt = None;
        request.journal.replay = Some(ReplaySpec {
            parent_run_id: id,
            fork_point: ForkPoint::PauseOrEnd,
        });
        request
    }

    #[tokio::test]
    async fn started_runs_and_compatible_replays_record_the_installed_policy() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("policy.db");
        let options = PluginOptions {
            no_default: true,
            no_user: true,
            ..Default::default()
        };
        let start = async |plugins| {
            SharedRuntime::new()
                .start(plugins, ModelOptions::default(), Startup::Offline)
                .await
                .unwrap()
        };
        let runtime = start(options.clone()).await;
        let mut req = RunRequest::source(
            "---\nname: test\ndescription: Test\nrunvil: 0\n---\n\n## Run\n\n```lua\nreturn 'ok'\n```\n",
        );
        req.model.offline = true;
        req.journal.journal = Some(path.clone());
        let record = async |runtime: &SharedRuntime, request| {
            let RunOutcome::Completed {
                run_id: Some(id), ..
            } = runtime.execute(request).await.unwrap()
            else {
                panic!("expected a recording");
            };
            let journal = Journal::open_existing(&path).unwrap().unwrap();
            let manifest = journal.manifest(id).unwrap().unwrap();
            (id, manifest["agent"]["plugins"]["policy"].clone())
        };
        let (id, policy) = record(&runtime, req.clone()).await;
        assert_eq!(
            policy,
            json!({"no_default":true, "no_user":true, "no_system":false})
        );
        req.plugins = options;
        assert_eq!(record(&runtime, req.clone()).await.1, policy);
        req.plugins.no_system = true;
        let failure = runtime.execute(req.clone()).await.unwrap_err();
        assert!(failure.error().unwrap().message.contains("plugin options"));

        let child = start(PluginOptions {
            no_default: true,
            ..Default::default()
        })
        .await;
        req.plugins = PluginOptions::default();
        req.prompt = None;
        req.origin = Origin::File;
        req.journal.replay = Some(ReplaySpec {
            parent_run_id: id,
            fork_point: ForkPoint::PauseOrEnd,
        });
        let (child_id, child_policy) = record(&child, req).await;
        assert_ne!(id, child_id);
        assert_eq!(
            child_policy,
            json!({"no_default":true, "no_user":false, "no_system":false})
        );
    }

    #[tokio::test]
    async fn replay_startup_reports_missing_plugin_with_its_path() {
        let dir = TempDir::new().unwrap();
        let runtime = SharedRuntime::new().with_run_credentials(true, None);
        let mut request = recorded_replay(&runtime, &dir.path().join("test.db")).await;
        let missing = dir.path().join("missing-plugin");
        request.plugins.files.push(missing.clone());
        let failure = runtime.execute(request).await.unwrap_err();
        let HostError::Plugin { error, notes, .. } = failure.kind() else {
            panic!("expected a plugin failure: {failure:?}");
        };
        assert_eq!(error.code, ErrorCode::PluginLoadFailed);
        assert!(notes.contains(&("plugin", missing.to_string_lossy().into_owned())));
    }

    #[tokio::test]
    async fn canceled_replay_skips_journal_and_preserves_trace() {
        let dir = TempDir::new().unwrap();
        let journal = dir.path().join("test.db");
        let trace = dir.path().join("test.jsonl");
        let runtime = SharedRuntime::new();
        let mut request = recorded_replay(&runtime, &journal).await;
        fs::write(&trace, "keep").unwrap();
        request.trace = Some(TraceTarget::File(trace.clone()));
        let cancel = RunCancel::new();
        cancel.cancel();
        // Cancellation must win even before admission to the journal.
        let held = runtime.acquire_journal_path(&journal).unwrap();
        for guard in [Some(held), None] {
            let err = execute_shared(request.clone(), &runtime, cancel.clone(), None)
                .await
                .unwrap_err();
            assert!(matches!(
                err.kind(),
                HostError::Interrupted { signal: "CANCEL" }
            ));
            drop(guard);
        }
        assert_eq!(fs::read_to_string(trace).unwrap(), "keep");
        let runs = crate::inspect::list_runs_json(Some(&journal), &Redactor::default())
            .await
            .unwrap();
        assert_eq!(runs.as_array().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn canceled_shared_job_never_publishes_a_default() {
        let dir = TempDir::new().unwrap();
        let prompt = dir.path().join("cancel.md");
        fs::write(
            &prompt,
            "---\nname: cancel\ndescription: Cancel before inference\nrunvil: 0\n---\n\n## Step\n\n```lua\nreturn 'done'\n```\n",
        ).unwrap();
        let mut request = test_request(prompt);
        request.model.endpoints = runvil_host::keys::KeyStore::in_memory()
            .resolver()
            .environment_only()
            .with_environment(|_| None)
            .resolve()
            .unwrap()
            .endpoints;
        request.model.stored_default_model = Some("unsloth/test".into());
        let runtime = SharedRuntime::new();
        let cancel = RunCancel::new();
        cancel.cancel();
        let result = execute_shared(request, &runtime, cancel, None).await;
        assert!(runtime.default_broker.try_lock().unwrap().is_none());
        assert!(matches!(
            result.unwrap_err().kind(),
            HostError::Interrupted { signal: "CANCEL" }
        ));
    }

    #[tokio::test]
    async fn unknown_request_role_fails_before_creating_journal_run() {
        let dir = TempDir::new().unwrap();
        let prompt = dir.path().join("writer.md");
        fs::write(
            &prompt,
            "---\nname: writer\ndescription: Declared writer role\nrunvil: 0\nmodels:\n  writer: {}\n---\n\n## Run\n\n```lua\nreturn 'ok'\n```\n",
        )
        .unwrap();
        let journal_path = dir.path().join("runs.db");
        let mut request = test_request(prompt);
        request.plugins.no_default = true;
        request.journal.journal = Some(journal_path.clone());
        request.model.role_models.insert(
            "judge".into(),
            runvil_types::RoleAssignment::Scalar("unsloth/model".into()),
        );

        let failure = execute(request).await.unwrap_err();
        let err = failure.error().expect("host error");
        assert_eq!(err.facts[&ErrorFact::Reason], "provider_config");
        assert!(err.message.contains("judge"), "{err}");
        assert!(err.message.contains("writer"), "{err}");
        assert!(
            !journal_path.exists(),
            "journal must not be created when an unknown request role fails preflight"
        );
    }

    #[tokio::test]
    async fn workspace_run_ignores_unrelated_manifest_model_roles_outside_prompt_graph() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        fs::write(
            root.join("runvil.toml"),
            "[models]\ndefault = 'unsloth/default'\nwriter = 'unsloth/writer'\nunrelated_job = 'unconfigured-ep/broken'\n",
        )
        .unwrap();
        fs::write(
            root.join("main.md"),
            "---\nrunvil: 0\nname: main\ndescription: Uses writer only\nmodels:\n  writer: {}\n---\n\n## Run\n\n```lua\nreturn 'ok'\n```\n",
        )
        .unwrap();
        let mut options = ModelOptions::default();
        options
            .resolve_credentials(&runvil_host::keys::KeyStore::in_memory(), true)
            .unwrap();
        let runtime = SharedRuntime::new()
            .start(
                PluginOptions {
                    no_default: true,
                    ..Default::default()
                },
                options,
                Startup::Live,
            )
            .await
            .unwrap();
        let ws = runtime.open_workspace(root).await.unwrap();
        assert_eq!(
            ws.info().models["unrelated_job"]
                .as_scalar()
                .unwrap()
                .model(),
            "unconfigured-ep/broken"
        );
        assert_eq!(
            ws.info().models["writer"].as_scalar().unwrap().model(),
            "unsloth/writer"
        );

        let outcome = runtime.execute(ws.prompt("main.md")).await.unwrap();
        assert!(
            matches!(outcome, RunOutcome::Completed { output: Some(text), .. } if text == "ok")
        );
    }

    #[test]
    fn max_concurrency_overrides_default_run_limit() {
        let setup = || {
            RunSetup::new(
                Arc::new(runvil_harness::harness::DiscardRecorder::default()),
                Arc::new(runvil_context::OfflineBroker),
                Arc::new(tokio::time::sleep),
            )
        };
        let default_limit = apply_max_concurrency(setup(), None).limits.max_concurrency;
        assert_eq!(default_limit.get(), 8);
        let override_limit = NonZeroUsize::new(20).expect("positive");
        assert_eq!(
            apply_max_concurrency(setup(), Some(override_limit))
                .limits
                .max_concurrency,
            override_limit
        );
    }

    fn test_request(prompt: PathBuf) -> RunRequest {
        RunRequest {
            prompt: Some(prompt),
            plugins: PluginOptions {
                no_user: true,
                no_system: true,
                ..PluginOptions::default()
            },
            ..RunRequest::default()
        }
    }

    #[tokio::test]
    async fn recording_interrupted_consults_session_run_id_without_run_fact() {
        let journal = Journal::open(Path::new(":memory:")).unwrap();
        let session = journal.start(Launch {
            prompt: "test.md".into(),
            args: "{}".into(),
            model: None,
        });
        let bare = Error::from_text(ErrorCode::RecorderFailed, "source capture refused");
        let mut jstate = JournalState {
            handle: Some(journal.clone()),
            session: Some(session),
            ..JournalState::default()
        };
        assert!(!recording_interrupted(&bare, &jstate));

        // Park on `tasks.receive()`, drop the run future so the row stays
        // unfinished with a confirmed `run_id()`, then verify cleanup abandons
        // it even though `unrecorded(None, ...)` stripped `ErrorFact::Run`.
        let prompt_src = "---\nname: test\ndescription: Test\nrunvil: 0\n---\n\n## Run\n\n```lua\nreturn tasks.receive()\n```\n";
        let host = Host::builder(runvil_harness::harness::FindTextPrompt::new(
            "test.md",
            prompt_src.to_owned(),
        ))
        .build();
        let parsed = host.parse("test.md").unwrap();
        let setup = jstate.session.as_ref().unwrap().setup(
            Arc::new(runvil_context::OfflineBroker),
            Arc::new(tokio::time::sleep),
        );
        let mut run_future = Box::pin(Harness::new(host, parsed, setup).run());
        tokio::select! {
            _ = &mut run_future => panic!("prompt should stay parked on tasks.receive()"),
            () = async {
                while jstate.session.as_ref().and_then(Session::run_id).is_none() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            } => {}
        }
        drop(run_future);
        let id = jstate.session.as_ref().and_then(Session::run_id).unwrap();
        assert_eq!(
            journal.run_info(id).unwrap().status,
            runvil_harness_journal::RunStatus::Running
        );
        assert!(recording_interrupted(&bare, &jstate));
        jstate.abandon("setup failed");
        assert!(!jstate.abandon_pending);
        assert_eq!(
            journal.run_info(id).unwrap().status,
            runvil_harness_journal::RunStatus::Failed
        );
    }
}
