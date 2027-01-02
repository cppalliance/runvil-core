//! Relay typed MCP messages between stdio and the daemon without starting
//! another runtime, negotiating on the caller's behalf or regenerating IDs.

mod client;

use std::collections::HashSet;
use std::io;
use std::path::PathBuf;
use std::time::Duration;

use agent_service::{DEFAULT_PORT, ServiceConfig, ensure_running, read_live_daemon, run_dir};
use futures_util::stream::{FuturesUnordered, StreamExt as _};
use rmcp::model::{
    ClientJsonRpcMessage, ClientNotification, ErrorData, RequestId, ServerJsonRpcMessage,
};
use rmcp::transport::async_rw::AsyncRwTransport;
use rmcp::transport::{Transport, stdio_pipes};
use rmcp::{RoleClient, RoleServer};
use runvil_types::SecretString;
use tokio_util::sync::CancellationToken;

use crate::catalog::validate_catalog_slug;
use crate::error::McpError;

const EOF_DRAIN_BUDGET: Duration = Duration::from_millis(1_500);
const MAX_PENDING_SENDS: usize = 32;

/// Configuration for [`run_stdio_bridge`].
#[derive(Debug, Clone)]
pub struct BridgeOptions {
    /// Explicit daemon MCP URL (`http://127.0.0.1:8190/mcp`); bypasses discovery.
    pub url: Option<String>,
    /// Optional mounted prompt-catalog slug (`/mcp/<catalog>`) on the local daemon.
    pub catalog: Option<String>,
    /// Optional bearer token sent as `Authorization: Bearer <token>`.
    pub bearer_token: Option<SecretString>,
    /// Preferred port if auto-starting `runvil serve` (default `8190`).
    pub port: u16,
    /// When `true`, fail instead of auto-starting `runvil serve`.
    pub no_autostart: bool,
    /// Idle shutdown timeout passed to an auto-started `runvil serve` (default 1800s).
    pub idle_timeout_secs: Option<u64>,
    /// Optional default Brave Search RPS limit passed when auto-starting.
    pub search_rps: Option<f64>,
    /// Optional per-run task concurrency ceiling passed when auto-starting.
    pub max_concurrency: Option<std::num::NonZeroUsize>,
    /// Optional `--no-keyring` flag passed when auto-starting.
    pub no_keyring: bool,
    /// Optional override for `daemon.json` run directory.
    pub run_dir: Option<PathBuf>,
}

impl Default for BridgeOptions {
    fn default() -> Self {
        Self {
            url: None,
            catalog: None,
            bearer_token: None,
            port: DEFAULT_PORT,
            no_autostart: false,
            idle_timeout_secs: Some(agent_service::DEFAULT_IDLE_TIMEOUT_SECS),
            search_rps: None,
            max_concurrency: None,
            no_keyring: false,
            run_dir: None,
        }
    }
}

/// Runs the `stdio` JSON-RPC 2.0 bridge against `runvil serve` until `stdin`
/// closes (EOF).
///
/// # Errors
/// Returns [`McpError`] if daemon resolution, transport setup or output fails.
pub async fn run_stdio_bridge(options: BridgeOptions) -> Result<(), McpError> {
    let (url, local) = resolve_target_url(&options).await?;
    let http = client::connect(url, options.bearer_token.as_ref()).await?;
    let (input, output) = stdio_pipes();
    let pump = relay(AsyncRwTransport::new_server(input, output), http);
    if let Some((dir, daemon)) = local {
        tokio::select! {
            result = pump => result.map_err(|err| McpError::Io(std::io::Error::new(err.kind(), format!("relaying MCP stdio bridge: {err}"))))?,
            () = agent_service::wait_for_replacement(&dir, &daemon) => {}
        }
    } else {
        pump.await.map_err(|err| {
            McpError::Io(std::io::Error::new(
                err.kind(),
                format!("relaying MCP stdio bridge: {err}"),
            ))
        })?;
    }
    Ok(())
}

async fn resolve_target_url(
    options: &BridgeOptions,
) -> Result<(String, Option<(PathBuf, agent_service::DaemonInfo)>), McpError> {
    crate::server::validate_launch(options.idle_timeout_secs, options.search_rps)?;
    if options.url.is_some() && options.catalog.is_some() {
        return Err(McpError::Config(
            "cannot combine `--url` with `--catalog`".into(),
        ));
    }
    if let Some(ref slug) = options.catalog {
        validate_catalog_slug(slug)?;
    }
    if let Some(ref explicit) = options.url {
        let trimmed = explicit.trim();
        if let Some((_, authority)) = trimmed.split_once("://")
            && !authority.starts_with('/')
            && let Ok(url) = reqwest::Url::parse(trimmed)
            && matches!(url.scheme(), "http" | "https")
            && url.has_host()
        {
            return Ok((url.into(), None));
        }
        return Err(McpError::Config(
            "invalid MCP URL (expected http:// or https:// with a host)".into(),
        ));
    }

    let endpoint = |info: &agent_service::DaemonInfo| match options.catalog.as_deref() {
        Some(slug) => format!("{}/mcp/{slug}", info.base_url()),
        None => info.mcp_url(),
    };

    let dir = options.run_dir.clone().unwrap_or_else(run_dir);
    if let Some(ref slug) = options.catalog {
        let Some((info, _health)) = read_live_daemon(&dir).await? else {
            return Err(McpError::Unavailable(format!(
                "no live `runvil serve` daemon found for catalog `{slug}` \
                 (start one with `runvil serve --catalog {slug}=<dir>`)"
            )));
        };
        return Ok((endpoint(&info), Some((dir, info))));
    }
    if options.no_autostart {
        let Some((info, _health)) = read_live_daemon(&dir).await? else {
            return Err(McpError::Unavailable(String::from(
                "no live `runvil serve` daemon found (start one with `runvil serve` or omit `--no-autostart`)",
            )));
        };
        return Ok((endpoint(&info), Some((dir, info))));
    }

    let cfg = ServiceConfig {
        port: options.port,
        idle_timeout_secs: options.idle_timeout_secs,
        search_rps: options.search_rps,
        max_concurrency: options.max_concurrency,
        no_keyring: options.no_keyring,
        run_dir: Some(dir.clone()),
        exe_path: None,
    };
    let info = ensure_running(&cfg).await?;
    Ok((endpoint(&info), Some((dir, info))))
}

// A successful send can mean only that an SSE stream opened. Track requests
// separately so EOF drains their final replies, including progress in between.
async fn relay(
    mut stdio: impl Transport<RoleServer, Error = io::Error>,
    mut http: impl Transport<RoleClient>,
) -> io::Result<()> {
    let eof = CancellationToken::new();
    let pump = async {
        let mut sends = FuturesUnordered::new();
        let mut pending = HashSet::new();
        while !eof.is_cancelled() || !pending.is_empty() || !sends.is_empty() {
            tokio::select! {
                // Poll each send before taking the next input. The SDK sees
                // handshake messages in order even with pipelined stdin.
                biased;
                Some((id, result)) = sends.next(), if !sends.is_empty() => {
                    if let (Some(id), Err(error)) = (id, result)
                        && pending.remove(&id)
                    {
                        stdio.send(transport_error(id, format!("daemon request failed: {error}"))).await?;
                    }
                }
                reply = http.receive() => {
                    let Some(reply) = reply else {
                        for id in pending.drain() {
                            stdio.send(transport_error(id, "daemon transport closed")).await?;
                        }
                        break;
                    };
                    if let Some(id) = response_id(&reply) {
                        pending.remove(id);
                    }
                    stdio.send(reply).await?;
                }
                frame = stdio.receive(), if !eof.is_cancelled() && sends.len() < MAX_PENDING_SENDS => {
                    let Some(frame) = frame else {
                        eof.cancel();
                        continue;
                    };
                    let id = track_request(&frame, &mut pending);
                    let send = http.send(frame);
                    sends.push(async move { (id, send.await) });
                }
            }
        }
        stdio.close().await?;
        let _ = http.close().await;
        Ok(())
    };

    // Include transport cleanup in the budget. Disconnecting drops waits;
    // only an explicit cancellation can ask the daemon to stop a job.
    tokio::pin!(pump);
    tokio::select! {
        result = &mut pump => result,
        () = eof.cancelled() => tokio::time::timeout(EOF_DRAIN_BUDGET, pump).await.unwrap_or(Ok(())),
    }
}

fn track_request(
    frame: &ClientJsonRpcMessage,
    pending: &mut HashSet<RequestId>,
) -> Option<RequestId> {
    if let ClientJsonRpcMessage::Request(request) = frame {
        pending.insert(request.id.clone());
        return Some(request.id.clone());
    }
    if let ClientJsonRpcMessage::Notification(notification) = frame
        && let ClientNotification::CancelledNotification(cancelled) = &notification.notification
        && let Some(id) = &cancelled.params.request_id
    {
        pending.remove(id);
    }
    None
}

fn response_id(frame: &ServerJsonRpcMessage) -> Option<&RequestId> {
    match frame {
        ServerJsonRpcMessage::Response(response) => Some(&response.id),
        ServerJsonRpcMessage::Error(error) => error.id.as_ref(),
        ServerJsonRpcMessage::Request(_) | ServerJsonRpcMessage::Notification(_) => None,
    }
}

fn transport_error(
    id: RequestId,
    message: impl Into<std::borrow::Cow<'static, str>>,
) -> ServerJsonRpcMessage {
    ServerJsonRpcMessage::error(ErrorData::internal_error(message, None), Some(id))
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;
    use http::{Request, Response};
    use http_body_util::{BodyExt as _, Full};
    use hyper::body::Incoming;
    use hyper::server::conn::http1;
    use hyper::service::service_fn;
    use hyper_util::rt::TokioIo;
    use serde_json::{Value, json};
    use tokio::io::AsyncReadExt as _;
    use tokio::net::TcpListener;

    use super::*;

    type TestError = Box<dyn std::error::Error + Send + Sync>;

    #[tokio::test]
    async fn validate_url_and_rate_even_with_an_explicit_target() {
        let mut options = BridgeOptions::default();
        for url in [
            "http://",
            "https:///mcp",
            "http:host",
            "ftp://host",
            "https://host:invalid",
        ] {
            options.url = Some(url.into());
            assert!(
                matches!(resolve_target_url(&options).await, Err(McpError::Config(_))),
                "{url}"
            );
        }
        options.url = Some(" https://localhost:8123/mcp ".into());
        for rate in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            options.search_rps = Some(rate);
            assert!(
                matches!(resolve_target_url(&options).await, Err(McpError::Config(_))),
                "{rate}"
            );
        }
        options.search_rps = Some(1.0);
        assert_eq!(
            resolve_target_url(&options).await.unwrap().0,
            "https://localhost:8123/mcp"
        );

        options.catalog = Some("wg21".into());
        assert!(matches!(
            resolve_target_url(&options).await,
            Err(McpError::Config(_))
        ));
        options.url = None;
        options.catalog = Some("Bad/Slug".into());
        assert!(matches!(
            resolve_target_url(&options).await,
            Err(McpError::Config(_))
        ));
    }

    #[tokio::test]
    async fn zero_idle_timeout_fails_before_discovery() {
        let options = BridgeOptions {
            url: Some("http://127.0.0.1:8190/mcp".into()),
            idle_timeout_secs: Some(0),
            ..BridgeOptions::default()
        };
        assert!(matches!(
            resolve_target_url(&options).await,
            Err(McpError::Config(_))
        ));
    }

    #[tokio::test]
    async fn catalog_bridge_fails_without_autostarting_when_no_daemon_is_live() {
        let dir = tempfile::TempDir::new().unwrap();
        let options = BridgeOptions {
            catalog: Some("wg21".into()),
            no_autostart: false,
            run_dir: Some(dir.path().to_path_buf()),
            ..BridgeOptions::default()
        };
        let err = resolve_target_url(&options).await.unwrap_err();
        match err {
            McpError::Unavailable(msg) => {
                assert!(msg.contains("wg21"), "{msg}");
                assert!(msg.contains("runvil serve --catalog wg21="), "{msg}");
            }
            other => panic!("expected Unavailable, got {other:?}"),
        }
        assert!(!dir.path().join("daemon.json").exists());
    }

    async fn first_post(request: Request<Incoming>) -> Result<Response<Full<Bytes>>, TestError> {
        assert_eq!(request.headers()["mcp-method"], "tools/call");
        assert_eq!(request.headers()["mcp-name"], "runvil_run");
        assert_eq!(request.headers()["mcp-protocol-version"], "2026-07-28");
        assert!(!request.headers().contains_key("mcp-session-id"));
        let body: Value = serde_json::from_slice(&request.into_body().collect().await?.to_bytes())?;
        assert_eq!(body["id"], "first");
        assert_eq!(body["params"]["_meta"]["progressToken"], "p");
        let events = concat!(
            "data: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\",",
            "\"params\":{\"progressToken\":\"p\",\"progress\":1}}\n\n",
            "data: {\"jsonrpc\":\"2.0\",\"id\":\"first\",\"result\":{\"content\":[]}}\n\n",
        );
        Ok(Response::builder()
            .header("content-type", "text/event-stream")
            .body(Full::new(Bytes::from_static(events.as_bytes())))?)
    }

    #[tokio::test]
    async fn first_direct_call_preserves_progress_and_drains_on_eof() -> Result<(), TestError> {
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .map_err(|err| format!("binding test listener: {err}"))?;
        let url = format!(
            "http://{}/mcp",
            listener
                .local_addr()
                .map_err(|err| format!("reading test listener address: {err}"))?
        );
        let server = async {
            let (socket, _) = listener
                .accept()
                .await
                .map_err(|err| format!("accepting test connection: {err}"))?;
            http1::Builder::new()
                .keep_alive(false)
                .serve_connection(TokioIo::new(socket), service_fn(first_post))
                .await?;
            Ok::<_, TestError>(())
        };
        let request = json!({
            "jsonrpc": "2.0", "id": "first", "method": "tools/call",
            "params": {
                "name": "runvil_run", "arguments": {}, "_meta": {
                    "progressToken": "p",
                    "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                    "io.modelcontextprotocol/clientInfo": {"name": "test", "version": "1"},
                    "io.modelcontextprotocol/clientCapabilities": {}
                }
            }
        });
        let input = format!("{request}\r\n");
        let (writer, mut output) = tokio::io::duplex(4096);
        let bridge = async {
            let http = client::connect(url, None).await?;
            relay(AsyncRwTransport::new_server(input.as_bytes(), writer), http)
                .await
                .map_err(|err| format!("relaying test bridge: {err}"))?;
            Ok::<_, TestError>(())
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::try_join!(server, bridge)
        })
        .await??;

        let mut text = String::new();
        output
            .read_to_string(&mut text)
            .await
            .map_err(|err| format!("reading test bridge output: {err}"))?;
        assert!(!text.contains('\r') && text.ends_with('\n'));
        let frames = text
            .lines()
            .map(serde_json::from_str::<Value>)
            .collect::<Result<Vec<_>, _>>()?;
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0]["method"], "notifications/progress");
        assert_eq!(frames[0]["params"]["progressToken"], "p");
        assert_eq!(frames[1]["id"], "first");
        assert!(frames[1]["result"]["content"].is_array());
        Ok(())
    }
}
