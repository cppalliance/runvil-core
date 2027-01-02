//! Prompt-catalog MCP handler exposing published workspace prompts directly as
//! callable MCP tools over `/mcp/<catalog>` or standalone `stdio`.

use std::collections::{BTreeMap, BTreeSet};
use std::future::ready;
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::Arc;

use agent_host::{
    InputSource, ModelOptions, PluginOptions, PublishedPrompt, Redactor, SharedRuntime, Startup,
    Workspace,
};
use agent_service::{DEFAULT_PORT, ServiceConfig};
use rmcp::ServiceExt as _;
use rmcp::model::{
    CacheScope, CallToolRequestParams, CallToolResponse, CallToolResult, CancelTaskParams,
    ContentBlock, DiscoverResult, GetTaskParams, GetTaskResult, Implementation,
    InitializeRequestParams, InitializeResult, JsonObject, ListToolsResult, PaginatedRequestParams,
    ServerCapabilities, ServerConfig, Tool, ToolAnnotations, UpdateTaskParams,
};
use rmcp::transport::async_rw::AsyncRwTransport;
use rmcp::transport::stdio_pipes;
use rmcp::{ErrorData, ServerHandler};
use runvil_host::client::{GatewayBroker, GatewayConfig};
use runvil_types::{Error, ErrorCode, SecretString};
use serde_json::Value;

use crate::error::McpError;
use crate::jobs::{AdmissionError, JobRegistry, JobSpec, TaskScope};
use crate::protocol::{
    CATALOG_TTL_MS, Context, cancel_scoped_task, get_scoped_task, modern, run_with_progress,
    update_scoped_task,
};
use crate::schema::CatalogSchema;

const MAX_SLUG_LEN: usize = 64;
const RESERVED_SLUGS: &[&str] = &["health", "internal", "mcp", "openapi", "runvil", "v1"];

/// Configuration for one mounted prompt-catalog MCP endpoint (`/mcp/<slug>`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogMount {
    /// Validated URL-safe catalog slug mounted at `/mcp/<slug>`.
    pub slug: String,
    /// Workspace directory holding `.md` prompts and optional `runvil.toml`.
    pub directory: PathBuf,
    /// Optional scoped bearer token required for `/mcp/<slug>` and its
    /// `GET /openapi.json` schema entry.
    pub token: Option<SecretString>,
}

impl CatalogMount {
    /// Creates a public prompt-catalog mount with no bearer token.
    #[must_use]
    pub fn new(slug: impl Into<String>, directory: impl Into<PathBuf>) -> Self {
        Self {
            slug: slug.into(),
            directory: directory.into(),
            token: None,
        }
    }

    /// Protects this catalog mount with a scoped bearer token.
    #[must_use]
    pub fn with_token(mut self, token: SecretString) -> Self {
        self.token = Some(token);
        self
    }
}

/// Configuration for [`run_stdio_catalog`].
#[derive(Debug, Clone)]
pub struct StdioCatalogOptions {
    /// Workspace directory holding `.md` prompts and optional `runvil.toml`.
    pub directory: PathBuf,
    /// Preferred daemon port if auto-starting `runvil serve` for live inference.
    pub port: u16,
    /// Idle shutdown timeout passed when auto-starting `runvil serve`.
    pub idle_timeout_secs: Option<u64>,
    /// Optional per-key Brave Search RPS limit.
    pub search_rps: Option<f64>,
    /// Optional per-run task concurrency ceiling.
    pub max_concurrency: Option<NonZeroUsize>,
    /// Skip OS keyring and encrypted vault credential reads.
    pub no_keyring: bool,
    /// Run live inference in-process instead of routing through `runvil serve`.
    pub no_daemon: bool,
    /// Optional override for `daemon.json` run directory.
    pub run_dir: Option<PathBuf>,
    /// Optional isolated vault-only credentials directory (mainly for tests).
    pub credentials_dir: Option<PathBuf>,
}

impl Default for StdioCatalogOptions {
    fn default() -> Self {
        Self {
            directory: PathBuf::new(),
            port: DEFAULT_PORT,
            idle_timeout_secs: Some(agent_service::DEFAULT_IDLE_TIMEOUT_SECS),
            search_rps: None,
            max_concurrency: None,
            no_keyring: false,
            no_daemon: false,
            run_dir: None,
            credentials_dir: None,
        }
    }
}

/// Validates a URL-safe catalog slug for `/mcp/<slug>`.
///
/// A valid slug is 1 to 64 ASCII bytes, starts with a lowercase ASCII letter
/// or digit, contains only lowercase ASCII letters, digits, `-`, or `_`, and
/// is not one of the reserved route names (`health`, `internal`, `mcp`,
/// `openapi`, `runvil`, `v1`).
///
/// # Errors
/// Returns [`McpError::Config`] when `slug` violates the grammar or uses a
/// reserved name.
pub fn validate_catalog_slug(slug: &str) -> Result<(), McpError> {
    if slug.is_empty() || slug.len() > MAX_SLUG_LEN {
        return Err(McpError::Config(format!(
            "catalog slug `{slug}` must be 1 to {MAX_SLUG_LEN} ASCII characters"
        )));
    }
    let bytes = slug.as_bytes();
    if !(bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit()) {
        return Err(McpError::Config(format!(
            "catalog slug `{slug}` must start with a lowercase ASCII letter or digit"
        )));
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'))
    {
        return Err(McpError::Config(format!(
            "catalog slug `{slug}` may contain only lowercase ASCII letters, digits, `-`, or `_`"
        )));
    }
    if RESERVED_SLUGS.contains(&slug) {
        return Err(McpError::Config(format!(
            "catalog slug `{slug}` is reserved"
        )));
    }
    Ok(())
}

pub(crate) fn validate_catalog_mounts(catalogs: &[CatalogMount]) -> Result<(), McpError> {
    let mut seen = BTreeSet::new();
    for mount in catalogs {
        validate_catalog_slug(&mount.slug)?;
        if mount.directory.as_os_str().is_empty() {
            return Err(McpError::Config(format!(
                "catalog `{}` directory path must not be empty",
                mount.slug
            )));
        }
        if !seen.insert(mount.slug.as_str()) {
            return Err(McpError::Config(format!(
                "duplicate catalog slug `{}`",
                mount.slug
            )));
        }
    }
    Ok(())
}

/// Opens each configured prompt catalog offline and builds its
/// [`CatalogSchema`] for OpenAPI 3.1 emission.
///
/// # Errors
/// Returns [`McpError::Config`] if any slug is invalid or duplicated, or if a
/// workspace directory, `runvil.toml` manifest, or published prompt fails to
/// open or parse.
pub async fn load_catalog_schemas(
    catalogs: &[CatalogMount],
) -> Result<Vec<CatalogSchema>, McpError> {
    validate_catalog_mounts(catalogs)?;
    if catalogs.is_empty() {
        return Ok(Vec::new());
    }
    let runtime = SharedRuntime::new()
        .start(
            PluginOptions::default(),
            ModelOptions::default(),
            Startup::Offline,
        )
        .await
        .map_err(|err| McpError::Unavailable(err.message))?;

    let mut schemas = Vec::with_capacity(catalogs.len());
    for mount in catalogs {
        let workspace = runtime
            .open_workspace(&mount.directory)
            .await
            .map_err(|err| {
                McpError::Config(format!("catalog `{}`: {}", mount.slug, err.message))
            })?;
        let published = workspace.published_prompts().map_err(|err| {
            McpError::Config(format!("catalog `{}`: {}", mount.slug, err.message))
        })?;
        schemas.push(CatalogSchema::from_published(
            &mount.slug,
            &published,
            mount.token.is_some(),
        ));
    }
    Ok(schemas)
}

/// Serves a single prompt directory directly over `stdio` as a standalone
/// prompt-catalog MCP server.
///
/// # Errors
/// Returns [`McpError`] if options are invalid, the workspace fails to open or
/// parse its published prompts, or `stdio` transport fails.
pub async fn run_stdio_catalog(options: StdioCatalogOptions) -> Result<(), McpError> {
    crate::server::validate_launch(options.idle_timeout_secs, options.search_rps)?;
    if options.directory.as_os_str().is_empty() {
        return Err(McpError::Config(String::from(
            "workspace directory path must not be empty",
        )));
    }

    let mut builder =
        SharedRuntime::new().with_run_credentials(options.no_keyring, options.credentials_dir);
    let gateway_run_dir = options.run_dir.clone();
    if !options.no_daemon && !options.no_keyring {
        let service_cfg = ServiceConfig {
            port: options.port,
            idle_timeout_secs: options.idle_timeout_secs,
            search_rps: options.search_rps,
            max_concurrency: options.max_concurrency,
            no_keyring: false,
            run_dir: options.run_dir,
            exe_path: None,
        };
        builder = builder.with_gateway_connector(move || {
            let cfg = service_cfg.clone();
            Box::pin(async move {
                let info = agent_service::ensure_running(&cfg).await.map_err(|err| {
                    Error::new(
                        ErrorCode::Unavailable,
                        format!("failed to connect to local Runvil daemon: {err}"),
                        "The local Runvil daemon could not be started or reached.",
                    )
                })?;
                let token = SecretString::new(&info.token)?;
                Ok(GatewayConfig::from_url(&info.base_url())?.with_token(token))
            })
        });
    }

    let runtime = builder
        .start(
            PluginOptions::default(),
            ModelOptions {
                search_rps: options.search_rps,
                ..Default::default()
            },
            Startup::Live,
        )
        .await
        .map_err(|err| McpError::Unavailable(err.message))?;

    let workspace = runtime
        .open_workspace(&options.directory)
        .await
        .map_err(|err| McpError::Config(err.message))?;
    let published = workspace
        .published_prompts()
        .map_err(|err| McpError::Config(err.message))?;

    let mut force_offline = !has_bindings(&workspace.info().models);
    if force_offline
        && !options.no_daemon
        && !options.no_keyring
        && daemon_has_configured_models(gateway_run_dir.as_deref()).await
    {
        force_offline = false;
    }

    let slug = derive_stdio_slug(&options.directory);
    let handler = CatalogHandler::new(
        slug,
        workspace,
        published,
        runtime,
        JobRegistry::new(),
        CatalogSettings {
            search_rps: options.search_rps,
            max_concurrency: options.max_concurrency,
            force_offline,
        },
    );

    let (input, output) = stdio_pipes();
    let transport = AsyncRwTransport::new_server(input, output);
    let running = handler
        .serve(transport)
        .await
        .map_err(|err| McpError::Unavailable(err.to_string()))?;
    let _ = running.waiting().await;
    Ok(())
}

pub(crate) fn has_bindings<K, T>(roles: &BTreeMap<K, runvil_types::RoleAssignment<T>>) -> bool {
    roles.values().any(|assignment| match assignment {
        runvil_types::RoleAssignment::Scalar(_) => true,
        runvil_types::RoleAssignment::List(members) => !members.is_empty(),
    })
}

async fn daemon_has_configured_models(run_dir: Option<&std::path::Path>) -> bool {
    let dir = run_dir.map_or_else(agent_service::run_dir, std::path::Path::to_path_buf);
    let Ok(Some((info, _health))) = agent_service::read_live_daemon(&dir).await else {
        return false;
    };
    let Ok(token) = SecretString::new(&info.token) else {
        return false;
    };
    let Ok(config) = GatewayConfig::from_url(&info.base_url()) else {
        return false;
    };
    let Ok(broker) = GatewayBroker::new(config.with_token(token)) else {
        return false;
    };
    let Ok(list) = broker.fetch_models(None, Some(false)).await else {
        return false;
    };
    let Ok((catalog, selection)) = list.into_parts() else {
        return false;
    };
    !catalog.models().is_empty()
        || selection.selected_model.is_some()
        || has_bindings(&selection.roles)
}

fn derive_stdio_slug(directory: &std::path::Path) -> String {
    let raw = directory
        .file_name()
        .and_then(std::ffi::OsStr::to_str)
        .unwrap_or("workspace");
    let mut slug = String::with_capacity(raw.len().min(MAX_SLUG_LEN));
    for ch in raw.chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_lowercase() || lower.is_ascii_digit() || matches!(lower, '-' | '_') {
            slug.push(lower);
        } else {
            slug.push('-');
        }
        if slug.len() >= MAX_SLUG_LEN {
            break;
        }
    }
    let trimmed = slug.trim_matches(['-', '_']).to_owned();
    if validate_catalog_slug(&trimmed).is_ok() {
        trimmed
    } else {
        String::from("workspace")
    }
}

pub(crate) fn tool_from_published(published: &PublishedPrompt) -> Tool {
    let descriptor = &published.tool;
    let input = descriptor
        .input_schema()
        .as_object()
        .cloned()
        .unwrap_or_else(|| {
            JsonObject::from_iter([("type".into(), Value::String(String::from("object")))])
        });
    let mut tool = Tool::new(
        descriptor.name().to_owned(),
        descriptor.description().to_owned(),
        input,
    );
    if let Some(title) = descriptor.title() {
        tool = tool.with_title(title.to_owned());
    }
    let has_any_hint = descriptor.read_only_hint().is_some()
        || descriptor.destructive_hint().is_some()
        || descriptor.idempotent_hint().is_some()
        || descriptor.open_world_hint().is_some();
    if has_any_hint {
        let mut annotations = ToolAnnotations::new();
        if let Some(value) = descriptor.read_only_hint() {
            annotations = annotations.read_only(value);
        }
        if let Some(value) = descriptor.destructive_hint() {
            annotations = annotations.destructive(value);
        }
        if let Some(value) = descriptor.idempotent_hint() {
            annotations = annotations.idempotent(value);
        }
        if let Some(value) = descriptor.open_world_hint() {
            annotations = annotations.open_world(value);
        }
        tool = tool.with_annotations(annotations);
    }
    tool
}

pub(crate) fn format_catalog_result(payload: &Value, is_error: bool) -> CallToolResult {
    let payload = Redactor::from_env(None).redact_json(payload);
    if is_error {
        let message = payload["error_text"]
            .as_str()
            .or_else(|| payload["status"].as_str())
            .unwrap_or("Tool execution failed.")
            .to_owned();
        return CallToolResult::error(vec![ContentBlock::text(message)]);
    }
    let text = payload["output"].as_str().unwrap_or_default().to_owned();
    CallToolResult::success(vec![ContentBlock::text(text)])
}

#[derive(Clone, Copy)]
pub(crate) struct CatalogSettings {
    pub(crate) search_rps: Option<f64>,
    pub(crate) max_concurrency: Option<NonZeroUsize>,
    pub(crate) force_offline: bool,
}

#[derive(Clone)]
pub(crate) struct CatalogHandler {
    inner: Arc<CatalogInner>,
}

struct CatalogInner {
    slug: String,
    scope: TaskScope,
    workspace: Workspace,
    tools: Vec<Tool>,
    by_name: BTreeMap<String, PublishedPrompt>,
    runtime: SharedRuntime,
    jobs: Arc<JobRegistry>,
    default_search_rps: Option<f64>,
    default_max_concurrency: Option<NonZeroUsize>,
    force_offline: bool,
}

impl CatalogHandler {
    pub(crate) fn new(
        slug: String,
        workspace: Workspace,
        published: Vec<PublishedPrompt>,
        runtime: SharedRuntime,
        jobs: Arc<JobRegistry>,
        settings: CatalogSettings,
    ) -> Self {
        let tools = published.iter().map(tool_from_published).collect();
        let by_name = published
            .into_iter()
            .map(|entry| (entry.tool.name().to_owned(), entry))
            .collect();
        let scope = TaskScope::Catalog(slug.clone());
        Self {
            inner: Arc::new(CatalogInner {
                slug,
                scope,
                workspace,
                tools,
                by_name,
                runtime,
                jobs,
                default_search_rps: settings.search_rps,
                default_max_concurrency: settings.max_concurrency,
                force_offline: settings.force_offline,
            }),
        }
    }

    pub(crate) fn tools(&self) -> &[Tool] {
        &self.inner.tools
    }
}

impl ServerHandler for CatalogHandler {
    fn get_info(&self) -> ServerConfig {
        let capabilities = ServerCapabilities::builder()
            .enable_tools()
            .enable_tasks()
            .build();
        ServerConfig::new(capabilities)
            .with_server_info(
                Implementation::new(
                    format!("runvil-catalog-{}", self.inner.slug),
                    env!("CARGO_PKG_VERSION"),
                )
                .with_title(format!("Runvil Prompt Catalog: {}", self.inner.slug)),
            )
            .with_instructions(format!(
                "Runvil prompt catalog `{}`. Call any advertised tool directly with its declared arguments.",
                self.inner.slug
            ))
    }

    fn initialize(
        &self,
        request: InitializeRequestParams,
        ctx: Context,
    ) -> impl Future<Output = Result<InitializeResult, ErrorData>> + Send {
        let result = self.negotiate_initialize(&request);
        ctx.peer.set_peer_info(request);
        ready(result.map(|mut info| {
            info.capabilities.extensions = None;
            info
        }))
    }

    fn discover(
        &self,
        _: Context,
    ) -> impl Future<Output = Result<DiscoverResult, ErrorData>> + Send {
        ready(Ok(DiscoverResult::from_server_info(
            self.supported_protocol_versions().into_owned(),
            self.get_info(),
        )
        .with_ttl_ms(CATALOG_TTL_MS)
        .with_cache_scope(CacheScope::Private)))
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        self.inner.tools.iter().find(|t| t.name == name).cloned()
    }

    fn list_tools(
        &self,
        _: Option<PaginatedRequestParams>,
        _: Context,
    ) -> impl Future<Output = Result<ListToolsResult, ErrorData>> + Send {
        ready(Ok(ListToolsResult::with_all_items(
            self.inner.tools.clone(),
        )
        .with_ttl_ms(CATALOG_TTL_MS)
        .with_cache_scope(CacheScope::Private)))
    }

    async fn call_tool(
        &self,
        params: CallToolRequestParams,
        ctx: Context,
    ) -> Result<CallToolResponse, ErrorData> {
        let entry = self
            .inner
            .by_name
            .get(params.name.as_ref())
            .ok_or_else(|| {
                ErrorData::invalid_params(
                    format!(
                        "Unknown catalog tool `{}`. Refresh tools/list.",
                        params.name
                    ),
                    None,
                )
            })?;
        if params.input_responses.is_some() || params.request_state.is_some() {
            return Err(ErrorData::invalid_params(
                "This catalog tool has no pending interactive input.",
                None,
            ));
        }

        let input = params
            .arguments
            .filter(|args| !args.is_empty())
            .map(|args| InputSource::Inline(Value::Object(args).to_string()));
        let mut request = self.inner.workspace.prompt(&entry.prompt_name);
        request.input = input;
        request.workdir = None;
        request.max_concurrency = self.inner.default_max_concurrency;
        request.model.search_rps = self.inner.default_search_rps;
        request.model.offline = self.inner.force_offline;

        let spec = JobSpec {
            label: entry.tool.name().to_owned(),
            journal_path: None,
            no_journal_note: None,
            scope: self.inner.scope.clone(),
        };
        let job_id =
            match self
                .inner
                .jobs
                .spawn_run(request, self.inner.runtime.clone(), spec, None)
            {
                Ok(id) => id,
                Err(AdmissionError::Capacity) => {
                    return Ok(CallToolResult::error(vec![ContentBlock::text(
                        "The daemon job queue is full. Retry shortly.",
                    )])
                    .into());
                }
                Err(AdmissionError::Conflict) => {
                    return Ok(CallToolResult::error(vec![ContentBlock::text(
                        "Catalog job submission conflict.",
                    )])
                    .into());
                }
            };

        let accepts_tasks = modern(&ctx)
            && ctx
                .client_capabilities()
                .is_some_and(|caps| caps.supports_tasks());
        if accepts_tasks && let Some(task) = self.inner.jobs.create_task(&job_id) {
            return Ok(CallToolResponse::Task(task));
        }

        let jobs = Arc::clone(&self.inner.jobs);
        let id = job_id.clone();
        let waited = run_with_progress(&ctx, move |progress| {
            Box::pin(async move { jobs.wait_job(&id, None, progress.as_ref()).await })
        })
        .await;

        let Some((payload, is_error)) = waited else {
            return Ok(CallToolResult::error(vec![ContentBlock::text(
                "Catalog job disappeared before completion.",
            )])
            .into());
        };
        let redacted = self.inner.runtime.redactor().redact_json(&payload);
        Ok(format_catalog_result(&redacted, is_error).into())
    }

    fn get_task(
        &self,
        params: GetTaskParams,
        ctx: Context,
    ) -> impl Future<Output = Result<GetTaskResult, ErrorData>> + Send {
        ready(get_scoped_task(
            &self.inner.jobs,
            &params,
            &ctx,
            &self.inner.scope,
            &self.inner.runtime.redactor(),
        ))
    }

    fn cancel_task(
        &self,
        params: CancelTaskParams,
        ctx: Context,
    ) -> impl Future<Output = Result<(), ErrorData>> + Send {
        ready(cancel_scoped_task(
            &self.inner.jobs,
            &params,
            &ctx,
            &self.inner.scope,
        ))
    }

    fn update_task(
        &self,
        params: UpdateTaskParams,
        ctx: Context,
    ) -> impl Future<Output = Result<(), ErrorData>> + Send {
        ready(update_scoped_task(
            &self.inner.jobs,
            &params,
            &ctx,
            &self.inner.scope,
        ))
    }
}

#[cfg(test)]
mod tests {
    use runvil_types::ToolDescriptor;
    use serde_json::json;

    use super::*;

    #[test]
    fn validates_catalog_slugs_and_rejects_invalid_or_reserved_names() {
        for ok in ["wg21", "mrdocs-checks", "a1_b2", "0abc", "x"] {
            assert!(validate_catalog_slug(ok).is_ok(), "{ok}");
        }
        assert!(validate_catalog_slug(&"a".repeat(MAX_SLUG_LEN)).is_ok());

        for bad in [
            "",
            "-leading",
            "_leading",
            "UpperCase",
            "has/slash",
            "has.dot",
            "has space",
            "mcp",
            "health",
            "openapi",
            "v1",
            "runvil",
            "internal",
            &"a".repeat(MAX_SLUG_LEN + 1),
        ] {
            assert!(
                matches!(validate_catalog_slug(bad), Err(McpError::Config(_))),
                "expected invalid slug: {bad:?}"
            );
        }
    }

    #[test]
    fn catalog_mount_debug_redacts_token() {
        let mount = CatalogMount::new("wg21", PathBuf::from("prompts"))
            .with_token(SecretString::new("super-secret-catalog-token").unwrap());
        let debug = format!("{mount:?}");
        assert!(!debug.contains("super-secret-catalog-token"), "{debug}");
        assert!(debug.contains("wg21"), "{debug}");
    }

    #[test]
    fn tool_from_published_maps_all_descriptor_fields_and_preserves_unset_hints() {
        let full = PublishedPrompt {
            prompt_name: String::from("check-overloads.md"),
            tool: Arc::new(
                ToolDescriptor::new(
                    "check_overload_lifetimes",
                    "Verify view vs owned rules.",
                    json!({
                        "type": "object",
                        "properties": { "declaration": { "type": "string" } },
                        "required": ["declaration"]
                    }),
                )
                .with_title("Check C++ overloads")
                .with_read_only_hint(Some(true))
                .with_destructive_hint(Some(false))
                .with_idempotent_hint(Some(true))
                .with_open_world_hint(Some(false)),
            ),
        };
        let mapped = serde_json::to_value(tool_from_published(&full)).unwrap();
        assert_eq!(mapped["name"], "check_overload_lifetimes");
        assert_eq!(mapped["title"], "Check C++ overloads");
        assert_eq!(mapped["description"], "Verify view vs owned rules.");
        assert_eq!(mapped["inputSchema"]["required"], json!(["declaration"]));
        assert_eq!(
            mapped["annotations"],
            json!({
                "readOnlyHint": true,
                "destructiveHint": false,
                "idempotentHint": true,
                "openWorldHint": false
            })
        );

        let minimal = PublishedPrompt {
            prompt_name: String::from("plain.md"),
            tool: Arc::new(ToolDescriptor::new(
                "plain_tool",
                "Plain description.",
                json!({ "type": "object", "properties": {} }),
            )),
        };
        let mapped_min = serde_json::to_value(tool_from_published(&minimal)).unwrap();
        assert!(mapped_min.get("title").is_none());
        assert!(mapped_min.get("annotations").is_none());
    }

    #[test]
    fn format_catalog_result_omits_internal_handles_and_preserves_errors() {
        let ok = format_catalog_result(
            &json!({
                "job_id": "job-123",
                "status": "completed",
                "output": "clean answer",
                "next_step": "runvil_get_job"
            }),
            false,
        );
        assert_ne!(ok.is_error, Some(true));
        assert!(ok.structured_content.is_none());
        assert_eq!(ok.content[0].as_text().unwrap().text, "clean answer");

        let err = format_catalog_result(
            &json!({
                "job_id": "job-456",
                "status": "failed",
                "error_text": "error[args.invalid]: missing declaration"
            }),
            true,
        );
        assert_eq!(err.is_error, Some(true));
        assert!(err.structured_content.is_none());
        assert_eq!(
            err.content[0].as_text().unwrap().text,
            "error[args.invalid]: missing declaration"
        );
    }

    #[test]
    fn only_nonempty_lists_enable_live_catalog_calls() {
        let mut models = BTreeMap::from([("clerks", agent_host::RoleAssignment::List(vec![]))]);
        assert!(!has_bindings(&models));
        models.insert(
            "clerks",
            agent_host::RoleAssignment::List(vec!["local/m".into()]),
        );
        assert!(has_bindings(&models));
    }

    #[tokio::test]
    async fn daemon_has_configured_models_detects_live_daemon_role_selection() {
        let dir = tempfile::tempdir().unwrap();
        let run_dir = dir.path().join("run");
        let creds_dir = dir.path().join("creds");
        assert!(!daemon_has_configured_models(Some(&run_dir)).await);

        let store = agent_auth::CredentialStore::open_vault_only(creds_dir.clone());
        store.set_default_model(Some("openai/gpt-5")).unwrap();

        let handle = crate::start_server(crate::ServeOptions {
            port: 0,
            no_keyring: false,
            run_dir: Some(run_dir.clone()),
            credentials_dir: Some(creds_dir),
            publish_daemon_file: true,
            ..crate::ServeOptions::default()
        })
        .await
        .unwrap();

        assert!(daemon_has_configured_models(Some(&run_dir)).await);
        handle.shutdown().await;
    }
}
