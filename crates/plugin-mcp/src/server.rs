//! One configured server: its connection task, HTTP transport guard, state,
//! the tools it listed, and the `tools/call` requests that go to it.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt as _;
use reqwest::header::{HeaderName, HeaderValue};
use rmcp::model::{
    CallToolRequest, CallToolRequestParams, CallToolResult, CancelledNotificationParam,
    ClientCapabilities, ClientConfig, ClientJsonRpcMessage, ClientRequest, ContentBlock,
    Implementation, JsonObject, PaginatedRequestParams, RequestId, ResourceContents, ServerResult,
};
use rmcp::service::{ClientInitializeError, Peer, PeerRequestOptions, RoleClient, RunningService};
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::common::client_side_sse::BoxedSseResponse;
use rmcp::transport::streamable_http_client::{
    StreamableHttpClient, StreamableHttpClientTransportConfig, StreamableHttpError,
    StreamableHttpPostResponse,
};
use rmcp::{ServiceError, ServiceExt};
use runvil_types::{Error, ErrorCode, ToolDescriptor};
use serde_json::{Value, json};
use tokio::runtime::Handle;
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::entry::RemoteEntry;

/// How long a server has to finish the handshake and list its tools.
pub(crate) const STARTUP_DEADLINE: Duration = Duration::from_mins(2);

/// How long a call may take before it fails as a transport error.
const CALL_DEADLINE: Duration = Duration::from_mins(5);

/// Maximum `tools/list` pages accepted from one MCP server.
const MAX_TOOL_PAGES: usize = 64;

/// Maximum tools accepted from one MCP server across all pages.
const MAX_TOOLS: usize = 1_000;

/// Maximum serialized size in bytes of one server's full tool listing.
const MAX_CATALOG_BYTES: usize = 2 * 1024 * 1024;

/// What a content block this change does not know becomes. rmcp's content
/// types are `#[non_exhaustive]`, so a new kind reaches this text.
const UNSUPPORTED: &str = "[unsupported content omitted]";

/// Where a server is. It leaves `Starting` when the first attempt settles
/// and never returns to it. A `Failed` server moves to `Ready` when a later
/// attempt succeeds, and a `Ready` one stays `Ready`.
#[derive(Debug)]
pub(crate) enum State {
    Starting,
    Ready(Ready),
    Failed(String),
}

/// A connected server: the peer calls go through, the tools it listed, and
/// pre-serialized listing views built off the Harness effect loop.
#[derive(Debug)]
pub(crate) struct Ready {
    pub(crate) peer: Peer<RoleClient>,
    /// Shared [`ToolDescriptor`] definitions for every listed MCP tool, keyed by tool name.
    pub(crate) catalog: BTreeMap<String, Arc<ToolDescriptor>>,
    /// Pre-serialized JSON for `get_dynamic_tools(namespace, toolName)`, keyed by tool name.
    pub(crate) tools: BTreeMap<String, String>,
    /// Pre-serialized JSON for `get_dynamic_tools(namespace)`.
    pub(crate) full_json: String,
    /// Pre-built summary entry (without schemas) for `get_dynamic_tools()`.
    pub(crate) summary: Value,
}

/// A server's connection: a watch on the connection task's state, and the
/// task (or `None` when the entry was refused at parse time).
#[derive(Debug)]
pub(crate) struct Server {
    pub(crate) state: watch::Receiver<State>,
    pub(crate) connection: Option<JoinHandle<()>>,
}

impl Drop for Server {
    /// Aborts the connection task, which drops the running service and so
    /// ends the HTTP session.
    fn drop(&mut self) {
        if let Some(connection) = &self.connection {
            connection.abort();
        }
    }
}

/// Lifecycle state of the startup cancellation gate for one connection
/// attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StartupGate {
    Active,
    Cancelled,
    Disarmed,
}

/// Cancels any in-flight startup HTTP request or initialize SSE stream when
/// dropped before [`StartupGuard::disarm`] runs.
struct StartupGuard(Option<watch::Sender<StartupGate>>);

impl StartupGuard {
    fn disarm(mut self) {
        if let Some(tx) = self.0.take() {
            let _ = tx.send(StartupGate::Disarmed);
        }
    }
}

impl Drop for StartupGuard {
    fn drop(&mut self) {
        if let Some(tx) = self.0.take() {
            let _ = tx.send(StartupGate::Cancelled);
        }
    }
}

/// Resolves only when `rx` transitions to [`StartupGate::Cancelled`]; pends
/// forever once disarmed or closed so post-handshake traffic is never aborted.
async fn wait_cancelled(mut rx: watch::Receiver<StartupGate>) {
    let settled = rx
        .wait_for(|state| *state != StartupGate::Active)
        .await
        .map(|s| *s);
    match settled {
        Ok(StartupGate::Cancelled) => {}
        _ => std::future::pending::<()>().await,
    }
}

/// Strips request URLs from `reqwest::Error` before `rmcp` logs or wraps it.
fn scrub_error(error: StreamableHttpError<reqwest::Error>) -> StreamableHttpError<reqwest::Error> {
    match error {
        StreamableHttpError::Client(client) => StreamableHttpError::Client(client.without_url()),
        other => other,
    }
}

/// `StreamableHttpClient` wrapper enforcing no redirects, URL-stripped errors,
/// and startup cancellation over one shared `reqwest::Client`.
#[derive(Clone)]
struct HttpClient {
    inner: reqwest::Client,
    startup: watch::Receiver<StartupGate>,
}

impl HttpClient {
    async fn run_guarded<T, F>(&self, fut: F) -> Result<T, StreamableHttpError<reqwest::Error>>
    where
        F: Future<Output = Result<T, StreamableHttpError<reqwest::Error>>>,
    {
        let gate = *self.startup.borrow();
        match gate {
            StartupGate::Disarmed => fut.await.map_err(scrub_error),
            StartupGate::Cancelled => Err(StreamableHttpError::TransportChannelClosed),
            StartupGate::Active => {
                let cancelled = wait_cancelled(self.startup.clone());
                tokio::select! {
                    biased;
                    () = cancelled => Err(StreamableHttpError::TransportChannelClosed),
                    res = fut => res.map_err(scrub_error),
                }
            }
        }
    }

    fn guard_post(&self, response: StreamableHttpPostResponse) -> StreamableHttpPostResponse {
        match response {
            StreamableHttpPostResponse::Sse(stream, id) => {
                StreamableHttpPostResponse::Sse(self.guard_sse(stream), id)
            }
            other => other,
        }
    }

    /// Wraps an SSE stream returned during startup so dropping [`StartupGuard`]
    /// drops the inner HTTP stream and closes its TCP socket immediately.
    fn guard_sse(&self, stream: BoxedSseResponse) -> BoxedSseResponse {
        if *self.startup.borrow() == StartupGate::Disarmed {
            return stream;
        }
        let startup = self.startup.clone();
        futures_util::stream::unfold((stream, startup), |(mut stream, startup)| async move {
            let gate = *startup.borrow();
            match gate {
                StartupGate::Disarmed => stream.next().await.map(|item| (item, (stream, startup))),
                StartupGate::Cancelled => None,
                StartupGate::Active => {
                    let cancelled = wait_cancelled(startup.clone());
                    tokio::select! {
                        biased;
                        () = cancelled => None,
                        item = stream.next() => item.map(|item| (item, (stream, startup))),
                    }
                }
            }
        })
        .boxed()
    }
}

impl StreamableHttpClient for HttpClient {
    type Error = reqwest::Error;

    async fn post_message(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session_id: Option<Arc<str>>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<StreamableHttpPostResponse, StreamableHttpError<Self::Error>> {
        self.run_guarded(self.inner.post_message(
            uri,
            message,
            session_id,
            auth_header,
            custom_headers,
        ))
        .await
        .map(|response| self.guard_post(response))
    }

    async fn post_message_with_max_sse_event_size(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session_id: Option<Arc<str>>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
        max_sse_event_size: usize,
    ) -> Result<StreamableHttpPostResponse, StreamableHttpError<Self::Error>> {
        self.run_guarded(self.inner.post_message_with_max_sse_event_size(
            uri,
            message,
            session_id,
            auth_header,
            custom_headers,
            max_sse_event_size,
        ))
        .await
        .map(|response| self.guard_post(response))
    }

    async fn delete_session(
        &self,
        uri: Arc<str>,
        session_id: Arc<str>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<(), StreamableHttpError<Self::Error>> {
        self.run_guarded(
            self.inner
                .delete_session(uri, session_id, auth_header, custom_headers),
        )
        .await
    }

    async fn get_stream(
        &self,
        uri: Arc<str>,
        session_id: Option<Arc<str>>,
        last_event_id: Option<String>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<BoxedSseResponse, StreamableHttpError<Self::Error>> {
        self.run_guarded(self.inner.get_stream(
            uri,
            session_id,
            last_event_id,
            auth_header,
            custom_headers,
        ))
        .await
        .map(|s| self.guard_sse(s))
    }

    async fn get_stream_with_max_sse_event_size(
        &self,
        uri: Arc<str>,
        session_id: Option<Arc<str>>,
        last_event_id: Option<String>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
        max_sse_event_size: usize,
    ) -> Result<BoxedSseResponse, StreamableHttpError<Self::Error>> {
        self.run_guarded(self.inner.get_stream_with_max_sse_event_size(
            uri,
            session_id,
            last_event_id,
            auth_header,
            custom_headers,
            max_sse_event_size,
        ))
        .await
        .map(|s| self.guard_sse(s))
    }
}

/// Says what went wrong in the handshake from the error's kind alone: rmcp's
/// `Display` text for a transport failure carries the request URL, which may
/// hold an `${env:NAME}` value.
fn handshake_cause(error: &ClientInitializeError) -> String {
    match error {
        ClientInitializeError::TransportError { context, .. } => {
            format!("the transport failed while {context}")
        }
        ClientInitializeError::ConnectionClosed(_) => "the server closed the connection".to_owned(),
        ClientInitializeError::JsonRpcError(_) => {
            "the server answered the handshake with an error".to_owned()
        }
        ClientInitializeError::NoCompatibleProtocolVersion { .. } => {
            "the server and this client share no protocol version".to_owned()
        }
        ClientInitializeError::Cancelled => "the handshake was canceled".to_owned(),
        _ => "the server's answer was not a valid initialize result".to_owned(),
    }
}

/// The wait before the next attempt after `failures` failed ones: one
/// second, doubling, at most a minute.
fn retry_delay(failures: u32) -> Duration {
    Duration::from_secs(1 << failures.min(6)).min(Duration::from_mins(1))
}

/// Serializes a string as compact JSON.
fn json_str(text: &str) -> Result<String, String> {
    serde_json::to_string(text)
        .map_err(|_| "the MCP server's tool catalog could not be serialized".to_owned())
}

/// Converts an MCP [`rmcp::model::Tool`] from `namespace` into a unified
/// [`ToolDescriptor`].
fn mcp_tool_info(namespace: &str, tool: rmcp::model::Tool) -> ToolDescriptor {
    let name = tool.name.into_owned();
    let annotations = tool.annotations;
    let title = tool
        .title
        .or_else(|| annotations.as_ref().and_then(|a| a.title.clone()));
    let description = tool
        .description
        .as_deref()
        .filter(|text| !text.is_empty())
        .or(title.as_deref())
        .unwrap_or(&name)
        .to_owned();
    let mut info = ToolDescriptor::new(
        name,
        description,
        Value::Object((*tool.input_schema).clone()),
    )
    .with_pack(namespace.to_owned());
    if let Some(title) = title {
        info = info.with_title(title);
    }
    if let Some(output_schema) = tool.output_schema {
        info = info.with_output_schema(Value::Object((*output_schema).clone()));
    }
    if let Some(annotations) = annotations {
        info = info
            .with_read_only_hint(annotations.read_only_hint)
            .with_destructive_hint(annotations.destructive_hint)
            .with_idempotent_hint(annotations.idempotent_hint)
            .with_open_world_hint(annotations.open_world_hint);
    }
    info
}

/// Lists tools page by page under explicit page, count, byte, and cursor
/// cycle bounds and builds a [`Ready`] snapshot with pre-serialized listing
/// views so `Mcp::list` never clones or serializes tool schemas on the
/// Harness poll thread.
async fn list_ready(
    namespace: &str,
    service: &RunningService<RoleClient, ClientConfig>,
) -> Result<Ready, String> {
    let ns_json = json_str(namespace)?;
    let mut full_json = String::new();
    let _ = write!(
        full_json,
        r#"{{"namespace":{ns_json},"status":"ready","tools":["#
    );
    let mut summary_tools = Vec::new();
    let mut catalog = BTreeMap::new();
    let mut tools = BTreeMap::new();
    let mut cursor: Option<String> = None;
    let mut seen_cursors: HashSet<String> = HashSet::new();
    let mut approx_bytes: usize = 0;

    for _page in 0..MAX_TOOL_PAGES {
        let params = PaginatedRequestParams::default().with_cursor(cursor);
        let result = service.list_tools(Some(params)).await.map_err(|e| {
            format!(
                "listing the MCP server's tools failed: {}",
                service_cause(&e)
            )
        })?;
        if summary_tools.len().saturating_add(result.tools.len()) > MAX_TOOLS {
            return Err(format!(
                "the MCP server's tool catalog exceeded the {MAX_TOOLS}-tool limit"
            ));
        }
        for tool in result.tools {
            let info = Arc::new(mcp_tool_info(namespace, tool));
            let std::collections::btree_map::Entry::Vacant(slot) = catalog.entry(info.name.clone())
            else {
                return Err("the MCP server listed a duplicate tool name".to_owned());
            };
            let name_json = json_str(&info.name)?;
            let desc_json = json_str(&info.description)?;
            let schema_json = serde_json::to_string(&info.input_schema)
                .map_err(|_| "the MCP server's tool catalog could not be serialized".to_owned())?;
            let output_schema_len = match &info.output_schema {
                Some(schema) => serde_json::to_string(schema)
                    .map_err(|_| {
                        "the MCP server's tool catalog could not be serialized".to_owned()
                    })?
                    .len(),
                None => 0,
            };
            let title_len = info.title.as_deref().map_or(0, str::len);
            approx_bytes = approx_bytes
                .saturating_add(info.name.len())
                .saturating_add(title_len)
                .saturating_add(info.description.len())
                .saturating_add(schema_json.len())
                .saturating_add(output_schema_len);
            if !summary_tools.is_empty() {
                full_json.push(',');
            }
            let _ = write!(
                full_json,
                r#"{{"description":{desc_json},"inputSchema":{schema_json},"tool":{name_json}}}"#
            );
            if approx_bytes > MAX_CATALOG_BYTES || full_json.len() + 2 > MAX_CATALOG_BYTES {
                return Err(format!(
                    "the MCP server's tool catalog exceeded the {MAX_CATALOG_BYTES}-byte size limit"
                ));
            }
            let single_json = format!(
                r#"{{"description":{desc_json},"inputSchema":{schema_json},"namespace":{ns_json},"tool":{name_json}}}"#
            );
            summary_tools.push(json!({
                "description": &info.description,
                "tool": &info.name,
            }));
            tools.insert(info.name.clone(), single_json);
            slot.insert(info);
        }
        match result.next_cursor {
            Some(next) if !next.is_empty() => {
                if !seen_cursors.insert(next.clone()) {
                    return Err(
                        "the MCP server repeated a pagination cursor while listing tools"
                            .to_owned(),
                    );
                }
                cursor = Some(next);
            }
            _ => {
                full_json.push_str("]}");
                let summary = json!({
                    "namespace": namespace,
                    "status": "ready",
                    "tools": summary_tools,
                });
                return Ok(Ready {
                    peer: service.peer().clone(),
                    catalog,
                    tools,
                    full_json,
                    summary,
                });
            }
        }
    }
    Err(format!(
        "the MCP server's tool catalog exceeded the {MAX_TOOL_PAGES}-page limit"
    ))
}

/// Connects to `entry`, the server named `server` in the configuration,
/// and publishes `Ready` or `Failed` on `state`, giving each attempt
/// `deadline`. Failure to build the HTTP client ends the task. After a
/// handshake or listing failure it logs the reason, waits [`retry_delay`],
/// and tries again until an attempt succeeds. Then it keeps the
/// connection open until the task is aborted or the transport ends.
/// Neither end changes the published state.
pub(crate) async fn run(
    server: String,
    entry: RemoteEntry,
    deadline: Duration,
    state: watch::Sender<State>,
) {
    let Ok(client) = reqwest::Client::builder()
        .pool_max_idle_per_host(0)
        .redirect(reqwest::redirect::Policy::none())
        .build()
    else {
        let reason = "the MCP HTTP client could not be initialized".to_owned();
        tracing::warn!(%server, %reason, "the MCP server cannot start");
        state.send_replace(State::Failed(reason));
        return;
    };
    let mut failures = 0;
    loop {
        let (gate_tx, gate_rx) = watch::channel(StartupGate::Active);
        let guard = StartupGuard(Some(gate_tx));
        // The headers go through the config, never a caller-built client, and
        // never `auth_header`, which adds `Bearer` itself and would double the
        // one an `Authorization` value already holds.
        let transport = StreamableHttpClientTransport::with_client(
            HttpClient {
                inner: client.clone(),
                startup: gate_rx,
            },
            StreamableHttpClientTransportConfig::with_uri(entry.url.clone())
                .custom_headers(entry.headers.clone()),
        );
        let server_name = &server;
        let start = async move {
            // Declare no `capabilities`, because an optional extension such as
            // `io.modelcontextprotocol/ui` would make GitHub's server answer with
            // interactive forms that this Pack cannot show.
            let config = ClientConfig::new(
                ClientCapabilities::default(),
                Implementation::new("Runvil", env!("CARGO_PKG_VERSION")),
            );
            let service = config
                .serve(transport)
                .await
                .map_err(|e| format!("the MCP handshake failed: {}", handshake_cause(&e)))?;
            guard.disarm();
            let ready = list_ready(server_name, &service).await?;
            Ok::<_, String>((service, ready))
        };
        let reason = match tokio::time::timeout(deadline, start).await {
            Ok(Ok((service, ready))) => {
                state.send_replace(State::Ready(ready));
                // Holding the service keeps the session open; its end changes no state.
                let _ = service.waiting().await;
                return;
            }
            Ok(Err(reason)) => reason,
            Err(_) => format!(
                "the MCP server did not finish starting within {} seconds",
                deadline.as_secs()
            ),
        };
        tracing::warn!(%server, %reason, "the MCP server did not start; it is tried again");
        state.send_replace(State::Failed(reason));
        tokio::time::sleep(retry_delay(failures)).await;
        failures = failures.saturating_add(1);
    }
}

/// Says what went wrong from the error's kind alone. rmcp's own `Display`
/// text for a transport failure carries the request URL, and an entry's URL
/// may hold an `${env:NAME}` value, so that text never reaches a reason.
fn service_cause(error: &ServiceError) -> &'static str {
    match error {
        ServiceError::McpError(_) => "the server answered with an error",
        ServiceError::TransportSend(_) => "the request could not be sent to the server",
        ServiceError::TransportClosed => "the connection to the server closed",
        ServiceError::UnexpectedResponse => "the server answered with an unexpected response type",
        ServiceError::Cancelled { .. } => "the request was canceled",
        ServiceError::Timeout { .. } => "the request timed out",
        _ => "the request failed",
    }
}

/// Maps a transport-level failure to a tool error, with the code that says
/// whether retrying could help.
fn make_service_error(error: &ServiceError) -> Error {
    let code = match error {
        ServiceError::McpError(_) | ServiceError::UnexpectedResponse => ErrorCode::ToolBackend,
        _ => ErrorCode::ToolTransport,
    };
    let text = match error {
        ServiceError::Timeout { timeout } => format!(
            "the MCP call did not finish within {} seconds",
            timeout.as_secs()
        ),
        ServiceError::McpError(e) => format!("the MCP server refused the call: {}", e.message),
        other => format!("the MCP call failed: {}", service_cause(other)),
    };
    Error::from_text(code, text)
}

/// Maps the answer to a `tools/call` request to its text.
fn output(response: Result<ServerResult, ServiceError>) -> Result<String, Error> {
    match response.map_err(|e| make_service_error(&e))? {
        ServerResult::CallToolResult(result) => render(&result),
        _ => Err(Error::from_text(
            ErrorCode::ToolBackend,
            "the MCP server answered a tool call with something other than a tool result",
        )),
    }
}

/// Joins a result's text blocks, embedded text resources, and placeholders
/// with blank lines (or `structured_content` when `content` is empty). An
/// `is_error` result becomes a backend error that carries the server's text.
fn render(result: &CallToolResult) -> Result<String, Error> {
    let text = if result.content.is_empty() {
        result
            .structured_content
            .as_ref()
            .map(ToString::to_string)
            .unwrap_or_default()
    } else {
        let mut out = String::new();
        for (i, block) in result.content.iter().enumerate() {
            if i > 0 {
                out.push_str("\n\n");
            }
            match block {
                ContentBlock::Text(text) => out.push_str(&text.text),
                ContentBlock::Image(image) => {
                    let _ = write!(out, "[image omitted: {}]", image.mime_type);
                }
                ContentBlock::Audio(audio) => {
                    let _ = write!(out, "[audio omitted: {}]", audio.mime_type);
                }
                ContentBlock::ResourceLink(link) => {
                    let _ = write!(out, "[resource: {}]", link.uri);
                }
                ContentBlock::Resource(embedded) => match &embedded.resource {
                    ResourceContents::TextResourceContents { text, .. } => out.push_str(text),
                    ResourceContents::BlobResourceContents { mime_type, .. } => {
                        let _ = write!(
                            out,
                            "[binary resource omitted: {}]",
                            mime_type.as_deref().unwrap_or("unknown type")
                        );
                    }
                    _ => out.push_str(UNSUPPORTED),
                },
                _ => out.push_str(UNSUPPORTED),
            }
        }
        out
    };
    if result.is_error == Some(true) {
        let message = if text.trim().is_empty() {
            "the MCP tool reported an error and gave no text".to_owned()
        } else {
            text
        };
        return Err(Error::from_text(ErrorCode::ToolBackend, message));
    }
    Ok(text)
}

/// A spawned call, aborted when the call awaiting it is dropped.
struct AbortOnDrop(JoinHandle<Result<String, Error>>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Tells the server to drop a request when the task holding it is aborted or
/// hits its outer deadline, spawning the cancel notification in the
/// background so a stalled control queue cannot delay timeout return.
struct CancelOnDrop {
    armed: Option<(Peer<RoleClient>, RequestId)>,
    runtime: Handle,
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if let Some((peer, id)) = self.armed.take() {
            self.runtime.spawn(async move {
                // The connection may be gone already, which leaves nothing to tell.
                let _ = peer
                    .notify_cancelled(CancelledNotificationParam::new(Some(id), None))
                    .await;
            });
        }
    }
}

/// Sends one `tools/call` and renders the answer as text under an outer
/// `deadline`, so dropping or timing out triggers [`CancelOnDrop`] in the
/// background without blocking on `rmcp`'s serial control POST queue.
async fn send(
    peer: Peer<RoleClient>,
    name: String,
    arguments: JsonObject,
    runtime: Handle,
    deadline: Duration,
) -> Result<String, Error> {
    let request = ClientRequest::CallToolRequest(CallToolRequest::new(
        CallToolRequestParams::new(name).with_arguments(arguments),
    ));
    let call = async {
        let handle = peer
            .send_cancellable_request(request, PeerRequestOptions::no_options())
            .await
            .map_err(|e| make_service_error(&e))?;
        let mut guard = CancelOnDrop {
            armed: Some((handle.peer.clone(), handle.id.clone())),
            runtime,
        };
        let response = handle.await_response().await;
        guard.armed = None;
        output(response)
    };
    match tokio::time::timeout(deadline, call).await {
        Ok(outcome) => outcome,
        Err(_) => Err(make_service_error(&ServiceError::Timeout {
            timeout: deadline,
        })),
    }
}

/// Calls the tool `name` through `peer` with `arguments`, on `runtime`.
/// Dropping the returned future aborts the call and tells the server to
/// drop the request.
pub(crate) async fn call(
    runtime: &Handle,
    peer: Peer<RoleClient>,
    name: String,
    arguments: JsonObject,
) -> Result<String, Error> {
    let mut task =
        AbortOnDrop(runtime.spawn(send(peer, name, arguments, runtime.clone(), CALL_DEADLINE)));
    match (&mut task.0).await {
        Ok(outcome) => outcome,
        Err(join) => Err(Error::from_text(
            ErrorCode::ToolTransport,
            "the MCP call task did not finish",
        )
        .with_cause(&join)),
    }
}

#[cfg(test)]
#[path = "server-tests.rs"]
mod tests;

#[cfg(test)]
#[path = "server-tests-connect.rs"]
mod connect_tests;

#[cfg(test)]
#[path = "server-tests-result.rs"]
mod result_tests;
