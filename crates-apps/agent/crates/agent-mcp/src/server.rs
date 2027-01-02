//! Loopback HTTP daemon sharing one port across `/mcp`, `/v1/models`,
//! `/runvil/v1/infer`, `/runvil/v1/probe-tools`, `/runvil/v1/search`, `/runvil/v1/shutdown`,
//! `/openapi.json`, and `/health`.

mod gateway;
mod sessions;

use std::convert::Infallible;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use agent_host::SharedRuntime;
use agent_service::{
    DEFAULT_PORT, DaemonInfo, current_build_id, remove_daemon_file, run_dir, write_daemon_file,
};
use bytes::Bytes;
use http::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HOST, ORIGIN};
use http::{HeaderMap, HeaderValue, Method, Request, Response, StatusCode};
use http_body_util::{BodyExt as _, Full, combinators::BoxBody};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use hyper_util::server::graceful::GracefulShutdown;
use rmcp::model::ProtocolVersion;
use rmcp::transport::common::http_header::{
    EVENT_STREAM_MIME_TYPE, HEADER_MCP_PROTOCOL_VERSION, JSON_MIME_TYPE,
};
use rmcp::transport::{StreamableHttpServerConfig, StreamableHttpService};
use serde_json::Value;
use subtle::ConstantTimeEq as _;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use tokio::net::TcpListener;
use tokio::sync::watch;

use self::sessions::Sessions;
use crate::catalog::{CatalogHandler, CatalogMount, CatalogSettings, validate_catalog_mounts};
use crate::error::McpError;
use crate::jobs::JobRegistry;
use crate::model_sheet;
use crate::protocol::Handler;
use crate::schema::{
    CatalogSchema, HttpRoute, ROUTE_HEALTH, ROUTE_INFER, ROUTE_MCP, ROUTE_MCP_SLASH, ROUTE_MODELS,
    ROUTE_OPENAPI, ROUTE_PROBE_TOOLS, ROUTE_RELOAD, ROUTE_SEARCH, ROUTE_SHUTDOWN, health_payload,
    openapi_bytes, openapi_document_with_catalogs, reload_payload, shutdown_payload,
};
use crate::tools::ToolContext;

const MAX_POST_BODY_BYTES: usize = 4 * 1024 * 1024;
const GRACEFUL_DRAIN_DEADLINE: Duration = Duration::from_secs(5);
const IDLE_CHECK_INTERVAL: Duration = Duration::from_secs(2);

type RespBody = BoxBody<Bytes, Infallible>;

/// Configuration options for [`serve`] and [`start_server`].
#[derive(Debug, Clone)]
pub struct ServeOptions {
    /// Loopback port on `127.0.0.1` (`0` selects an ephemeral port).
    pub port: u16,
    /// Optional idle shutdown window (seconds) once `active_jobs == 0`.
    pub idle_timeout_secs: Option<u64>,
    /// Optional per-key search rate passed to the Web Plugin for each run.
    pub search_rps: Option<f64>,
    /// Optional per-run task concurrency ceiling (defaults to Runvil's built-in 8).
    pub max_concurrency: Option<std::num::NonZeroUsize>,
    /// Disable OS keyring / encrypted vault credential reads.
    pub no_keyring: bool,
    /// Optional directory for `daemon.json` (defaults to [`agent_service::run_dir`]).
    pub run_dir: Option<PathBuf>,
    /// Optional isolated vault-only credentials directory (mainly for tests).
    pub credentials_dir: Option<PathBuf>,
    /// Whether to write and clean up `daemon.json` (default `true`).
    pub publish_daemon_file: bool,
    /// Optional prompt catalogs mounted at `/mcp/<slug>`.
    pub catalogs: Vec<CatalogMount>,
    /// Enable background 24-hour refresh of `cloud-provider-models.json.gz`.
    /// Defaults to `false` for embedded/test launches; `runvil serve` enables
    /// this unless `--no-sheet-refresh` or `RUNVIL_NO_SHEET_REFRESH` is set.
    pub refresh_model_sheet: bool,
    /// Optional cache directory for `cloud-provider-models.json.gz` (defaults
    /// to `~/.runvil/cache` when refresh is enabled).
    pub model_sheet_cache_dir: Option<PathBuf>,
    /// Optional sheet download URL override (mainly for loopback tests).
    pub model_sheet_url: Option<String>,
}

impl Default for ServeOptions {
    fn default() -> Self {
        Self {
            port: DEFAULT_PORT,
            idle_timeout_secs: None,
            search_rps: None,
            max_concurrency: None,
            no_keyring: false,
            run_dir: None,
            credentials_dir: None,
            publish_daemon_file: true,
            catalogs: Vec::new(),
            refresh_model_sheet: false,
            model_sheet_cache_dir: None,
            model_sheet_url: None,
        }
    }
}

/// Handle to a running loopback MCP HTTP daemon returned by [`start_server`].
/// Dropping the handle requests shutdown. Await [`ServerHandle::shutdown`]
/// to wait for the listener and discovery file to be cleaned up.
#[must_use = "dropping the handle requests daemon shutdown"]
#[derive(Debug)]
pub struct ServerHandle {
    addr: SocketAddr,
    daemon_token: String,
    shutdown_tx: watch::Sender<bool>,
    join: tokio::task::JoinHandle<()>,
}

impl ServerHandle {
    /// Bound `127.0.0.1:<port>` socket address.
    #[must_use]
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Base loopback URL (`http://127.0.0.1:<port>`).
    #[must_use]
    pub fn base_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.addr.port())
    }

    /// MCP Streamable HTTP endpoint URL (`http://127.0.0.1:<port>/mcp`).
    #[must_use]
    pub fn mcp_url(&self) -> String {
        format!("http://127.0.0.1:{}/mcp", self.addr.port())
    }

    /// Mounted prompt-catalog MCP endpoint URL (`http://127.0.0.1:<port>/mcp/<slug>`).
    #[must_use]
    pub fn catalog_url(&self, slug: &str) -> String {
        format!("http://127.0.0.1:{}/mcp/{slug}", self.addr.port())
    }

    /// Bearer token recorded in `daemon.json` for authenticated daemon routes.
    #[must_use]
    pub fn daemon_token(&self) -> &str {
        &self.daemon_token
    }

    /// Triggers graceful shutdown and waits for the server task to finish.
    pub async fn shutdown(self) {
        let _ = self.shutdown_tx.send(true);
        self.wait().await;
    }

    /// Waits until the server exits on its own (shutdown signal or idle timeout).
    pub async fn wait(mut self) {
        let _ = (&mut self.join).await;
    }
}

impl Drop for ServerHandle {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
    }
}

struct MountedCatalog {
    slug: String,
    token: Option<runvil_types::SecretString>,
    service: StreamableHttpService<CatalogHandler, Sessions>,
    schema: CatalogSchema,
}

struct DaemonState {
    port: u16,
    started_at: Instant,
    build_id: String,
    daemon_token: String,
    runtime: SharedRuntime,
    mcp: StreamableHttpService<Handler, Sessions>,
    catalogs: Vec<MountedCatalog>,
    jobs: Arc<JobRegistry>,
    active_gateway_calls: Arc<AtomicU64>,
    last_request: Arc<Mutex<Instant>>,
    shutdown_tx: watch::Sender<bool>,
}

impl DaemonState {
    fn touch(&self) {
        let mut last = self
            .last_request
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *last = Instant::now();
    }

    fn active_gateway_work(&self) -> u64 {
        // Count provider attempts, not HTTP waiters: an attempt can outlive
        // every connection, and multiple callers can share it.
        self.active_gateway_calls.load(Ordering::Acquire)
            + agent_host::active_tool_probes(&self.runtime)
    }

    fn active_jobs(&self) -> u64 {
        self.jobs.active_count() + self.active_gateway_work()
    }

    fn idle_secs(&self) -> u64 {
        if self.active_gateway_work() > 0 {
            self.touch();
            return 0;
        }
        let last = self
            .last_request
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        self.jobs.idle_secs(*last)
    }
}

pub(crate) fn validate_launch(
    idle_timeout_secs: Option<u64>,
    search_rps: Option<f64>,
) -> Result<(), McpError> {
    if idle_timeout_secs == Some(0) {
        return Err(McpError::Config("Idle timeout must be positive.".into()));
    }
    if let Some(rps) = search_rps {
        runvil_host::client::RateLimit::per_second(rps)
            .map_err(|err| McpError::Config(err.message))?;
    }
    Ok(())
}

/// Starts the loopback MCP HTTP daemon in the background and returns its
/// [`ServerHandle`].
///
/// # Errors
/// Returns [`McpError`] if binding `127.0.0.1:<port>` or writing `daemon.json`
/// fails.
pub async fn start_server(options: ServeOptions) -> Result<ServerHandle, McpError> {
    validate_launch(options.idle_timeout_secs, options.search_rps)?;
    validate_catalog_mounts(&options.catalogs)?;

    let listener = TcpListener::bind(("127.0.0.1", options.port))
        .await
        .map_err(|err| {
            McpError::Io(std::io::Error::new(
                err.kind(),
                format!("binding MCP server on 127.0.0.1:{}: {err}", options.port),
            ))
        })?;
    let addr = listener.local_addr().map_err(|err| {
        McpError::Io(std::io::Error::new(
            err.kind(),
            format!("reading MCP server local address: {err}"),
        ))
    })?;
    let port = addr.port();
    let daemon_token = random_hex(24);
    let build_id = current_build_id();

    let tools = ToolContext {
        runtime: SharedRuntime::new()
            .with_run_credentials(options.no_keyring, options.credentials_dir.clone())
            .start(
                agent_host::PluginOptions::default(),
                agent_host::ModelOptions {
                    search_rps: options.search_rps,
                    ..Default::default()
                },
                agent_host::Startup::Live,
            )
            .await
            .map_err(|e| McpError::Unavailable(e.message))?,
        workspaces: Arc::default(),
        jobs: JobRegistry::new(),
        no_keyring: options.no_keyring,
        default_search_rps: options.search_rps,
        default_max_concurrency: options.max_concurrency,
        credentials_dir: options.credentials_dir,
    };
    let runtime = tools.runtime.clone();
    let jobs = Arc::clone(&tools.jobs);
    let mounted_catalogs = mount_catalogs(
        &options.catalogs,
        &runtime,
        &jobs,
        options.search_rps,
        options.max_concurrency,
    )
    .await?;
    let mcp = StreamableHttpService::new(
        move || Ok(Handler::new(tools.clone())),
        Arc::new(Sessions::default()),
        http_service_config(),
    );
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    let state = Arc::new(DaemonState {
        port,
        started_at: Instant::now(),
        build_id: build_id.clone(),
        daemon_token: daemon_token.clone(),
        runtime,
        mcp,
        catalogs: mounted_catalogs,
        jobs,
        active_gateway_calls: Arc::new(AtomicU64::new(0)),
        last_request: Arc::new(Mutex::new(Instant::now())),
        shutdown_tx: shutdown_tx.clone(),
    });

    let daemon_dir = if options.publish_daemon_file {
        let dir = options.run_dir.clone().unwrap_or_else(run_dir);
        let info = DaemonInfo {
            process_start_time: DaemonInfo::current_start_time(),
            port,
            pid: std::process::id(),
            token: daemon_token.clone(),
            version: String::from(env!("CARGO_PKG_VERSION")),
            build_id,
            started_at: OffsetDateTime::now_utc().format(&Rfc3339).map_err(|err| {
                McpError::Io(std::io::Error::other(format!(
                    "formatting MCP server start timestamp: {err}"
                )))
            })?,
        };
        write_daemon_file(&dir, &info)?;
        Some((dir, info))
    } else {
        None
    };

    let idle_secs = options.idle_timeout_secs;
    let refresh_task = model_sheet::start_for_server(
        options.refresh_model_sheet,
        options.model_sheet_cache_dir.as_deref(),
        options.model_sheet_url,
        &shutdown_tx,
    );
    let join = tokio::spawn(run_accept_loop(
        listener,
        state,
        shutdown_rx,
        idle_secs,
        daemon_dir,
        refresh_task,
    ));

    Ok(ServerHandle {
        addr,
        daemon_token,
        shutdown_tx,
        join,
    })
}

/// Runs the loopback MCP HTTP daemon in the foreground until `Ctrl+C`,
/// `POST /runvil/v1/shutdown`, or optional `--idle-timeout` elapses.
///
/// # Errors
/// Returns [`McpError`] if binding or `daemon.json` publication fails.
pub async fn serve(options: ServeOptions) -> Result<(), McpError> {
    let mut handle = start_server(options).await?;
    eprintln!("Runvil MCP daemon listening at {}", handle.mcp_url());

    tokio::select! {
        _ = &mut handle.join => Ok(()),
        _ = tokio::signal::ctrl_c() => {
            eprintln!("\nShutting down Runvil MCP daemon...");
            handle.shutdown().await;
            Ok(())
        }
    }
}

async fn run_accept_loop(
    listener: TcpListener,
    state: Arc<DaemonState>,
    mut shutdown_rx: watch::Receiver<bool>,
    idle_timeout_secs: Option<u64>,
    daemon_dir: Option<(PathBuf, DaemonInfo)>,
    refresh_task: Option<tokio::task::JoinHandle<()>>,
) {
    let graceful = GracefulShutdown::new();
    let mut idle_tick = tokio::time::interval(IDLE_CHECK_INTERVAL);
    idle_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            biased;
            change = shutdown_rx.changed() => {
                if change.is_err() || *shutdown_rx.borrow() {
                    break;
                }
            }
            _ = idle_tick.tick() => {
                if let Some(limit) = idle_timeout_secs
                    && state.idle_secs() >= limit
                {
                    break;
                }
            }
            accepted = listener.accept() => {
                let Ok((stream, _peer)) = accepted else {
                    continue;
                };
                // Eliminate 40ms Linux / 200ms Windows Nagle + Delayed ACK stalls.
                let _ = stream.set_nodelay(true);
                let io = TokioIo::new(stream);
                let st = Arc::clone(&state);
                let svc = service_fn(move |req| handle_http(req, Arc::clone(&st)));
                let conn = http1::Builder::new()
                    .keep_alive(true)
                    .serve_connection(io, svc);
                let fut = graceful.watch(conn);
                tokio::spawn(async move {
                    let _ = fut.await;
                });
            }
        }
    }

    drop(listener);
    agent_host::shutdown_probes(&state.runtime).await;
    state.mcp.config.cancellation_token.cancel();
    for catalog in &state.catalogs {
        catalog.service.config.cancellation_token.cancel();
    }
    if let Some(task) = refresh_task {
        task.abort();
        let _ = task.await;
    }
    let _ = tokio::time::timeout(GRACEFUL_DRAIN_DEADLINE, graceful.shutdown()).await;

    if let Some((dir, info)) = daemon_dir {
        let _ = remove_daemon_file(&dir, Some(&info));
    }
}

fn http_service_config() -> StreamableHttpServerConfig {
    StreamableHttpServerConfig::default()
        .with_legacy_session_mode(true)
        .with_stateless_protocol_metadata_required(true)
        .with_json_response(true)
        .with_sse_retry(None)
        .with_max_request_body_bytes(MAX_POST_BODY_BYTES)
}

async fn mount_catalogs(
    mounts: &[CatalogMount],
    runtime: &SharedRuntime,
    jobs: &Arc<JobRegistry>,
    search_rps: Option<f64>,
    max_concurrency: Option<std::num::NonZeroUsize>,
) -> Result<Vec<MountedCatalog>, McpError> {
    let mut mounted = Vec::with_capacity(mounts.len());
    for mount in mounts {
        let workspace = runtime
            .open_workspace(&mount.directory)
            .await
            .map_err(|err| {
                McpError::Config(format!("catalog `{}`: {}", mount.slug, err.message))
            })?;
        let published = workspace.published_prompts().map_err(|err| {
            McpError::Config(format!("catalog `{}`: {}", mount.slug, err.message))
        })?;
        let force_offline = !crate::catalog::has_bindings(&workspace.info().models);
        let handler = CatalogHandler::new(
            mount.slug.clone(),
            workspace,
            published,
            runtime.clone(),
            Arc::clone(jobs),
            CatalogSettings {
                search_rps,
                max_concurrency,
                force_offline,
            },
        );
        let schema = CatalogSchema::from_tools(&mount.slug, handler.tools(), mount.token.is_some());
        let service = StreamableHttpService::new(
            move || Ok(handler.clone()),
            Arc::new(Sessions::default()),
            http_service_config(),
        );
        mounted.push(MountedCatalog {
            slug: mount.slug.clone(),
            token: mount.token.clone(),
            service,
            schema,
        });
    }
    Ok(mounted)
}

pub(crate) fn match_catalog_slug(path: &str) -> Option<&str> {
    let rest = path.strip_prefix("/mcp/")?;
    let slug = rest.strip_suffix('/').unwrap_or(rest);
    if slug.is_empty() || slug.contains('/') {
        return None;
    }
    Some(slug)
}

pub(crate) fn match_route(method: &Method, path: &str) -> Option<HttpRoute> {
    match (method, path) {
        (&Method::GET, ROUTE_HEALTH) => Some(HttpRoute::Health),
        (&Method::GET, ROUTE_OPENAPI) => Some(HttpRoute::OpenApi),
        (_, ROUTE_MCP | ROUTE_MCP_SLASH) => Some(HttpRoute::Mcp),
        (&Method::GET, ROUTE_MODELS) => Some(HttpRoute::Models),
        (&Method::POST, ROUTE_INFER) => Some(HttpRoute::Infer),
        (&Method::POST, ROUTE_PROBE_TOOLS) => Some(HttpRoute::ProbeTools),
        (&Method::POST, ROUTE_SEARCH) => Some(HttpRoute::Search),
        (&Method::POST, ROUTE_RELOAD) => Some(HttpRoute::Reload),
        (&Method::POST, ROUTE_SHUTDOWN) => Some(HttpRoute::Shutdown),
        _ => None,
    }
}

async fn handle_http(
    mut req: Request<Incoming>,
    state: Arc<DaemonState>,
) -> Result<Response<RespBody>, Infallible> {
    if !valid_loopback_host(req.headers(), state.port) || !valid_loopback_origin(req.headers()) {
        return Ok(empty_response(StatusCode::FORBIDDEN));
    }
    state.touch();

    match match_route(req.method(), req.uri().path()) {
        Some(HttpRoute::Health) => Ok(handle_health(&state)),
        Some(HttpRoute::OpenApi) => Ok(handle_openapi(req.headers(), &state)),
        Some(HttpRoute::Mcp) => {
            if req.method() == Method::POST {
                accept_legacy_sse(req.headers_mut());
            }
            Ok(state.mcp.handle(req).await)
        }
        Some(HttpRoute::Models) => Ok(gateway::handle_models(req, &state).await),
        Some(HttpRoute::Infer) => Ok(gateway::handle_infer(req, &state).await),
        Some(HttpRoute::ProbeTools) => Ok(gateway::handle_probe_tools(req, &state).await),
        Some(HttpRoute::Search) => Ok(gateway::handle_search(req, &state).await),
        Some(HttpRoute::Reload) => Ok(handle_reload(req.headers(), &state).await),
        Some(HttpRoute::Shutdown) => Ok(handle_shutdown(
            req.headers(),
            &state.daemon_token,
            &state.shutdown_tx,
            state.active_jobs() > 0,
        )),
        None => {
            if let Some(slug) = match_catalog_slug(req.uri().path())
                && let Some(catalog) = state.catalogs.iter().find(|entry| entry.slug == slug)
            {
                if let Some(ref secret) = catalog.token
                    && !valid_bearer(req.headers(), secret.expose_secret())
                {
                    return Ok(empty_response(StatusCode::UNAUTHORIZED));
                }
                if req.method() == Method::POST {
                    accept_legacy_sse(req.headers_mut());
                }
                return Ok(catalog.service.handle(req).await);
            }
            Ok(empty_response(StatusCode::NOT_FOUND))
        }
    }
}

fn handle_openapi(headers: &HeaderMap, state: &DaemonState) -> Response<RespBody> {
    if state.catalogs.is_empty() {
        let mut resp = Response::new(Full::new(openapi_bytes()).boxed());
        resp.headers_mut()
            .insert(CONTENT_TYPE, HeaderValue::from_static(JSON_MIME_TYPE));
        return resp;
    }
    let is_daemon = valid_bearer(headers, &state.daemon_token);
    let visible: Vec<CatalogSchema> = state
        .catalogs
        .iter()
        .filter(|catalog| {
            is_daemon
                || catalog
                    .token
                    .as_ref()
                    .is_none_or(|secret| valid_bearer(headers, secret.expose_secret()))
        })
        .map(|catalog| catalog.schema.clone())
        .collect();
    let doc = openapi_document_with_catalogs(&visible);
    json_response(&doc)
}

// Some legacy proxies advertise only SSE. The SDK requires both media types
// on POST, but always returns SSE for session requests. Leave current clients
// and explicit quality/exclusion lists to the SDK's normal checks.
fn accept_legacy_sse(headers: &mut HeaderMap) {
    if headers.get_all(ACCEPT).iter().count() == 1
        && headers
            .get(ACCEPT)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.trim().eq_ignore_ascii_case(EVENT_STREAM_MIME_TYPE))
        && headers.get(HEADER_MCP_PROTOCOL_VERSION).is_none_or(|v| {
            v.to_str()
                .is_ok_and(|version| version < ProtocolVersion::NO_INITIALIZE.as_str())
        })
    {
        headers.append(ACCEPT, HeaderValue::from_static(JSON_MIME_TYPE));
    }
}

fn handle_health(state: &DaemonState) -> Response<RespBody> {
    let payload = health_payload(
        &state.build_id,
        std::process::id(),
        state.active_jobs(),
        state.jobs.completed_count(),
        state.started_at.elapsed().as_secs(),
        &ProtocolVersion::LATEST,
    );
    json_response(&payload)
}

async fn handle_reload(headers: &HeaderMap, state: &DaemonState) -> Response<RespBody> {
    if !valid_bearer(headers, &state.daemon_token) {
        return empty_response(StatusCode::UNAUTHORIZED);
    }
    match state.runtime.reload().await {
        Ok(()) => json_response(&reload_payload()),
        Err(mut err) => {
            let redactor = state.runtime.redactor();
            err.message = redactor.redact_str(&err.message).into_owned();
            gateway::gateway_error_response(err)
        }
    }
}

fn handle_shutdown(
    headers: &HeaderMap,
    token: &str,
    shutdown: &watch::Sender<bool>,
    busy: bool,
) -> Response<RespBody> {
    if !valid_bearer(headers, token) {
        return empty_response(StatusCode::UNAUTHORIZED);
    }
    if busy && headers.contains_key("x-runvil-if-idle") {
        return empty_response(StatusCode::CONFLICT);
    }
    let _ = shutdown.send(true);
    json_response(&shutdown_payload())
}

fn valid_bearer(headers: &HeaderMap, expected: &str) -> bool {
    let Some(raw) = headers.get(AUTHORIZATION).and_then(|v| v.to_str().ok()) else {
        return false;
    };
    let Some(token) = raw
        .strip_prefix("Bearer ")
        .or_else(|| raw.strip_prefix("bearer "))
    else {
        return false;
    };
    constant_time_eq(token.trim().as_bytes(), expected.as_bytes())
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && bool::from(a.ct_eq(b))
}

fn valid_loopback_host(headers: &HeaderMap, port: u16) -> bool {
    let mut hosts = headers.get_all(HOST).iter();
    let Some(raw) = hosts.next().and_then(|v| v.to_str().ok()) else {
        return false;
    };
    hosts.next().is_none() && loopback_authority(raw.trim(), Some(port))
}

fn valid_loopback_origin(headers: &HeaderMap) -> bool {
    let mut origins = headers.get_all(ORIGIN).iter();
    let Some(origin) = origins.next() else {
        return true;
    };
    let Some((scheme, authority)) = origin
        .to_str()
        .ok()
        .and_then(|s| s.trim().split_once("://"))
    else {
        return false;
    };
    origins.next().is_none()
        && (scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https"))
        && loopback_authority(authority.strip_suffix('/').unwrap_or(authority), None)
}

fn loopback_authority(raw: &str, expected_port: Option<u16>) -> bool {
    let Ok(authority) = raw.parse::<http::uri::Authority>() else {
        return false;
    };
    let host = authority.host();
    if !matches!(host, "127.0.0.1" | "[::1]") && !host.eq_ignore_ascii_case("localhost") {
        return false;
    }
    (raw == host && expected_port.is_none_or(|port| port == 80))
        || raw
            .strip_prefix(host)
            .and_then(|suffix| suffix.strip_prefix(':'))
            .filter(|digits| digits.bytes().all(|byte| byte.is_ascii_digit()))
            .and_then(|digits| digits.parse::<u16>().ok())
            .is_some_and(|port| expected_port.is_none_or(|expected| expected == port))
}

fn json_response(body: &Value) -> Response<RespBody> {
    let mut resp = Response::new(Full::new(Bytes::from(body.to_string())).boxed());
    resp.headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static(JSON_MIME_TYPE));
    resp
}

fn empty_response(status: StatusCode) -> Response<RespBody> {
    let mut resp = Response::new(Full::new(Bytes::new()).boxed());
    *resp.status_mut() = status;
    resp
}

fn random_hex(num_bytes: usize) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(num_bytes * 2);
    for _ in 0..num_bytes {
        let byte: u8 = rand::random();
        let _ = write!(out, "{byte:02x}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn busy_daemon_rejects_replacement_but_accepts_explicit_stop() {
        let (tx, rx) = watch::channel(false);
        let mut headers = HeaderMap::new();
        headers.insert(AUTHORIZATION, HeaderValue::from_static("Bearer fixture"));
        headers.insert("x-runvil-if-idle", HeaderValue::from_static("1"));
        let reply = handle_shutdown(&headers, "fixture", &tx, true);
        assert_eq!(reply.status(), StatusCode::CONFLICT);
        assert!(!*rx.borrow());
        headers.remove("x-runvil-if-idle");
        let reply = handle_shutdown(&headers, "fixture", &tx, true);
        assert_eq!(reply.status(), StatusCode::OK);
        assert!(*rx.borrow());
    }

    #[test]
    fn proxy_exception_only_accepts_plain_legacy_sse() {
        let mut headers = HeaderMap::new();
        headers.insert(ACCEPT, HeaderValue::from_static(EVENT_STREAM_MIME_TYPE));
        headers.insert(
            "mcp-protocol-version",
            HeaderValue::from_static("2026-07-28"),
        );
        accept_legacy_sse(&mut headers);
        assert_eq!(headers.get_all(ACCEPT).iter().count(), 1);

        headers.remove("mcp-protocol-version");
        accept_legacy_sse(&mut headers);
        assert!(
            headers
                .get_all(ACCEPT)
                .iter()
                .any(|value| value == JSON_MIME_TYPE)
        );

        headers.insert(ACCEPT, HeaderValue::from_static("text/event-stream;q=0"));
        accept_legacy_sse(&mut headers);
        assert_eq!(headers.get_all(ACCEPT).iter().count(), 1);
    }

    #[test]
    fn portless_hosts_use_the_http_default_port() {
        for host in ["localhost", "127.0.0.1", "[::1]"] {
            assert!(!loopback_authority(host, Some(8190)));
            assert!(loopback_authority(host, Some(80)));
            assert!(loopback_authority(host, None));
        }
    }

    #[test]
    fn loopback_guards_check_the_whole_authority() {
        let mut headers = HeaderMap::new();
        headers.insert(HOST, HeaderValue::from_static("localhost:8190"));
        headers.insert(ORIGIN, HeaderValue::from_static("https://[::1]:3000"));
        assert!(valid_loopback_host(&headers, 8190));
        assert!(!valid_loopback_host(&headers, 8191));
        assert!(valid_loopback_origin(&headers));

        headers.append(ORIGIN, HeaderValue::from_static("https://example.org"));
        assert!(!valid_loopback_origin(&headers));
        for origin in [
            "null",
            "https://localhost:80@example.org",
            "http://[::1].example.org",
            "http://[::1].example.org:8190",
        ] {
            headers.insert(ORIGIN, HeaderValue::from_static(origin));
            assert!(!valid_loopback_origin(&headers));
        }
    }

    #[test]
    fn match_catalog_slug_accepts_single_segment_and_rejects_nested_or_bare() {
        assert_eq!(match_catalog_slug("/mcp/wg21"), Some("wg21"));
        assert_eq!(match_catalog_slug("/mcp/wg21/"), Some("wg21"));
        assert_eq!(
            match_catalog_slug("/mcp/mrdocs-checks"),
            Some("mrdocs-checks")
        );
        assert_eq!(match_catalog_slug("/mcp"), None);
        assert_eq!(match_catalog_slug("/mcp/"), None);
        assert_eq!(match_catalog_slug("/mcp/wg21/extra"), None);
        assert_eq!(match_catalog_slug("/health"), None);
    }
}
