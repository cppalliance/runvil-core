//! End-to-end integration tests for `agent-mcp`: protocol negotiation, harness
//! quirk hardening, tool schema audit, multi-hour background jobs, disconnect
//! survival, explicit cancel, windowed journal forensics, and 5-way concurrent
//! rate limiting and direct Brave Search.

#![expect(
    clippy::expect_used,
    clippy::too_many_lines,
    reason = "end-to-end integration test scenarios and fixture assertions"
)]

use std::collections::BTreeMap;
use std::io::{Read as _, Write as _};
use std::net::{SocketAddr, TcpListener as StdTcpListener, TcpStream as StdTcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use agent_mcp::{ServeOptions, ServerHandle, start_server};
use rmcp::model::TASKS_EXTENSION_ID;
use serde_json::{Value, json};
use tempfile::TempDir;

#[path = "it/catalog.rs"]
mod catalog;
#[path = "it/gateway.rs"]
mod gateway;
#[path = "it/replay.rs"]
mod replay;
#[path = "it/tool_probe.rs"]
mod tool_probe;

struct MockHttp {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockHttp {
    fn start<F>(handler: F) -> Self
    where
        F: Fn(StdTcpStream) + Send + Sync + 'static,
    {
        let listener = StdTcpListener::bind("127.0.0.1:0").expect("bind mock");
        listener.set_nonblocking(true).expect("nonblocking");
        let addr = listener.local_addr().expect("addr");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_c = Arc::clone(&stop);
        let handler = Arc::new(handler);
        let handle = thread::spawn(move || {
            while !stop_c.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
                        let h = Arc::clone(&handler);
                        thread::spawn(move || h(stream));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            addr,
            stop,
            handle: Some(handle),
        }
    }

    fn stop(mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = StdTcpStream::connect(self.addr);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn read_req(stream: &mut StdTcpStream) -> Option<String> {
    let mut buf = Vec::new();
    let mut tmp = [0_u8; 4096];
    let header_end = loop {
        let n = stream.read(&mut tmp).ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let content_len: usize = head
        .lines()
        .find_map(|line| {
            let (k, v) = line.split_once(':')?;
            k.eq_ignore_ascii_case("content-length")
                .then(|| v.trim().parse::<usize>().ok())
                .flatten()
        })
        .unwrap_or(0);
    while buf.len() < header_end + content_len {
        let n = stream.read(&mut tmp).ok()?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    Some(String::from_utf8_lossy(&buf).into_owned())
}

fn http_ok(content_type: &str, body: &str) -> Vec<u8> {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

fn loopback_client() -> reqwest::Client {
    reqwest::Client::builder()
        .tcp_nodelay(true)
        .no_proxy()
        .build()
        .expect("client")
}

const LEGACY: &str = "2025-11-25";
const MODERN: &str = "2026-07-28";
const ACCEPT_BOTH: &str = "application/json, text/event-stream";

fn sse_frames(text: &str) -> Vec<Value> {
    text.lines()
        .filter_map(|line| line.strip_prefix("data:"))
        .map(str::trim)
        .filter(|data| !data.is_empty())
        .map(|data| serde_json::from_str(data).expect("SSE JSON-RPC frame"))
        .collect()
}

async fn rpc_reply(resp: reqwest::Response, id: &Value) -> Value {
    let status = resp.status();
    let sse = resp
        .headers()
        .get("content-type")
        .is_some_and(|mime| mime.as_bytes().starts_with(b"text/event-stream"));
    let text = resp.text().await.expect("RPC body");
    if id.is_null() {
        assert_eq!(status, reqwest::StatusCode::ACCEPTED, "{text}");
        assert!(text.is_empty());
        return Value::Null;
    }
    assert_eq!(status, reqwest::StatusCode::OK, "{text}");
    let reply = if sse {
        // These requests have no progress token. Ignore SSE keepalives and
        // empty priming events, but reject extra JSON-RPC frames.
        let mut frames = sse_frames(&text);
        assert_eq!(frames.len(), 1, "{text}");
        frames.pop().expect("single SSE reply")
    } else {
        serde_json::from_str(&text).expect("JSON-RPC response")
    };
    assert_eq!(&reply["id"], id, "{reply}");
    reply
}

async fn post_rpc(
    client: &reqwest::Client,
    url: &str,
    sid: Option<&str>,
    body: &Value,
) -> (Option<String>, Value) {
    let mut req = client.post(url).header("accept", ACCEPT_BOTH).json(body);
    if let Some(s) = sid {
        req = req
            .header("mcp-session-id", s)
            .header("mcp-protocol-version", LEGACY);
    }
    let resp = req.send().await.expect("send rpc");
    let new_sid = resp
        .headers()
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    (new_sid, rpc_reply(resp, &body["id"]).await)
}

async fn modern_rpc(
    client: &reqwest::Client,
    handle: &ServerHandle,
    id: impl Into<Value>,
    method: &str,
    mut params: Value,
    tasks: bool,
) -> Value {
    let id = id.into();
    let mut caps = json!({});
    if tasks {
        caps["extensions"] = json!({(TASKS_EXTENSION_ID): {}});
    }
    params["_meta"] = json!({
        "io.modelcontextprotocol/protocolVersion": MODERN,
        "io.modelcontextprotocol/clientInfo": {"name":"test-harness","version":"1.0"},
        "io.modelcontextprotocol/clientCapabilities": caps
    });
    let mut req = client
        .post(handle.mcp_url())
        .header("accept", ACCEPT_BOTH)
        .header("mcp-protocol-version", MODERN)
        .header("mcp-method", method);
    for key in ["name", "uri", "taskId"] {
        if let Some(name) = params[key].as_str() {
            req = req.header("mcp-name", name);
        }
    }
    let resp = req
        .json(&json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
        .send()
        .await
        .expect("modern RPC");
    assert!(!resp.headers().contains_key("mcp-session-id"));
    let mut reply = rpc_reply(resp, &id).await;
    assert!(reply["result"].is_object(), "{reply}");
    reply["result"].take()
}

async fn init_session(client: &reqwest::Client, handle: &ServerHandle) -> (String, Value) {
    let (sid, init) = post_rpc(
        client,
        &handle.mcp_url(),
        None,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": LEGACY,
                "capabilities": {},
                "clientInfo": { "name": "test-harness", "version": "1.0" }
            }
        }),
    )
    .await;
    assert_eq!(init["result"]["protocolVersion"], LEGACY, "{init}");
    assert!(init["result"]["capabilities"].get("tasks").is_none());
    let sid = sid.expect("mcp-session-id");
    post_rpc(
        client,
        &handle.mcp_url(),
        Some(&sid),
        &json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
    )
    .await;
    (sid, init)
}

async fn call_tool(
    client: &reqwest::Client,
    handle: &ServerHandle,
    sid: &str,
    id: u32,
    name: &str,
    arguments: Value,
) -> Value {
    let (_, reply) = post_rpc(
        client,
        &handle.mcp_url(),
        Some(sid),
        &json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": { "name": name, "arguments": arguments }
        }),
    )
    .await;
    assert!(reply["result"].is_object(), "{name}: {reply}");
    reply
}

#[tokio::test]
async fn call_daemon_distinguishes_missing_daemon_from_lost_reply() {
    use agent_mcp::{McpError, call_daemon};
    use agent_service::{DaemonInfo, current_build_id};

    if std::env::var_os("RUNVIL_TEST_LOST_REPLY").is_none() {
        let dir = TempDir::new().expect("isolated run directory");
        let child = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .args([
                "--exact",
                "call_daemon_distinguishes_missing_daemon_from_lost_reply",
            ])
            .env("RUNVIL_TEST_LOST_REPLY", "1")
            .env("RUNVIL_RUN_DIR", dir.path())
            .output()
            .expect("isolated client");
        assert!(child.status.success(), "{child:?}");
        return;
    }
    let args = json!({"retry_key":"65876797-3782-4f43-a8a7-9f352e871275"});
    let lookup = || call_daemon("get-job", args.as_object().unwrap().clone());
    assert!(matches!(lookup().await, Err(McpError::Unavailable(_))));

    let called = Arc::new(AtomicBool::new(false));
    let seen = Arc::clone(&called);
    let server = MockHttp::start(move |mut stream| {
        let Some(request) = read_req(&mut stream) else {
            return;
        };
        let reply = if request.starts_with("GET /health ") {
            json!({"status":"ok","pid":std::process::id(),"version":"test",
                "build_id":current_build_id(),"active_jobs":0,"uptime_secs":0})
        } else {
            let body: Value =
                serde_json::from_str(request.split_once("\r\n\r\n").unwrap().1).unwrap();
            match body["method"].as_str() {
                Some("initialize") => json!({"jsonrpc":"2.0","id":body["id"],"result":{
                    "protocolVersion":LEGACY,"capabilities":{"tools":{}},
                    "serverInfo":{"name":"fixture","version":"1"}
                }}),
                Some("tools/call") => {
                    seen.store(true, Ordering::SeqCst);
                    return;
                }
                _ => {
                    // Each mock connection handles one request. The next POST
                    // must reach the handler before we simulate a lost reply.
                    let _ = stream.write_all(
                        b"HTTP/1.1 202 Accepted\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
                    );
                    return;
                }
            }
        };
        let _ = stream.write_all(&http_ok("application/json", &reply.to_string()));
    });
    agent_service::write_daemon_file(
        &agent_service::run_dir(),
        &DaemonInfo {
            process_start_time: DaemonInfo::current_start_time(),
            port: server.addr.port(),
            pid: std::process::id(),
            token: "fixture".into(),
            version: "test".into(),
            build_id: current_build_id(),
            started_at: "1700000000".into(),
        },
    )
    .expect("discovery file");
    let error = tokio::time::timeout(Duration::from_secs(10), lookup())
        .await
        .expect("lookup deadline")
        .unwrap_err();
    server.stop();
    assert!(called.load(Ordering::SeqCst), "{error:?}");
    assert!(matches!(error, McpError::ReplyUnavailable { tool, .. } if tool == "runvil_get_job"));
}

#[tokio::test]
async fn discovery_writes_rfc3339_and_accepts_legacy_epoch_seconds() {
    use time::OffsetDateTime;
    use time::format_description::well_known::Rfc3339;

    let dir = TempDir::new().expect("run directory");
    let handle = start_server(ServeOptions {
        port: 0,
        run_dir: Some(dir.path().into()),
        no_keyring: true,
        ..ServeOptions::default()
    })
    .await
    .expect("daemon");
    let path = dir.path().join("daemon.json");
    let mut info: agent_service::DaemonInfo =
        serde_json::from_slice(&std::fs::read(path).expect("discovery file")).expect("daemon info");
    OffsetDateTime::parse(&info.started_at, &Rfc3339).expect("RFC 3339 startup time");
    info.started_at = "1700000000".into();
    agent_service::write_daemon_file(dir.path(), &info).expect("legacy discovery file");
    let (legacy, _) = agent_service::read_live_daemon(dir.path())
        .await
        .expect("probe")
        .expect("live daemon");
    assert_eq!(legacy.started_at, info.started_at);
    handle.shutdown().await;
}

#[tokio::test]
async fn dropping_handle_or_canceling_serve_stops_the_daemon() {
    for foreground in [false, true] {
        let dir = TempDir::new().expect("run directory");
        let options = ServeOptions {
            port: 0,
            run_dir: Some(dir.path().into()),
            no_keyring: true,
            ..ServeOptions::default()
        };
        let path = dir.path().join("daemon.json");
        let addr = if foreground {
            let task = tokio::spawn(agent_mcp::serve(options));
            let info = tokio::time::timeout(Duration::from_secs(15), async {
                loop {
                    if let Some((info, _)) = agent_service::read_live_daemon(dir.path())
                        .await
                        .expect("probe")
                    {
                        break info;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .expect("foreground daemon ready");
            task.abort();
            assert!(task.await.unwrap_err().is_cancelled());
            SocketAddr::from(([127, 0, 0, 1], info.port))
        } else {
            let handle = start_server(options).await.expect("background daemon");
            assert!(path.exists());
            handle.addr()
        };
        tokio::time::timeout(Duration::from_secs(7), async {
            while path.exists() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("discovery file removed");
        assert!(tokio::net::TcpStream::connect(addr).await.is_err());
    }
}

#[tokio::test]
async fn legacy_clients_get_actionable_text_and_only_supported_result_fields() {
    let handle = start_server(ServeOptions {
        port: 0,
        no_keyring: true,
        publish_daemon_file: false,
        ..ServeOptions::default()
    })
    .await
    .unwrap();
    let client = loopback_client();
    for version in ["2024-11-05", "2025-03-26", "2025-06-18", LEGACY] {
        let (sid, init) = post_rpc(
            &client,
            &handle.mcp_url(),
            None,
            &json!({
                "jsonrpc":"2.0", "id":1, "method":"initialize",
                "params":{"protocolVersion":version,"capabilities":{},
                    "clientInfo":{"name":"test-harness","version":"1.0"}}
            }),
        )
        .await;
        assert_eq!(init["result"]["protocolVersion"], version);
        assert!(init["result"]["capabilities"].get("extensions").is_none());
        let sid = sid.unwrap();
        let post = |body: Value| {
            client
                .post(handle.mcp_url())
                .header("accept", ACCEPT_BOTH)
                .header("mcp-protocol-version", version)
                .header("mcp-session-id", &sid)
                .json(&body)
        };
        let initialized = post(json!({"jsonrpc":"2.0","method":"notifications/initialized"}))
            .send()
            .await
            .unwrap();
        rpc_reply(initialized, &Value::Null).await;
        let invalid = post(json!({"jsonrpc":"2.0","id":2,"method":"tools/call",
            "params":{"name":"runvil_run","arguments":{"prompt":"unused.md","offline":"false"}}}))
        .send()
        .await
        .unwrap();
        let reply = rpc_reply(invalid, &json!(2)).await;
        let result = &reply["result"];
        assert_eq!(result["isError"], true);
        assert!(
            result["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("offline")
        );
        assert!(result.get("resultType").is_none());
        if version < "2025-06-18" {
            assert!(result.get("structuredContent").is_none());
        } else {
            assert_eq!(
                result["structuredContent"]["diagnostic"]["code"],
                "cli.usage"
            );
        }
        for method in ["tasks/list", "tasks/result"] {
            let retired = post(json!({"jsonrpc":"2.0","id":method,"method":method,"params":{}}))
                .send()
                .await
                .unwrap();
            let reply = rpc_reply(retired, &json!(method)).await;
            assert_eq!(reply["error"]["code"], -32601, "{reply}");
        }
    }
    handle.shutdown().await;
}

#[tokio::test]
async fn protocol_negotiation_and_http_harness_quirks() {
    let temp = TempDir::new().expect("tempdir");
    let handle = start_server(ServeOptions {
        port: 0,
        no_keyring: true,
        run_dir: Some(temp.path().to_path_buf()),
        publish_daemon_file: true,
        ..ServeOptions::default()
    })
    .await
    .expect("start");
    let client = loopback_client();

    let health: Value = client
        .get(format!("{}/health", handle.base_url()))
        .send()
        .await
        .expect("health")
        .json()
        .await
        .expect("json");
    assert_eq!(health["status"], "ok");
    assert_eq!(health["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(health["built_at"], agent_host::BUILT_AT);
    assert_eq!(health["active_jobs"], 0);

    let retired = client
        .post(format!("{}/internal/web_search", handle.base_url()))
        .json(&json!({"query": "retired"}))
        .send()
        .await
        .expect("retired search route");
    assert_eq!(retired.status(), reqwest::StatusCode::NOT_FOUND);

    let (sid, init) = init_session(&client, &handle).await;
    assert_eq!(
        init["result"]["serverInfo"]["version"],
        env!("CARGO_PKG_VERSION")
    );
    let instructions = init["result"]["instructions"]
        .as_str()
        .expect("instructions");
    assert!(instructions.len() < 1_500);
    assert!(instructions.contains("runvil_get_job"));
    assert!(!instructions.contains(agent_host::BUILT_AT));
    if let Some(commit) = agent_host::BUILD_COMMIT {
        assert!(!instructions.contains(commit));
    }
    for path in ["/mcp", "/mcp/"] {
        let url = format!("{}{path}", handle.base_url());
        let modern = client
            .get(&url)
            .header("accept", "text/event-stream")
            .header("mcp-protocol-version", MODERN)
            .send()
            .await
            .expect("stateless GET");
        assert_eq!(modern.status(), reqwest::StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(modern.headers()["allow"], "POST");
        let legacy = client
            .get(&url)
            .header("accept", "text/event-stream")
            .header("mcp-protocol-version", LEGACY);
        let missing = legacy.try_clone().unwrap().send().await.unwrap();
        assert_eq!(missing.status(), reqwest::StatusCode::BAD_REQUEST);
        let stream = legacy.header("mcp-session-id", &sid).send().await.unwrap();
        assert_eq!(stream.status(), reqwest::StatusCode::OK);
        assert_eq!(stream.headers()["content-type"], "text/event-stream");
        // The standalone stream remains open until the client disconnects.
        drop(stream);
    }

    let evil = client
        .post(handle.mcp_url())
        .header("origin", "https://evil.example.com")
        .header("content-type", "application/json")
        .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}))
        .send()
        .await
        .expect("evil");
    assert_eq!(evil.status().as_u16(), 403);

    let disc = modern_rpc(
        &client,
        &handle,
        "disc-9",
        "server/discover",
        json!({}),
        true,
    )
    .await;
    assert_eq!(disc["resultType"], "complete");
    assert_eq!(
        disc["_meta"]["io.modelcontextprotocol/serverInfo"]["version"],
        env!("CARGO_PKG_VERSION")
    );
    assert_eq!(disc["instructions"], instructions);
    assert!(
        disc["supportedVersions"]
            .as_array()
            .unwrap()
            .contains(&json!(MODERN))
    );
    assert!(disc["capabilities"]["extensions"][TASKS_EXTENSION_ID].is_object());
    assert!(disc["capabilities"].get("tasks").is_none());

    let sse_only = client
        .post(format!("{}/mcp/", handle.base_url()))
        .header("content-type", "application/json")
        .header("accept", "text/event-stream")
        .header("mcp-session-id", &sid)
        .header("mcp-protocol-version", LEGACY)
        .json(&json!({"jsonrpc": "2.0", "id": 3, "method": "ping"}))
        .send()
        .await
        .expect("sse");
    assert_eq!(sse_only.status().as_u16(), 200);
    assert_eq!(
        sse_only
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("text/event-stream")
    );
    assert!(rpc_reply(sse_only, &json!(3)).await["result"].is_object());

    let bad = client
        .post(handle.mcp_url())
        .header("accept", ACCEPT_BOTH)
        .header("mcp-session-id", &sid)
        .header("mcp-protocol-version", "1999-01-01")
        .json(&json!({"jsonrpc": "2.0", "id": 4, "method": "ping"}))
        .send()
        .await
        .expect("bad");
    assert_eq!(bad.status().as_u16(), 400);

    let oversized = client
        .post(handle.mcp_url())
        .header("accept", ACCEPT_BOTH)
        .header("mcp-session-id", &sid)
        .header("mcp-protocol-version", LEGACY)
        .json(
            &json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{
                "name":"runvil_check","arguments":{"source":"x".repeat(4 * 1024 * 1024)}
            }}),
        )
        .send()
        .await
        .expect("oversized request");
    assert_eq!(oversized.status(), reqwest::StatusCode::PAYLOAD_TOO_LARGE);

    handle.shutdown().await;
}

#[tokio::test]
async fn unknown_help_topics_return_the_same_resource_and_tool_error() {
    let handle = start_server(ServeOptions {
        port: 0,
        no_keyring: true,
        publish_daemon_file: false,
        ..ServeOptions::default()
    })
    .await
    .expect("daemon");
    let client = loopback_client();
    let (sid, _) = init_session(&client, &handle).await;
    let (_, resource) = post_rpc(
        &client,
        &handle.mcp_url(),
        Some(&sid),
        &json!({"jsonrpc":"2.0","id":2,"method":"resources/read",
            "params":{"uri":"runvil://docs/unknown-topic"}}),
    )
    .await;
    let tool = call_tool(
        &client,
        &handle,
        &sid,
        3,
        "runvil_doc",
        json!({"topics":["unknown-topic"]}),
    )
    .await;
    assert_eq!(tool["result"]["isError"], true, "{tool}");
    let text = &tool["result"]["structuredContent"]["error_text"];
    assert!(text.is_string());
    assert_eq!(resource["error"]["message"], *text);
    handle.shutdown().await;
}

#[tokio::test]
async fn tool_schemas_are_sorted_flat_annotated_and_resources_render() {
    let handle = start_server(ServeOptions {
        port: 0,
        no_keyring: true,
        publish_daemon_file: false,
        ..ServeOptions::default()
    })
    .await
    .expect("start");
    let client = loopback_client();
    // A modern caller can start here, without discovery or initialization.
    let modern = modern_rpc(&client, &handle, 1, "tools/list", json!({}), false).await;
    assert_eq!(modern["resultType"], "complete");
    let (sid, _) = init_session(&client, &handle).await;

    let (_, tools_val) = post_rpc(
        &client,
        &handle.mcp_url(),
        Some(&sid),
        &json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
    )
    .await;
    let tools = tools_val["result"]["tools"].as_array().expect("arr");
    assert_eq!(tools.len(), 14);
    assert_eq!(tools.len(), agent_host::operations().len());
    let current = modern["tools"].as_array().expect("modern tools");
    assert_eq!(current.len(), tools.len());
    for ((t, newer), op) in tools.iter().zip(current).zip(agent_host::operations()) {
        assert_eq!(t["name"], op.tool_name());
        assert_eq!(t["inputSchema"], op.input_schema(), "{}", op.name);
        assert_eq!(t["outputSchema"]["type"], "object", "{}", op.name);
        for field in [
            "name",
            "description",
            "inputSchema",
            "outputSchema",
            "annotations",
        ] {
            assert_eq!(t[field], newer[field], "{}: {field}", op.name);
        }
        let s = serde_json::to_string(&t["inputSchema"]).expect("schema");
        assert!(s.len() < 5_000, "{} schema >= 5KB", t["name"]);
        for bad in ["$defs", "$ref", "anyOf", "oneOf", "$schema"] {
            assert!(!s.contains(bad), "{} contains {bad}", t["name"]);
        }
        let ann = &t["annotations"];
        assert_eq!(ann["readOnlyHint"], op.read_only);
        assert_eq!(ann["destructiveHint"], op.destructive);
        assert_eq!(ann["idempotentHint"], op.idempotent);
        assert_eq!(ann["openWorldHint"], op.open_world);
    }

    let (_, list) = post_rpc(
        &client,
        &handle.mcp_url(),
        Some(&sid),
        &json!({"jsonrpc": "2.0", "id": 3, "method": "resources/list"}),
    )
    .await;
    let resources = list["result"]["resources"].as_array().expect("resources");
    for uri in [
        "runvil://docs/index",
        "runvil://docs/model-card",
        "runvil://models/roles",
    ] {
        assert!(resources.iter().any(|entry| entry["uri"] == uri), "{uri}");
    }

    let (_, doc) = post_rpc(
        &client,
        &handle.mcp_url(),
        Some(&sid),
        &json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "resources/read",
            "params": { "uri": "runvil://docs/cli" }
        }),
    )
    .await;
    assert!(
        doc["result"]["contents"][0]["text"]
            .as_str()
            .expect("t")
            .contains("runvil hello.md")
    );
    let tool = modern_rpc(
        &client,
        &handle,
        5,
        "tools/call",
        json!({"name":"runvil_doc","arguments":{"topics":["runvil/cli"]}}),
        false,
    )
    .await;
    assert_eq!(
        tool["structuredContent"]["markdown"],
        doc["result"]["contents"][0]["text"]
    );
    assert_eq!(
        tool["content"][0]["text"],
        tool["structuredContent"]["markdown"]
    );

    handle.shutdown().await;
}

const SLOW: &str = "---\nname: slow\ndescription: Slow\nrunvil: 0\n---\n\n\
    ## Wait\n\n```lua\n\
    local h = tasks.spawn('../Park')\n\
    tasks.join({ h }, { timeout = 0.35 })\n\
    tasks.cancel(h)\n\
    return 'DONE_SLOW'\n\
    ```\n\n\
    ## Park\n\n```lua\n\
    tasks.receive()\n\
    ```\n";
const PARKED: &str = "---\nname: cancel_me\ndescription: Cancel\nrunvil: 0\n---\n\n\
    ## Wait\n\n```lua\n\
    tasks.receive()\n\
    return 'NEVER'\n\
    ```\n";

#[tokio::test]
async fn modern_tasks_are_request_scoped_and_embed_the_same_private_job_result() {
    let handle = start_server(ServeOptions {
        port: 0,
        no_keyring: true,
        publish_daemon_file: false,
        ..ServeOptions::default()
    })
    .await
    .unwrap();
    let client = loopback_client();
    let key = "b49542e0-9b30-460f-9fde-2cdfe114c9cd";
    let request = json!({"name":"runvil_run", "arguments":{
        "source":SLOW,"offline":true,"wait_seconds":0,"retry_key":key
    }});
    let seed = modern_rpc(&client, &handle, 1, "tools/call", request.clone(), true).await;
    assert_eq!(seed["resultType"], "task", "{seed}");
    assert_eq!(seed["status"], "working");
    let task_id = seed["taskId"].as_str().unwrap();
    assert!(!task_id.is_empty());
    assert!(seed["ttlMs"].as_u64().unwrap() >= 86_400_000);
    assert!(seed["pollIntervalMs"].as_u64().unwrap() > 0);
    assert!(!seed.to_string().contains(key));

    // Same client, same submission, but no extension on this request.
    let ordinary = modern_rpc(&client, &handle, 2, "tools/call", request, false).await;
    assert_eq!(ordinary["resultType"], "complete", "{ordinary}");
    let job_id = ordinary["structuredContent"]["job_id"].as_str().unwrap();
    assert_ne!(job_id, task_id);
    assert!(!ordinary.to_string().contains(task_id));
    let recovered = modern_rpc(
        &client,
        &handle,
        3,
        "tools/call",
        json!({"name":"runvil_get_job","arguments":{"retry_key":key,"wait_seconds":5}}),
        false,
    )
    .await;
    assert_eq!(recovered["structuredContent"]["job_id"], job_id);
    assert_eq!(recovered["structuredContent"]["output"], "DONE_SLOW");
    let detail = modern_rpc(
        &client,
        &handle,
        4,
        "tasks/get",
        json!({"taskId":task_id}),
        true,
    )
    .await;
    assert_eq!(detail["resultType"], "complete");
    assert_eq!(detail["taskId"], task_id);
    assert_eq!(detail["status"], "completed", "{detail}");
    let result = &detail["result"];
    assert_eq!(result["structuredContent"], recovered["structuredContent"]);
    assert_eq!(result["content"], recovered["content"]);
    assert!(!result.to_string().contains(task_id));
    assert!(!result.to_string().contains(key));

    let parked = modern_rpc(
        &client,
        &handle,
        5,
        "tools/call",
        json!({"name":"runvil_run","arguments":{
            "source":PARKED,"offline":true,"wait_seconds":0,"timeout_seconds":30
        }}),
        true,
    )
    .await;
    assert_eq!(parked["resultType"], "task", "{parked}");
    let task = json!({"taskId":parked["taskId"]});
    let update = modern_rpc(
        &client,
        &handle,
        "update",
        "tasks/update",
        json!({"taskId":parked["taskId"],"inputResponses":{}}),
        true,
    )
    .await;
    assert_eq!(update["resultType"], "complete");
    let ack = modern_rpc(&client, &handle, 6, "tasks/cancel", task.clone(), true).await;
    assert_eq!(ack["resultType"], "complete");
    assert!(ack.get("status").is_none());
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut id = 6;
        loop {
            id += 1;
            let state = modern_rpc(&client, &handle, id, "tasks/get", task.clone(), true).await;
            assert_eq!(state["taskId"], parked["taskId"]);
            if state["status"] == "cancelled" {
                break;
            }
            assert_eq!(state["status"], "working", "{state}");
            tokio::time::sleep(Duration::from_millis(
                state["pollIntervalMs"].as_u64().unwrap(),
            ))
            .await;
        }
    })
    .await
    .expect("task cancellation confirmed");
    handle.shutdown().await;
}

#[tokio::test]
async fn detached_job_gets_a_full_idle_window_after_completion() {
    let options = ServeOptions {
        port: 0,
        no_keyring: true,
        publish_daemon_file: false,
        idle_timeout_secs: Some(0),
        ..ServeOptions::default()
    };
    assert!(matches!(
        start_server(options.clone()).await,
        Err(agent_mcp::McpError::Config(_))
    ));
    let handle = start_server(ServeOptions {
        idle_timeout_secs: Some(3),
        ..options
    })
    .await
    .expect("start");
    let dir = TempDir::new().expect("prompt directory");
    let prompt = dir.path().join("slow.md");
    // Wait for completion so Windows CI load cannot race a fixed sleep; completion
    // itself must keep the server alive for a full three-second idle window.
    std::fs::write(&prompt, SLOW.replace("0.35", "3.5")).expect("slow prompt");
    let submitted = modern_rpc(
        &loopback_client(),
        &handle,
        1,
        "tools/call",
        json!({"name":"runvil_run","arguments":{"prompt":prompt,"offline":true,"wait_seconds":0}}),
        false,
    )
    .await;
    let id = submitted["structuredContent"]["job_id"]
        .as_str()
        .expect("receipt");
    let receipt = modern_rpc(
        &loopback_client(),
        &handle,
        2,
        "tools/call",
        json!({"name":"runvil_get_job","arguments":{"job_id":id,"wait_seconds":10}}),
        false,
    )
    .await;
    let completed_at = Instant::now();
    assert_eq!(
        receipt["structuredContent"]["status"], "completed",
        "{receipt}"
    );
    tokio::time::timeout(Duration::from_secs(7), handle.wait())
        .await
        .expect("idle shutdown");
    assert!(completed_at.elapsed() >= Duration::from_secs(3));
}

#[tokio::test]
async fn background_job_survives_disconnect_emits_no_journal_note_and_cancels() {
    let temp = TempDir::new().expect("tempdir");
    let slow = temp.path().join("slow.md");
    std::fs::write(&slow, SLOW).expect("slow prompt");
    let cancel_me = temp.path().join("cancel.md");
    std::fs::write(&cancel_me, PARKED).expect("parked prompt");

    let handle = start_server(ServeOptions {
        port: 0,
        no_keyring: true,
        publish_daemon_file: false,
        ..ServeOptions::default()
    })
    .await
    .expect("start");
    let client = loopback_client();
    let (sid, _) = init_session(&client, &handle).await;

    let run = call_tool(
        &client,
        &handle,
        &sid,
        2,
        "runvil_run",
        json!({ "prompt": slow.to_string_lossy(), "offline": true, "wait_seconds": 0 }),
    )
    .await;
    let sc = &run["result"]["structuredContent"];
    assert!(matches!(sc["status"].as_str(), Some("queued" | "running")));
    let job_id = sc["job_id"].as_str().expect("job_id").to_owned();
    assert!(sc["next_step"].as_str().unwrap().contains("runvil_get_job"));
    assert!(sc["note"].as_str().expect("note").contains("journal"));

    let del = client
        .delete(handle.mcp_url())
        .header("mcp-session-id", &sid)
        .header("mcp-protocol-version", LEGACY)
        .send()
        .await
        .expect("del");
    assert_eq!(del.status(), reqwest::StatusCode::ACCEPTED);
    let stale = client
        .get(handle.mcp_url())
        .header("accept", "text/event-stream")
        .header("mcp-session-id", &sid)
        .header("mcp-protocol-version", LEGACY)
        .send()
        .await
        .unwrap();
    assert_eq!(stale.status(), reqwest::StatusCode::NOT_FOUND);

    let (sid2, _) = init_session(&client, &handle).await;
    for (id, name) in [(8, "runvil_get_job"), (9, "runvil_inspect")] {
        let denied = call_tool(&client, &handle, &sid2, id, name, json!({})).await;
        assert_eq!(denied["result"]["isError"], true, "{denied}");
        let error = &denied["result"]["structuredContent"];
        assert_eq!(error["diagnostic"]["code"], "cli.usage");
        assert!(error.get("jobs").is_none());
        assert!(!denied.to_string().contains(&job_id));
    }
    let done = call_tool(
        &client,
        &handle,
        &sid2,
        10,
        "runvil_get_job",
        json!({ "job_id": job_id, "wait_seconds": 5 }),
    )
    .await;
    assert_eq!(
        done["result"]["structuredContent"]["status"], "completed",
        "{done}"
    );
    assert_eq!(done["result"]["structuredContent"]["output"], "DONE_SLOW");
    assert_eq!(done["result"]["structuredContent"]["job_id"], job_id);
    assert!(done["result"]["structuredContent"]["run_id"].is_null());

    let long = call_tool(
        &client,
        &handle,
        &sid2,
        11,
        "runvil_run",
        json!({ "prompt": cancel_me.to_string_lossy(), "offline": true, "wait_seconds": 0 }),
    )
    .await;
    let cid = long["result"]["structuredContent"]["job_id"]
        .as_str()
        .expect("cid")
        .to_owned();
    let t0 = Instant::now();
    let requested = call_tool(
        &client,
        &handle,
        &sid2,
        12,
        "runvil_cancel",
        json!({ "job_id": cid }),
    )
    .await;
    assert_eq!(
        requested["result"]["structuredContent"]["cancel_requested"],
        true
    );
    let canceled = call_tool(
        &client,
        &handle,
        &sid2,
        13,
        "runvil_get_job",
        json!({ "job_id": cid, "wait_seconds": 5 }),
    )
    .await;
    assert!(t0.elapsed() < Duration::from_secs(3));
    assert_eq!(canceled["result"]["isError"], true);
    let outcome = &canceled["result"]["structuredContent"];
    assert_eq!(outcome["job_id"], cid);
    assert_eq!(outcome["status"], "canceled");
    assert_eq!(outcome["diagnostic"]["code"], "run.canceled");
    assert!(
        canceled["result"]["content"][0]["text"]
            .as_str()
            .expect("t")
            .contains("run.canceled")
    );

    handle.shutdown().await;
}

const ORIGINAL_KEY: &str = "sk-shared-key-12345";
const ROTATED_KEY: &str = "sk-rotated-key-67890";
const STORED_OPENAI_KEY: &str = "sk-vault-only-12345";

fn assert_job_routes(requests: &[String]) {
    // Match by prompt, not by the order in which concurrent jobs reached the mock.
    let mut expected = BTreeMap::new();
    for (job, default, fast) in [
        ("w0", "m1", "m1"),
        ("w1", "pro", "pro"),
        ("w2", "role", "quick"),
        ("w3", "pro", "small"),
        ("w4", "pro", "pro"),
    ] {
        expected.insert(format!("hi {job}"), ("custom", Some(ORIGINAL_KEY), default));
        expected.insert(format!("fast {job}"), ("custom", Some(ORIGINAL_KEY), fast));
    }
    expected.insert(
        "stored".into(),
        ("openai", Some(STORED_OPENAI_KEY), "probe"),
    );
    expected.insert("after".into(), ("custom", Some(ORIGINAL_KEY), "pro"));
    assert_eq!(requests.len(), expected.len());
    for request in requests {
        let (headers, body) = request.split_once("\r\n\r\n").expect("HTTP request");
        let body: Value = serde_json::from_str(body).expect("chat request");
        let prompt = body["messages"][0]["content"].as_str().expect("prompt");
        let (route, key, model) = expected.remove(prompt).expect("unique job and round");
        assert!(
            headers.starts_with(&format!("POST /{route}/v1/chat/completions ")),
            "{prompt}"
        );
        assert_eq!(body["model"], model, "{prompt}");
        let auth: Vec<_> = headers
            .lines()
            .filter_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("authorization")
                    .then(|| value.trim())
            })
            .collect();
        assert_eq!(
            auth,
            key.map(|k| format!("Bearer {k}")).as_slice(),
            "{prompt}"
        );
    }
}

// Run just this test in a clean process. Provider and Brave environment
// settings otherwise override the test vault, even with credentials_dir set.
fn run_isolated_jobs(test: &str, check_models: impl FnOnce(&[String])) {
    let home = TempDir::new().expect("isolated home");
    let requests = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&requests);
    let llm_mock = MockHttp::start(move |mut stream| {
        let Some(request) = read_req(&mut stream) else {
            return;
        };
        log.lock().expect("log").push(request);
        let sse = concat!(
            "data: {\"id\":\"1\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"LLM_OK\"},\"finish_reason\":null}]}\n\n",
            "data: {\"id\":\"1\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: {\"id\":\"1\",\"choices\":[],\"usage\":{\"prompt_tokens\":12,\"completion_tokens\":4,\"total_tokens\":16}}\n\n",
            "data: [DONE]\n\n",
        );
        let _ = stream.write_all(&http_ok("text/event-stream", sse));
    });
    let origin = format!("http://{}", llm_mock.addr);
    let child = isolated_client(test, &home, &origin)
        .output()
        .expect("isolated MCP fixture");
    llm_mock.stop();
    assert!(child.status.success(), "{child:?}");
    check_models(&requests.lock().expect("log"));
}

fn isolated_client(test: &str, home: &TempDir, origin: &str) -> std::process::Command {
    let mut command = std::process::Command::new(std::env::current_exe().expect("test binary"));
    command
        .args(["--exact", test])
        .env_clear()
        .envs(
            [
                "PATH",
                "SystemRoot",
                "TEMP",
                "TMP",
                "TMPDIR",
                "LD_LIBRARY_PATH",
                "DYLD_FALLBACK_LIBRARY_PATH",
            ]
            .into_iter()
            .filter_map(|k| std::env::var_os(k).map(|v| (k, v))),
        )
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .env("RUNVIL_TEST_LLM_ORIGIN", origin)
        .env("OPENAI_BASE_URL", format!("{origin}/openai/v1"))
        .env("NO_PROXY", "*");
    command
}

#[tokio::test]
async fn models_discover_environment_credentials_without_keyring() {
    use runvil_host::providers::{ModelSheet, install_model_sheet};

    if std::env::var_os("RUNVIL_TEST_LLM_ORIGIN").is_none() {
        let home = TempDir::new().expect("isolated home");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&requests);
        let server = MockHttp::start(move |mut stream| {
            if let Some(request) = read_req(&mut stream) {
                log.lock().expect("log").push(request);
                let _ = stream.write_all(&http_ok(
                    "application/json",
                    r#"{"data":[{"id":"review"},{"id":"artist"}]}"#,
                ));
            }
        });
        let child = isolated_client(
            "models_discover_environment_credentials_without_keyring",
            &home,
            &format!("http://{}", server.addr),
        )
        .env("OPENAI_API_KEY", ORIGINAL_KEY)
        .env(
            "RUNVIL_EMBEDDINGS_DIR",
            std::env::current_exe().expect("test binary"),
        )
        .output()
        .expect("isolated discovery");
        server.stop();
        assert!(child.status.success(), "{child:?}");
        let log = requests.lock().expect("log");
        assert_eq!(log.len(), 2);
        for request in &*log {
            assert!(request.starts_with("GET /openai/v1/models "));
            assert!(request.contains(ORIGINAL_KEY));
        }
        return;
    }
    // This child owns the process-wide catalog. Both listings read the
    // same newer sheet and the mock provides only the upstream names.
    let sheet = ModelSheet::parse(r#"{
        "schema_version":3, "generated_at":"2099-01-01T00:00:00Z",
        "providers":{"openai":{"models":[
            {"id":"review","input":{"image":true},"output":{"text":true,"image":false},
             "controls":{"tools_with_image_input":true},
             "dialects":{"openai-responses":{"controls":{"tools_with_image_input":false}}}},
            {"id":"artist","kind":"image","input":{"text":true},"output":{"image":true,"text":false},
             "deprecation":{"status":"retired","replacement":"artist-v2"}}
        ]}}
    }"#).unwrap();
    assert!(install_model_sheet(sheet.clone()));
    assert!(!install_model_sheet(sheet));
    let handle = start_server(ServeOptions {
        port: 0,
        no_keyring: true,
        publish_daemon_file: false,
        ..ServeOptions::default()
    })
    .await
    .expect("daemon");
    let client = loopback_client();
    for (id, arguments) in [
        (1, json!({"discover":false})),
        (2, json!({"provider":"openai"})),
    ] {
        let reply = modern_rpc(
            &client,
            &handle,
            id,
            "tools/call",
            json!({"name":"runvil_models","arguments":arguments}),
            false,
        )
        .await;
        let body = &reply["structuredContent"];
        assert_eq!(body["storage"], "disabled", "{reply}");
        if id == 1 {
            assert_eq!(body["providers"], json!([]));
        } else {
            let gateway: Value = client
                .get(format!("{}/v1/models?provider=openai", handle.base_url()))
                .bearer_auth(handle.daemon_token())
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .json()
                .await
                .unwrap();
            let entries = gateway["data"].as_array().unwrap();
            let models = body["providers"][0]["models"].as_array().unwrap();
            assert_eq!(models.len(), 4);
            assert_eq!(entries.len(), models.len());
            let (_, local) = runvil_host::client::Broker::builder()
                .with_catalog_model("openai/artist")
                .with_catalog_model("openai/review")
                .with_catalog_model("openai-responses/artist")
                .with_catalog_model("openai-responses/review")
                .local_models()
                .unwrap();
            for model in models {
                let entry = entries.iter().find(|e| e["id"] == model["slug"]).unwrap();
                let descriptor: runvil_types::ModelDescriptor =
                    serde_json::from_value(entry["runvil"].clone()).unwrap();
                let offline = local.get(descriptor.id()).unwrap();
                assert_eq!(offline.controls, descriptor.controls);
                assert_eq!(offline.kind, descriptor.kind);
                assert_eq!(offline.deprecation, descriptor.deprecation);
                for key in ["kind", "input", "output", "controls", "deprecation"] {
                    assert_eq!(entry["runvil"][key], model[key], "{key}: {model}");
                }
                if model["model_id"] == "artist" {
                    assert_eq!(model["kind"], "image");
                    assert_eq!(model["output"]["text"], false);
                    assert_eq!(model["output"]["image"], true);
                    assert_eq!(model["deprecation"]["status"], "retired");
                    assert_eq!(model["deprecation"]["replacement"], "artist-v2");
                    assert!(model["controls"].get("tools_with_image_input").is_none());
                } else {
                    assert_eq!(model["input"]["image"], true);
                    assert_eq!(
                        model["controls"]["tools_with_image_input"],
                        model["slug"] == "openai/review"
                    );
                }
            }
        }
    }
    handle.shutdown().await;
}

async fn assert_control_plane(client: &reqwest::Client, handle: &ServerHandle, sid: &str) {
    let (_, reply) = tokio::time::timeout(
        Duration::from_secs(5),
        post_rpc(
            client,
            &handle.mcp_url(),
            Some(sid),
            &json!({"jsonrpc": "2.0", "id": 999, "method": "tools/list"}),
        ),
    )
    .await
    .expect("control plane blocked");
    assert!(reply["result"]["tools"].is_array());
}

#[tokio::test]
async fn five_concurrent_runs_share_pacer_and_brave_rps_queue_with_fast_control_plane() {
    let Ok(origin) = std::env::var("RUNVIL_TEST_LLM_ORIGIN") else {
        run_isolated_jobs(
            "five_concurrent_runs_share_pacer_and_brave_rps_queue_with_fast_control_plane",
            assert_job_routes,
        );
        return;
    };
    let temp = TempDir::new().expect("tempdir");
    let search_times = Arc::new(Mutex::new(Vec::new()));
    let st_c = Arc::clone(&search_times);
    let waiting = Arc::new(tokio::sync::Notify::new());
    let notify = Arc::clone(&waiting);
    let (release, resume) = std::sync::mpsc::channel();
    let resume = Mutex::new(resume);
    let brave_mock = MockHttp::start(move |mut stream| {
        if read_req(&mut stream).is_none() {
            return;
        }
        let fifth = {
            let mut times = st_c.lock().expect("lock");
            times.push(Instant::now());
            times.len() == 5
        };
        if fifth {
            notify.notify_one();
            resume
                .lock()
                .expect("gate")
                .recv_timeout(Duration::from_secs(20))
                .expect("release search");
        }
        let body = r#"{"web":{"results":[{"title":"Runvil","url":"https://example.com/r","description":"ok"}]}}"#;
        let _ = stream.write_all(&http_ok("application/json", body));
    });

    let creds_dir = temp.path().join("creds");
    let store = agent_auth::CredentialStore::open_vault_only(creds_dir.clone());
    let configure = |key: &str| {
        store
            .upsert_custom_endpoint(
                "mock-ep",
                "Mock Ep",
                &format!("{origin}/custom/v1"),
                agent_auth::Dialect::OpenAi,
                Some(key),
            )
            .expect("ep");
    };
    configure(ORIGINAL_KEY);
    store
        .set_default_model(Some("mock-ep/pro"))
        .expect("default");
    store.set("openai", STORED_OPENAI_KEY).expect("stored key");
    store.set("brave", "BSA-shared-brave-key").expect("brave");
    store
        .set_base_url("brave", Some(&format!("http://{}", brave_mock.addr)))
        .expect("url");

    let prompt = temp.path().join("concurrent.md");
    std::fs::write(
        &prompt,
        "---\nname: conc\ndescription: Concurrent\nrunvil: 0\nuses: [web]\n\
         models:\n  fast:\n    fallback: default\n---\n\n\
         ## Go\n\n```lua\n\
         local reply = models.infer(models.get('default'), 'hi ' .. tostring(args.text))\n\
         local raw = tools.call('web/search', { query = 'runvil ' .. tostring(args.text), count = 1 })\n\
         local hits = json.decode(raw)\n\
         assert(models.infer(models.get('fast'), 'fast ' .. tostring(args.text)) == 'LLM_OK')\n\
         return reply .. '+' .. tostring(hits.results[1].title)\n\
         ```\n",
    )
    .expect("write");

    let handle = start_server(ServeOptions {
        port: 0,
        no_keyring: false,
        search_rps: Some(5.0),
        credentials_dir: Some(creds_dir),
        publish_daemon_file: false,
        ..ServeOptions::default()
    })
    .await
    .expect("start");
    let client = loopback_client();
    let (sid, _) = init_session(&client, &handle).await;

    let mut set = tokio::task::JoinSet::new();
    let jobs = [
        json!({"model": "mock-ep/m1"}),
        json!({}),
        json!({"model": "mock-ep/m2", "roles": {"default":"mock-ep/role", "fast":"mock-ep/quick"}}),
        json!({"roles": {"fast":"mock-ep/small"}}),
        json!({}),
    ];
    for (idx, mut arguments) in jobs.into_iter().enumerate() {
        let c = client.clone();
        let url = handle.mcp_url();
        let s = sid.clone();
        arguments["prompt"] = json!(prompt);
        arguments["input"] = json!(format!("w{idx}"));
        arguments["wait_seconds"] = json!(30);
        set.spawn(async move {
            let (_, reply) = post_rpc(
                &c,
                &url,
                Some(&s),
                &json!({
                    "jsonrpc": "2.0",
                    "id": 100 + idx,
                    "method": "tools/call",
                    "params": { "name": "runvil_run", "arguments": arguments }
                }),
            )
            .await;
            reply
        });
    }

    // Every job has made its first model call. Hold the fifth search so the
    // control plane must respond while a job is blocked between model rounds.
    tokio::time::timeout(Duration::from_secs(20), waiting.notified())
        .await
        .expect("fifth search");
    assert_control_plane(&client, &handle, &sid).await;
    configure(ROTATED_KEY);
    release.send(()).expect("release search");

    while let Some(joined) = set.join_next().await {
        let val = joined.expect("join");
        assert_eq!(
            val["result"]["structuredContent"]["status"], "completed",
            "{val}"
        );
        assert_eq!(
            val["result"]["structuredContent"]["output"],
            "LLM_OK+Runvil"
        );
        let progress = &val["result"]["structuredContent"]["progress"];
        assert_eq!(progress["rounds"], 2, "{progress}");
        assert_eq!(progress["prompt_tokens"], 24, "{progress}");
        assert_eq!(progress["completion_tokens"], 8, "{progress}");
    }

    let times = search_times.lock().expect("lock").clone();
    assert_eq!(times.len(), 5);
    let span = times
        .last()
        .expect("last")
        .saturating_duration_since(*times.first().expect("first"));
    assert!(
        span >= Duration::from_millis(700),
        "expected shared 5 RPS Brave spacing (>=700ms across 5 calls), got {span:?}"
    );

    // Only the daemon configures credential policy. Reject the attempted
    // override before admission. The next default job sees the rotated key.
    std::fs::write(
        &prompt,
        "---\nname: probe\ndescription: Probe\nrunvil: 0\n\
         models:\n  fast:\n    fallback: default\n---\n\n\
         ## Go\n\n```lua\n\
         local role = args.text == 'environment' and 'fast' or 'default'\n\
         return models.infer(models.get(role), args.text)\n\
         ```\n",
    )
    .expect("probe");
    for (id, mut args) in [
        (200, json!({"input":"stored", "model":"openai/probe"})),
        (
            201,
            json!({"input":"environment", "model":"openai/probe", "no_keyring":true}),
        ),
        (202, json!({"input":"after"})),
    ] {
        args["prompt"] = json!(prompt);
        args["wait_seconds"] = json!(30);
        let value = call_tool(&client, &handle, &sid, id, "runvil_run", args).await;
        if id == 201 {
            let error = &value["result"]["structuredContent"];
            assert_eq!(error["diagnostic"]["code"], "cli.usage");
            assert!(error.get("job_id").is_none());
            continue;
        }
        assert_eq!(
            value["result"]["structuredContent"]["output"], "LLM_OK",
            "{value}"
        );
    }

    handle.shutdown().await;
    brave_mock.stop();
}

const BRAVE_A: &str = "BSA-first-search-only";
const BRAVE_B: &str = "BSA-next-search-only";
const BRAVE_PATH: &str = "private-brave-deployment";

fn assert_brave_sends(calls: &[(Instant, String)]) {
    let mut queries = Vec::new();
    for (i, (_, raw)) in calls.iter().enumerate() {
        let (request, headers) = raw.split_once("\r\n").expect("request line");
        let target = request.strip_prefix("GET ").expect("Brave GET");
        let (path, _) = target.split_once(' ').expect("request target");
        let url = reqwest::Url::parse(&format!("http://localhost{path}")).expect("URL");
        assert_eq!(url.path(), format!("/{BRAVE_PATH}/web/search"));
        let params: BTreeMap<_, _> = url.query_pairs().collect();
        assert_eq!(params["count"], "3"); // Brave overfetches for one cleaned result.
        queries.push(params["q"].to_string());
        let tokens: Vec<_> = headers
            .lines()
            .filter_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("x-subscription-token")
                    .then(|| value.trim())
            })
            .collect();
        let expected = BRAVE_A;
        assert!(
            matches!(tokens.as_slice(), [token] if *token == expected),
            "unexpected credential on send {i}: {}",
            params["q"]
        );
        assert!(
            !headers
                .lines()
                .any(|line| line.to_ascii_lowercase().starts_with("authorization:"))
        );
    }
    assert_eq!(calls.len(), 9);
    queries[..5].sort_unstable();
    assert_eq!(
        queries,
        [
            "job2", "job3", "job4", "job5", "job6", "again", "next", "rejected", "removed"
        ]
    );
    // Allow loopback scheduling jitter, but catch both bursts and the 1 RPS default.
    for pair in calls[..5].windows(2) {
        let gap = pair[1].0.duration_since(pair[0].0);
        assert!(gap >= Duration::from_millis(160), "5 RPS gap: {gap:?}");
    }
    let span = calls[4].0.duration_since(calls[0].0);
    assert!(span < Duration::from_secs(2), "5 RPS span: {span:?}");
}

fn assert_search_error(reply: &Value, expected: &str) {
    assert_eq!(reply["result"]["isError"], true, "{reply}");
    let text = reply.to_string();
    assert!(text.contains(expected), "{text}");
    for private in [BRAVE_A, BRAVE_B, BRAVE_PATH] {
        assert!(!text.contains(private), "private Brave data in MCP error");
    }
}

#[tokio::test]
async fn five_search_only_jobs_share_brave_spacing_and_pin_credentials() {
    if std::env::var_os("RUNVIL_TEST_LLM_ORIGIN").is_none() {
        run_isolated_jobs(
            "five_search_only_jobs_share_brave_spacing_and_pin_credentials",
            |requests| assert!(requests.is_empty(), "unexpected model call"),
        );
        return;
    }
    let temp = TempDir::new().expect("tempdir");
    let calls = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&calls);
    let (gate, mut waiting) = tokio::sync::mpsc::unbounded_channel();
    let ok = http_ok("application/json", r#"{"web":{"results":[]}}"#);
    let success = ok.clone();
    let brave = MockHttp::start(move |mut stream| {
        let Some(raw) = read_req(&mut stream) else {
            return;
        };
        let rejected = raw.contains("q=rejected");
        let first_wave = {
            let mut sends = log.lock().expect("search log");
            sends.push((Instant::now(), raw));
            sends.len() <= 5
        };
        if first_wave {
            let _ = gate.send(stream);
        } else if rejected {
            let _ = write!(
                stream,
                "HTTP/1.1 403 Forbidden\r\nConnection: close\r\n\r\nrejected {BRAVE_B} at /{BRAVE_PATH}/web/search"
            );
        } else {
            let _ = stream.write_all(&success);
        }
    });

    let creds = temp.path().join("creds");
    let store = agent_auth::CredentialStore::open_vault_only(creds.clone());
    store.set("brave", BRAVE_A).expect("initial key");
    store
        .set_base_url(
            "brave",
            Some(&format!("http://{}/{BRAVE_PATH}", brave.addr)),
        )
        .expect("Brave URL");
    let prompt = temp.path().join("search.md");
    std::fs::write(
        &prompt,
        "---\nname: search\ndescription: Search only\nrunvil: 0\nuses: [web]\n---\n\n\
         ## Go\n\n```lua\n\
         local function search(q)\n\
           return json.decode(tools.call('web/search', {query = q, count = 1})).query\n\
         end\n\
         local result = search(args.text)\n\
         if args.text == 'job2' then assert(search('again') == 'again') end\n\
         return result\n\
         ```\n",
    )
    .expect("write search prompt");
    let handle = start_server(ServeOptions {
        port: 0,
        search_rps: Some(5.0),
        credentials_dir: Some(creds.clone()),
        publish_daemon_file: false,
        ..ServeOptions::default()
    })
    .await
    .expect("start");
    let client = loopback_client();
    let (sid, _) = init_session(&client, &handle).await;
    // Select direct routing without letting model pacing space the searches.
    let run = |id, input: &str, no_keyring: bool| {
        let mut args =
            json!({"prompt":prompt,"input":input,"model":"openai/unused","wait_seconds":30});
        if no_keyring {
            args["no_keyring"] = json!(true);
        }
        call_tool(&client, &handle, &sid, id, "runvil_run", args)
    };
    let start = tokio::sync::Barrier::new(5);
    let job = |id| {
        let input = format!("job{id}");
        let call = run(id, &input, false);
        let ready = start.wait();
        async move {
            ready.await;
            let reply = call.await;
            assert_eq!(
                reply["result"]["structuredContent"]["output"], input,
                "{reply}"
            );
        }
    };
    // Hold every first response until all five Hosts are live. Job 2 searches
    // again only after rotation, using its original resource.
    let rotate = async {
        let mut pending = Vec::new();
        for _ in 0..5 {
            pending.push(waiting.recv().await.expect("blocked search"));
        }
        assert_control_plane(&client, &handle, &sid).await;
        store.set("brave", BRAVE_B).expect("rotate Brave key");
        for mut stream in pending {
            stream.write_all(&ok).expect("release search");
        }
    };
    tokio::time::timeout(Duration::from_secs(20), async {
        tokio::join!(job(2), job(3), job(4), job(5), job(6), rotate);
    })
    .await
    .expect("five searches");
    let next = run(8, "next", false).await;
    assert_eq!(
        next["result"]["structuredContent"]["output"], "next",
        "{next}"
    );
    assert_search_error(&run(9, "rejected", false).await, "403");
    assert_eq!(
        run(10, "environment", true).await["result"]["structuredContent"]["diagnostic"]["code"],
        "cli.usage"
    );
    assert!(store.remove("brave").expect("remove Brave key"));
    assert_eq!(
        run(11, "removed", false).await["result"]["structuredContent"]["output"],
        "removed"
    );
    std::fs::write(creds.join("credentials.vault.toml"), "[").expect("break vault");
    assert_eq!(
        run(12, "environment", true).await["result"]["structuredContent"]["diagnostic"]["code"],
        "cli.usage"
    );
    handle.shutdown().await;
    brave.stop();
    assert_brave_sends(&calls.lock().expect("search log"));
}

#[tokio::test]
async fn check_prompt_versions_rejects_invalid_links() {
    let temp = TempDir::new().expect("tempdir");
    let prompt = temp.path().join("main.md");
    std::fs::write(
        &prompt,
        "---\nname: main\ndescription: Main\nrunvil: 0\nprompts: [note.md]\n---\n\n## Run\n\nHello.\n",
    )
    .expect("write entry");
    let handle = start_server(ServeOptions {
        port: 0,
        no_keyring: true,
        publish_daemon_file: false,
        ..ServeOptions::default()
    })
    .await
    .expect("start");
    let client = loopback_client();
    let (sid, _) = init_session(&client, &handle).await;
    for (id, version, code) in [
        (2, "", "prompt.structure_invalid"),
        (3, "runvil: 1\n", "prompt.unsupported_version"),
    ] {
        std::fs::write(
            temp.path().join("note.md"),
            format!("---\nname: footer\ndescription: Footer\n{version}---\n\n## Run\n\nHello.\n"),
        )
        .expect("write link");
        let check = call_tool(
            &client,
            &handle,
            &sid,
            id,
            "runvil_check",
            json!({ "prompt": prompt }),
        )
        .await;
        assert_eq!(check["result"]["isError"], true, "{check}");
        let diagnostic = &check["result"]["structuredContent"]["diagnostic"];
        assert_eq!(diagnostic["code"], code);
        assert_eq!(diagnostic["facts"]["name"], "footer");
    }
    handle.shutdown().await;
}

#[tokio::test]
async fn failed_journaled_run_forensics_windowed_events_store_read_and_replay() {
    let temp = TempDir::new().expect("tempdir");
    let prompt = temp.path().join("pipeline.md");
    let journal = temp.path().join("pipe.db");
    std::fs::write(
        &prompt,
        "---\nname: pipe\ndescription: Pipeline\nrunvil: 0\n---\n\n\
         ## Step1\n\n```lua\nstore.write('artifact.md', 'saved_stage_1')\n```\n\n\
         ## Step2\n\n```lua\nerror('broken_stage_2')\n```\n",
    )
    .expect("w");

    let handle = start_server(ServeOptions {
        port: 0,
        no_keyring: true,
        publish_daemon_file: false,
        ..ServeOptions::default()
    })
    .await
    .expect("start");
    let client = loopback_client();
    let (sid, _) = init_session(&client, &handle).await;

    let failed = call_tool(
        &client,
        &handle,
        &sid,
        2,
        "runvil_run",
        json!({
            "prompt": prompt.to_string_lossy(),
            "journal": journal.to_string_lossy(),
            "offline": true,
            "wait_seconds": 10
        }),
    )
    .await;
    assert_eq!(failed["result"]["isError"], true);
    let failure = &failed["result"]["structuredContent"];
    assert_eq!(failure["status"], "failed");
    assert_eq!(failure["run_id"], 1);
    assert_eq!(failure["journal"], json!(journal));
    assert!(failure["diagnostic"]["code"].is_string());
    assert!(failure["job_id"].is_string());
    assert!(failure["next_step"].is_string());

    let summary = call_tool(
        &client,
        &handle,
        &sid,
        3,
        "runvil_inspect",
        json!({
            "run_id": failure["run_id"],
            "journal": failure["journal"],
            "read_store": "artifact.md"
        }),
    )
    .await;
    let sc = &summary["result"]["structuredContent"];
    assert_eq!(sc["journal"], failure["journal"]);
    assert_eq!(sc["run"]["run_id"], failure["run_id"]);
    assert_eq!(sc["failure"]["failing_section"], "Step2");
    let hint = sc["failure"]["replay_hint"].as_str().expect("replay hint");
    assert!(hint.contains("until_before=\"Step2\""), "{hint}");
    assert!(
        hint.contains("prompt=") && hint.contains("runvil_replay"),
        "{hint}"
    );
    assert_eq!(sc["store_file"]["text"], "saved_stage_1");

    let ev = call_tool(
        &client,
        &handle,
        &sid,
        4,
        "runvil_inspect",
        json!({
            "run_id": 1,
            "journal": journal.to_string_lossy(),
            "manifest": true,
            "events": true,
            "rounds": true,
            "tail": 3
        }),
    )
    .await;
    let views = &ev["result"]["structuredContent"];
    assert_eq!(views["events"]["returned"], 3);
    assert_eq!(views["rounds"]["returned"], 0);
    assert!(views["manifest"].is_object());

    let call = |id, name, args| call_tool(&client, &handle, &sid, id, name, args);
    let dest = temp.path().join("export");
    for (id, (name, args)) in (12..).zip([
        ("runvil_inspect", json!({"journal":journal})),
        ("runvil_inspect", json!({"run_id":1})),
        (
            "runvil_inspect",
            json!({"journal":journal,"run_id":1,"dump_store":dest}),
        ),
        ("runvil_replay", json!({"run_id":1,"offline":true})),
        (
            "runvil_replay",
            json!({"journal":journal,"run_id":1,"step":"typo","offline":true}),
        ),
        (
            "runvil_run",
            json!({"prompt":prompt,"journal":journal,"offline":"true"}),
        ),
    ]) {
        let invalid = call(id, name, args).await;
        assert_eq!(invalid["result"]["isError"], true, "{invalid}");
        let error = &invalid["result"]["structuredContent"];
        assert_eq!(error["diagnostic"]["code"], "cli.usage", "{invalid}");
        assert!(error.get("job_id").is_none());
    }
    assert!(!dest.exists());
    let listed = call(9, "runvil_runs", json!({"journal":journal})).await;
    let listing = &listed["result"]["structuredContent"];
    assert_eq!(listing["journal"], json!(journal));
    assert_eq!(listing["runs"].as_array().unwrap().len(), 1);
    assert_eq!(listing["runs"][0]["run_id"], failure["run_id"]);
    assert_eq!(listing["runs"][0]["status"], "failed");

    let export = json!({"journal":journal,"run_id":1,"directory":dest});
    let written = call(10, "runvil_export", export.clone()).await;
    assert_eq!(
        written["result"]["structuredContent"]["file_count"], 1,
        "{written}"
    );
    let artifact = dest.join("store/0/artifact.md");
    assert_eq!(std::fs::read_to_string(&artifact).unwrap(), "saved_stage_1");
    std::fs::write(&artifact, "edited").unwrap();
    let conflict = call(11, "runvil_export", export).await;
    assert_eq!(conflict["result"]["isError"], true, "{conflict}");
    assert_eq!(
        conflict["result"]["structuredContent"]["diagnostic"]["code"],
        "journal.export_failed"
    );
    assert_eq!(std::fs::read_to_string(&artifact).unwrap(), "edited");

    std::fs::write(
        &prompt,
        "---\nname: pipe\ndescription: Pipeline\nrunvil: 0\n---\n\n\
         ## Step1\n\n```lua\nstore.write('artifact.md', 'saved_stage_1')\n```\n\n\
         ## Step2\n\n```lua\nreturn 'REPLAYED:' .. store.read('artifact.md')\n```\n",
    )
    .expect("w");

    let chk = call_tool(
        &client,
        &handle,
        &sid,
        5,
        "runvil_check",
        json!({ "prompt": prompt.to_string_lossy() }),
    )
    .await;
    assert_eq!(chk["result"]["structuredContent"]["ok"], true);

    let rep = call_tool(
        &client,
        &handle,
        &sid,
        6,
        "runvil_replay",
        json!({
            "run_id": 1,
            "prompt": prompt.to_string_lossy(),
            "journal": journal.to_string_lossy(),
            "until_before": "Step2",
            "offline": true,
            "wait_seconds": 10
        }),
    )
    .await;
    assert_eq!(rep["result"]["structuredContent"]["status"], "completed");
    assert_eq!(rep["result"]["structuredContent"]["run_id"], 2);
    assert_eq!(
        rep["result"]["structuredContent"]["journal"],
        json!(journal)
    );
    assert_eq!(
        rep["result"]["structuredContent"]["output"],
        "REPLAYED:saved_stage_1"
    );

    std::fs::rename(&prompt, temp.path().join("moved.md")).unwrap();
    let archived = call_tool(
        &client,
        &handle,
        &sid,
        7,
        "runvil_replay",
        json!({
            "run_id": rep["result"]["structuredContent"]["run_id"],
            "journal": rep["result"]["structuredContent"]["journal"],
            "workdir": temp.path().join("missing"),
            "wait_seconds": 10
        }),
    )
    .await;
    assert_eq!(
        archived["result"]["structuredContent"]["output"], "REPLAYED:saved_stage_1",
        "{archived}"
    );

    handle.shutdown().await;
}

#[tokio::test]
async fn sse_progress_notifications_are_monotonic_and_precede_final_response() {
    let temp = TempDir::new().expect("tempdir");
    let prompt = temp.path().join("prog.md");
    std::fs::write(
        &prompt,
        "---\nname: prog\ndescription: Progress\nrunvil: 0\n---\n\n\
         ## One\n\n```lua\nlog('phase-1')\n\
         local h = tasks.spawn('../Park')\n\
         tasks.join({ h }, { timeout = 0.35 })\n\
         tasks.cancel(h)\n```\n\n\
         ## Two\n\n```lua\nlog('phase-2')\nreturn 'ALL_DONE'\n```\n\n\
         ## Park\n\n```lua\ntasks.receive()\n```\n",
    )
    .expect("w");

    let handle = start_server(ServeOptions {
        port: 0,
        no_keyring: true,
        publish_daemon_file: false,
        ..ServeOptions::default()
    })
    .await
    .expect("start");
    let client = loopback_client();
    let (sid, _) = init_session(&client, &handle).await;

    let resp = client
        .post(handle.mcp_url())
        .header("content-type", "application/json")
        .header("accept", ACCEPT_BOTH)
        .header("mcp-session-id", &sid)
        .header("mcp-protocol-version", LEGACY)
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 77,
            "method": "tools/call",
            "params": {
                "name": "runvil_run",
                "_meta": { "progressToken": "pt-77" },
                "arguments": {
                    "prompt": prompt.to_string_lossy(),
                    "offline": true,
                    "wait_seconds": 10
                }
            }
        }))
        .send()
        .await
        .expect("sse call");

    assert_eq!(resp.status().as_u16(), 200);
    assert_eq!(
        resp.headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("text/event-stream")
    );
    assert_eq!(
        resp.headers()
            .get("cache-control")
            .and_then(|v| v.to_str().ok()),
        Some("no-cache")
    );
    assert_eq!(
        resp.headers()
            .get("x-accel-buffering")
            .and_then(|v| v.to_str().ok()),
        Some("no")
    );

    let body = resp.text().await.expect("body");
    let frames = sse_frames(&body);
    assert!(!frames.is_empty(), "expected at least final SSE frame");

    let mut saw_final = false;
    let mut last_progress = 0.0;
    for frame in &frames {
        if frame.get("method").and_then(Value::as_str) == Some("notifications/progress") {
            assert!(
                !saw_final,
                "progress notification arrived AFTER final response!"
            );
            assert_eq!(frame["params"]["progressToken"], "pt-77");
            let p = frame["params"]["progress"].as_f64().expect("progress");
            assert!(p > last_progress, "progress must strictly increase");
            last_progress = p;
        } else {
            assert!(!saw_final, "duplicate response");
            assert_eq!(frame["id"], 77);
            assert_eq!(frame["result"]["structuredContent"]["output"], "ALL_DONE");
            saw_final = true;
        }
    }
    assert!(last_progress > 0.0, "missing progress: {body}");
    assert!(saw_final, "missing final JSON-RPC response frame");

    handle.shutdown().await;
}

#[tokio::test]
async fn daemon_caps_the_opened_workspace_concurrency_snapshot() {
    let handle = start_server(ServeOptions {
        port: 0,
        no_keyring: true,
        publish_daemon_file: false,
        max_concurrency: std::num::NonZeroUsize::new(12),
        ..Default::default()
    })
    .await
    .unwrap();
    let client = loopback_client();
    let (sid, _) = init_session(&client, &handle).await;
    let call = |id, name, args| call_tool(&client, &handle, &sid, id, name, args);
    let dir = TempDir::new().unwrap();
    std::fs::write(
        dir.path().join("main.md"),
        "---\nrunvil: 0\nname: test\ndescription: Test\n---\n\n## Run\n\n```lua\nreturn tostring(tasks.concurrency())\n```\n",
    )
    .unwrap();
    let config = dir.path().join("runvil.toml");
    std::fs::write(&config, "max_concurrency = 20").unwrap();
    let opened = call(2, "runvil_open", json!({"directory":dir.path()})).await;
    let id = opened["result"]["structuredContent"]["workspace_id"]
        .as_str()
        .unwrap();
    std::fs::write(config, "max_concurrency = 3").unwrap();
    let info = call(3, "runvil_get_workspace", json!({"workspace_id":id})).await;
    assert_eq!(info["result"]["structuredContent"]["max_concurrency"], 20);
    let snapshot = call(
        4,
        "runvil_run",
        json!({"workspace_id":id,"prompt":"main.md","offline":true}),
    )
    .await;
    assert_eq!(snapshot["result"]["structuredContent"]["output"], "12");
    let fresh = call(
        5,
        "runvil_run",
        json!({"workspace":dir.path(),"prompt":"main.md","offline":true}),
    )
    .await;
    assert_eq!(fresh["result"]["structuredContent"]["output"], "3");
    handle.shutdown().await;
}

#[tokio::test]
async fn documented_workspace_is_transferable_immutable_and_optional() {
    let handle = start_server(ServeOptions {
        port: 0,
        no_keyring: true,
        publish_daemon_file: false,
        ..Default::default()
    })
    .await
    .unwrap();
    let client = loopback_client();
    let (sid, _) = init_session(&client, &handle).await;
    let peer = loopback_client();
    let (other, _) = init_session(&peer, &handle).await;
    let transfer = |id, name, args| call_tool(&peer, &handle, &other, id, name, args);
    let call = |id, name, args| call_tool(&client, &handle, &sid, id, name, args);
    let index = call(2, "runvil_doc", json!({})).await;
    assert!(index.to_string().contains("`agent`"));
    let topic = call(3, "runvil_doc", json!({"topics":["workspaces"]})).await;
    let docs = topic["result"]["structuredContent"]["markdown"]
        .as_str()
        .unwrap()
        .replace("\r\n", "\n");
    assert!(docs.contains("runvil_get_workspace"));
    let dir = TempDir::new().unwrap();
    for (name, block) in ["main.md", "hello.md"]
        .into_iter()
        .zip(docs.split("````markdown\n").skip(1))
    {
        std::fs::write(dir.path().join(name), block.split_once("````").unwrap().0).unwrap();
    }
    let once = call(
        4,
        "runvil_run",
        json!({"workspace":dir.path(),"prompt":"main.md","offline":true}),
    )
    .await;
    assert_eq!(
        once["result"]["structuredContent"]["output"], "hello",
        "{once}"
    );
    let opened = call(5, "runvil_open", json!({"directory":dir.path()})).await;
    let snapshot = &opened["result"]["structuredContent"];
    assert_eq!(snapshot["prompts"], json!(["hello.md", "main.md"]));
    let id = snapshot["workspace_id"].as_str().unwrap();
    let key = json!({"workspace_id":id});
    let info = call(6, "runvil_get_workspace", key.clone()).await;
    let properties = &info["result"]["structuredContent"];
    assert_eq!(properties["prompts"], json!(["hello.md", "main.md"]));
    assert!(properties["config"].is_null());
    assert_eq!(properties["workspace_id"], id);
    let foreign = transfer(2, "runvil_get_workspace", key.clone()).await;
    assert_eq!(&foreign["result"]["structuredContent"], properties);
    let args = json!({"workspace_id":id,"prompt":"main.md"});
    let checked = transfer(3, "runvil_check", args).await;
    assert_eq!(checked["result"]["structuredContent"]["ok"], true);
    assert_eq!(
        checked["result"]["structuredContent"]["included_prompts"], 1,
        "{checked}"
    );
    let source = std::fs::read_to_string(dir.path().join("hello.md")).unwrap();
    std::fs::write(dir.path().join("hello.md"), "broken").unwrap();
    let invalid = call(
        7,
        "runvil_run",
        json!({"workspace_id":id,"prompt":"../main.md","offline":true}),
    )
    .await;
    assert_eq!(invalid["result"]["isError"], true);
    let retry_key = "d567374f-b99a-439b-ba77-837ad095f335";
    let journal = dir.path().join("runs.db");
    let args = json!({
        "workspace_id":id,"prompt":"main.md","offline":true,
        "model":"missing/m","roles":{" Default ":{"model":" local/good "}},
        "retry_key":retry_key,"journal":journal,"wait_seconds":0
    });
    let (first, second) = tokio::join!(
        call(8, "runvil_run", args.clone()),
        transfer(4, "runvil_run", args.clone())
    );
    let job_id = first["result"]["structuredContent"]["job_id"]
        .as_str()
        .unwrap();
    assert_eq!(second["result"]["structuredContent"]["job_id"], job_id);
    // Exercise conflicts while the workspace is still valid. A stale
    // snapshot rejection would not establish the retry key was checked.
    let mut changed = args.clone();
    changed["prompt"] = json!("hello.md");
    let conflict = call(9, "runvil_run", changed).await;
    assert_eq!(conflict["result"]["isError"], true);
    assert!(!conflict.to_string().contains(retry_key));
    let closed = transfer(5, "runvil_close", key.clone()).await;
    assert_eq!(closed["result"]["structuredContent"]["closed"], true);
    let stale = call(10, "runvil_get_workspace", key).await;
    assert_eq!(
        stale["result"]["structuredContent"]["diagnostic"]["code"],
        "workspace.unknown"
    );
    // The submitted model still distinguishes retries even when roles.default wins.
    let mut changed = args.clone();
    changed["model"] = json!("missing/other");
    let conflict = call(11, "runvil_run", changed).await;
    assert_eq!(
        conflict["result"]["structuredContent"]["diagnostic"]["code"],
        "job.conflict"
    );
    // Equivalent roles recover the original job even after the snapshot is closed.
    let mut retry = args;
    retry["roles"] = json!({"default":"local/good"});
    retry["wait_seconds"] = json!(10);
    let result = transfer(6, "runvil_run", retry).await;
    assert_eq!(result["result"]["structuredContent"]["job_id"], job_id);
    assert_eq!(
        result["result"]["structuredContent"]["output"], "hello",
        "{result}"
    );
    assert!(!result.to_string().contains(retry_key));
    let list = call(12, "runvil_runs", json!({"journal":journal})).await;
    let runs = list["result"]["structuredContent"]["runs"]
        .as_array()
        .unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(
        runs[0]["run_id"],
        result["result"]["structuredContent"]["run_id"]
    );
    let inline = call(13, "runvil_run", json!({"source":source,"offline":true})).await;
    assert_eq!(
        inline["result"]["structuredContent"]["output"], "hello",
        "{inline}"
    );
    handle.shutdown().await;
}

#[tokio::test]
async fn openapi_endpoint_serves_live_schema_enforces_dns_rebinding_and_matches_health() {
    use std::collections::BTreeSet;

    let handle = start_server(ServeOptions {
        port: 0,
        no_keyring: true,
        publish_daemon_file: false,
        ..ServeOptions::default()
    })
    .await
    .expect("start");
    let client = loopback_client();
    let openapi_url = format!("{}/openapi.json", handle.base_url());

    let resp = client.get(&openapi_url).send().await.expect("GET openapi");
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    assert_eq!(
        resp.headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("application/json")
    );
    let live_doc: Value = resp.json().await.expect("openapi JSON");
    assert_eq!(live_doc, agent_mcp::openapi_document());

    // Live `x-runvil-mcp-tools` must match live MCP `tools/list` field-for-field.
    let mcp_list = modern_rpc(&client, &handle, 1, "tools/list", json!({}), false).await;
    let mcp_tools = mcp_list["tools"].as_array().expect("tools/list array");
    let openapi_tools = live_doc["x-runvil-mcp-tools"]
        .as_array()
        .expect("x-runvil-mcp-tools array");
    assert_eq!(openapi_tools.len(), mcp_tools.len());
    for (openapi_tool, mcp_tool) in openapi_tools.iter().zip(mcp_tools) {
        for field in [
            "name",
            "title",
            "description",
            "inputSchema",
            "outputSchema",
            "annotations",
        ] {
            assert_eq!(
                openapi_tool[field], mcp_tool[field],
                "{}: {field}",
                mcp_tool["name"]
            );
        }
    }

    // Live GET /health must conform to components.schemas.HealthResponse.
    let health: Value = client
        .get(format!("{}/health", handle.base_url()))
        .send()
        .await
        .expect("GET health")
        .json()
        .await
        .expect("health JSON");
    let health_schema = &live_doc["components"]["schemas"]["HealthResponse"];
    let required: BTreeSet<&str> = health_schema["required"]
        .as_array()
        .expect("required array")
        .iter()
        .map(|k| k.as_str().expect("key"))
        .collect();
    let props = health_schema["properties"]
        .as_object()
        .expect("properties object");
    let health_obj = health.as_object().expect("health object");
    let actual_keys: BTreeSet<&str> = health_obj.keys().map(String::as_str).collect();
    let prop_keys: BTreeSet<&str> = props.keys().map(String::as_str).collect();
    assert_eq!(actual_keys, required);
    assert_eq!(actual_keys, prop_keys);
    for (key, prop) in props {
        match prop["type"].as_str().expect("type") {
            "string" => assert!(health_obj[key].is_string(), "{key}"),
            "integer" => assert!(health_obj[key].is_u64(), "{key}"),
            other => panic!("unexpected schema type {other} for {key}"),
        }
    }

    // DNS-rebinding guards must reject non-loopback Origin and Host headers.
    let bad_origin = client
        .get(&openapi_url)
        .header("origin", "https://evil.example.com")
        .send()
        .await
        .expect("bad origin");
    assert_eq!(bad_origin.status(), reqwest::StatusCode::FORBIDDEN);

    let bad_host = client
        .get(&openapi_url)
        .header("host", "evil.example.com:8190")
        .send()
        .await
        .expect("bad host");
    assert_eq!(bad_host.status(), reqwest::StatusCode::FORBIDDEN);

    let post_not_found = client
        .post(&openapi_url)
        .send()
        .await
        .expect("POST openapi");
    assert_eq!(post_not_found.status(), reqwest::StatusCode::NOT_FOUND);

    handle.shutdown().await;
}

#[tokio::test]
async fn workspace_info_reports_custom_roles_and_runvil_run_rejects_unknown_request_roles() {
    let temp = TempDir::new().expect("tempdir");
    let root = temp.path();
    std::fs::write(
        root.join("runvil.toml"),
        "[models]\nwriter = 'unsloth/writer-m'\njudge = 'unsloth/judge-m'\n",
    )
    .expect("manifest");
    std::fs::write(
        root.join("review.md"),
        "---\nrunvil: 0\nname: review\ndescription: Custom roles\n\
         models:\n  writer: {}\n  judge: {}\n---\n\n\
         ## Run\n\n```lua\nreturn 'ok'\n```\n",
    )
    .expect("prompt");

    let creds_dir = temp.path().join("creds");
    let store = agent_auth::CredentialStore::open_vault_only(creds_dir.clone());
    store
        .set_default_model(Some("unsloth/stored-default"))
        .expect("default model");

    let handle = start_server(ServeOptions {
        port: 0,
        no_keyring: false,
        credentials_dir: Some(creds_dir),
        publish_daemon_file: false,
        ..ServeOptions::default()
    })
    .await
    .expect("start daemon");

    let client = loopback_client();
    let (sid, _) = init_session(&client, &handle).await;

    // 1. WorkspaceInfo.models includes custom workspace jobs (`writer`, `judge`) plus effective `default`.
    let opened = call_tool(
        &client,
        &handle,
        &sid,
        1,
        "runvil_open",
        json!({ "directory": root }),
    )
    .await;
    let ws = &opened["result"]["structuredContent"];
    let ws_id = ws["workspace_id"].as_str().expect("workspace_id");
    let fetched = call_tool(
        &client,
        &handle,
        &sid,
        2,
        "runvil_get_workspace",
        json!({ "workspace_id": ws_id }),
    )
    .await;
    let ws_models = &fetched["result"]["structuredContent"]["models"];
    assert_eq!(ws_models["default"], "unsloth/stored-default", "{fetched}");
    assert_eq!(ws_models["writer"], "unsloth/writer-m", "{fetched}");
    assert_eq!(ws_models["judge"], "unsloth/judge-m", "{fetched}");

    // 2. MCP `runvil_run` rejects an undeclared request role name (`reviewer`).
    let rejected = call_tool(
        &client,
        &handle,
        &sid,
        3,
        "runvil_run",
        json!({
            "workspace_id": ws_id,
            "prompt": "review.md",
            "roles": { "reviewer": "unsloth/other" },
            "wait_seconds": 10
        }),
    )
    .await;
    let body = &rejected["result"]["structuredContent"];
    assert_eq!(body["status"], "failed", "{rejected}");
    let err_text = body["error_text"].as_str().unwrap_or("");
    assert!(err_text.contains("reviewer"), "{rejected}");
    assert!(err_text.contains("writer"), "{rejected}");
    assert!(err_text.contains("judge"), "{rejected}");

    handle.shutdown().await;
}

#[tokio::test]
async fn describe_tool_returns_merged_graph_signature_across_header_footer_split_cycles_and_conflicts()
 {
    let temp = TempDir::new().expect("tempdir");
    let ws_dir = temp.path().join("ws");
    std::fs::create_dir_all(&ws_dir).expect("ws dir");

    let main_md = concat!(
        "---\n",
        "name: newsroom\n",
        "description: Multi-file newsroom pipeline\n",
        "annotations:\n",
        "  readOnlyHint: true\n",
        "args:\n",
        "  type: object\n",
        "  properties:\n",
        "    brief:\n",
        "      type: string\n",
        "    limit:\n",
        "      type: integer\n",
        "      default: 5\n",
        "  required:\n",
        "    - brief\n",
        "---\n",
        "\n",
        "## Run\n",
        "\n",
        "```lua\n",
        "return execute(\"branch_a.md\", {})\n",
        "```\n",
        "\n",
        "```yaml\n",
        "runvil: 0\n",
        "uses: [std, custom/future_pack]\n",
        "prompts: [branch_a.md, branch_b.md]\n",
        "models:\n",
        "  writer:\n",
        "    description: Draft the article.\n",
        "    min_context: 16384\n",
        "  editor:\n",
        "    description: Polish headlines.\n",
        "  clerks: { multiple: true, min: 0, max: 8 }\n",
        "  auditors: { multiple: true }\n",
        "  reviewer: {}\n",
        "  artist: { requires: [images, no-text] }\n",
        "  summarizer: { requires: [no-tools] }\n",
        "```\n",
    );
    let branch_a_md = concat!(
        "---\n",
        "name: branch_a\n",
        "description: Primary drafting branch\n",
        "runvil: 0\n",
        "prompts: [shared.md, main.md]\n",
        "models:\n",
        "  writer:\n",
        "    min_context: 65536\n",
        "  clerks: { multiple: true, min: 2, max: 5 }\n",
        "---\n",
        "\n",
        "## Draft\n",
        "\n",
        "```lua\n",
        "return execute(\"shared.md\", {})\n",
        "```\n",
    );
    let untaken_footer_md = concat!(
        "## Audit\n",
        "\n",
        "```lua\n",
        "return execute(\"shared.md\", {})\n",
        "```\n",
        "\n",
        "```yaml\n",
        "name: branch_b\n",
        "description: Untaken fact-check branch\n",
        "runvil: 0\n",
        "prompts: [shared.md]\n",
        "models:\n",
        "  judge:\n",
        "    description: Fact-check claims.\n",
        "    thinking: true\n",
        "    fallback: writer\n",
        "  reviewer: { requires: [vision, no-tools] }\n",
        "```\n",
    );
    let shared_md = concat!(
        "---\n",
        "name: shared\n",
        "description: Shared verification leaf\n",
        "runvil: 0\n",
        "uses: [web]\n",
        "models:\n",
        "  judge:\n",
        "    fallback: writer\n",
        "---\n",
        "\n",
        "## Verify\n",
        "\n",
        "```lua\n",
        "return \"verified\"\n",
        "```\n",
    );
    std::fs::write(ws_dir.join("main.md"), main_md).expect("write main.md");
    std::fs::write(ws_dir.join("branch_a.md"), branch_a_md).expect("write branch_a.md");
    std::fs::write(ws_dir.join("branch_b.md"), untaken_footer_md).expect("write branch_b.md");
    std::fs::write(ws_dir.join("shared.md"), shared_md).expect("write shared.md");

    let handle = start_server(ServeOptions {
        port: 0,
        no_keyring: true,
        credentials_dir: Some(temp.path().join("empty-creds")),
        publish_daemon_file: false,
        ..ServeOptions::default()
    })
    .await
    .expect("start daemon");

    let client = loopback_client();
    let (sid, _) = init_session(&client, &handle).await;

    let opened = call_tool(
        &client,
        &handle,
        &sid,
        1,
        "runvil_open",
        json!({ "directory": ws_dir }),
    )
    .await;
    let ws_id = opened["result"]["structuredContent"]["workspace_id"]
        .as_str()
        .expect("workspace_id");

    let by_ws_id = call_tool(
        &client,
        &handle,
        &sid,
        2,
        "runvil_describe",
        json!({ "workspace_id": ws_id, "prompt": "main.md" }),
    )
    .await;
    assert_ne!(by_ws_id["result"]["isError"], json!(true), "{by_ws_id}");

    let by_ws_dir = call_tool(
        &client,
        &handle,
        &sid,
        3,
        "runvil_describe",
        json!({ "workspace": ws_dir, "prompt": "main.md" }),
    )
    .await;
    assert_ne!(by_ws_dir["result"]["isError"], json!(true), "{by_ws_dir}");

    let sig = &by_ws_id["result"]["structuredContent"];
    assert_eq!(sig, &by_ws_dir["result"]["structuredContent"]);
    assert_eq!(sig["prompt"], "main.md");
    assert_eq!(sig["name"], "newsroom");
    assert_eq!(sig["description"], "Multi-file newsroom pipeline");
    assert_eq!(sig["annotations"], json!({ "readOnlyHint": true }));
    assert_eq!(
        sig["args"],
        json!({
            "additionalProperties": false,
            "properties": {
                "brief": { "type": "string" },
                "limit": { "default": 5, "type": "integer" }
            },
            "required": ["brief"],
            "type": "object"
        })
    );
    assert_eq!(
        sig["packs"],
        json!(["custom/future_pack", "runvil/std", "runvil/web"])
    );
    assert_eq!(
        sig["linked_prompts"],
        json!(["branch_a.md", "branch_b.md", "shared.md"])
    );

    let models = &sig["models"];
    assert_eq!(
        models["reviewer"]["required_capabilities"],
        json!(["text", "tools", "vision"])
    );
    assert_eq!(models["artist"]["required_capabilities"], json!(["images"]));
    assert_eq!(
        models["summarizer"]["required_capabilities"],
        json!(["text"])
    );
    let writer = &models["writer"];
    assert_eq!(writer["multiple"], false);
    assert!(writer.get("min").is_none() && writer.get("max").is_none());
    let clerks = &sig["models"]["clerks"];
    assert_eq!(clerks["multiple"], true);
    assert_eq!(clerks["min"], 2);
    assert_eq!(clerks["max"], 5);
    let auditors = &sig["models"]["auditors"];
    assert_eq!(auditors["multiple"], true);
    assert_eq!(auditors["min"], 1);
    assert!(auditors.get("max").is_none());
    assert_eq!(writer["description"], "Draft the article.");
    assert_eq!(writer["min_context"], 65536);
    assert_eq!(
        writer["locations"],
        json!([
            { "file": "main.md", "line": 29 },
            { "file": "branch_a.md", "line": 7 }
        ])
    );

    let judge = &sig["models"]["judge"];
    assert_eq!(judge["multiple"], false);
    assert_eq!(judge["description"], "Fact-check claims.");
    assert_eq!(judge["thinking"], true);
    assert_eq!(judge["fallback"], "writer");
    assert_eq!(
        judge["locations"],
        json!([
            { "file": "branch_b.md", "line": 13 },
            { "file": "shared.md", "line": 7 }
        ])
    );

    let editor = &sig["models"]["editor"];
    assert_eq!(editor["multiple"], false);
    assert_eq!(editor["description"], "Polish headlines.");
    assert_eq!(
        editor["locations"],
        json!([{ "file": "main.md", "line": 32 }])
    );

    let inline_md = concat!(
        "---\n",
        "name: inline_probe\n",
        "description: Inline source probe without installed packs\n",
        "annotations:\n",
        "  readOnlyHint: true\n",
        "---\n",
        "\n",
        "## Only\n",
        "\n",
        "```lua\n",
        "return \"ok\"\n",
        "```\n",
        "\n",
        "```yaml\n",
        "runvil: 0\n",
        "uses: [nonexistent_vendor/future_pack]\n",
        "models:\n",
        "  writer:\n",
        "    description: Draft inline.\n",
        "    min_context: 8192\n",
        "```\n",
    );
    let by_source = call_tool(
        &client,
        &handle,
        &sid,
        4,
        "runvil_describe",
        json!({ "source": inline_md }),
    )
    .await;
    assert_ne!(by_source["result"]["isError"], json!(true), "{by_source}");
    let inline_sig = &by_source["result"]["structuredContent"];
    assert_eq!(inline_sig["prompt"], "inline.md");
    assert_eq!(inline_sig["name"], "inline_probe");
    assert_eq!(
        inline_sig["packs"],
        json!(["nonexistent_vendor/future_pack"])
    );
    assert_eq!(inline_sig["linked_prompts"], json!([]));
    assert_eq!(inline_sig["models"]["writer"]["min_context"], 8192);

    let conflict_dir = temp.path().join("conflict-ws");
    std::fs::create_dir_all(&conflict_dir).expect("conflict dir");
    std::fs::write(
        conflict_dir.join("root.md"),
        concat!(
            "---\n",
            "name: conflict_root\n",
            "description: Root thinking requirement\n",
            "runvil: 0\n",
            "prompts: [child.md]\n",
            "models:\n",
            "  writer: { thinking: true }\n",
            "---\n\n## Run\n\n```lua\nreturn 'x'\n```\n",
        ),
    )
    .expect("write root.md");
    std::fs::write(
        conflict_dir.join("child.md"),
        concat!(
            "---\n",
            "name: conflict_child\n",
            "description: Child thinking conflict\n",
            "runvil: 0\n",
            "models:\n",
            "  writer: { thinking: false }\n",
            "---\n\n## Sub\n\n```lua\nreturn 'y'\n```\n",
        ),
    )
    .expect("write child.md");

    let conflict = call_tool(
        &client,
        &handle,
        &sid,
        5,
        "runvil_describe",
        json!({ "workspace": conflict_dir, "prompt": "root.md" }),
    )
    .await;
    assert_eq!(conflict["result"]["isError"], json!(true), "{conflict}");
    let err_body = &conflict["result"]["structuredContent"];
    assert_eq!(err_body["exit_code"], 2, "{conflict}");
    assert_eq!(
        err_body["diagnostic"]["code"], "prompt.frontmatter_invalid",
        "{conflict}"
    );
    let err_msg = err_body["diagnostic"]["message"]
        .as_str()
        .expect("diagnostic message");
    assert!(err_msg.contains("root.md:7"), "{err_msg}");
    assert!(err_msg.contains("child.md:6"), "{err_msg}");

    handle.shutdown().await;
}

#[tokio::test]
async fn workspace_and_mcp_role_binding_objects_apply_three_layer_options_and_fork_replay() {
    if std::env::var_os("RUNVIL_TEST_LLM_ORIGIN").is_none() {
        run_isolated_jobs(
            "workspace_and_mcp_role_binding_objects_apply_three_layer_options_and_fork_replay",
            |calls| assert!(calls.is_empty(), "unexpected fallback OpenAI requests"),
        );
        return;
    }

    let recorded: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let recorded_srv = Arc::clone(&recorded);
    let mock = MockHttp::start(move |mut stream| {
        let Some(raw) = read_req(&mut stream) else {
            return;
        };
        let (headers, body) = raw.split_once("\r\n\r\n").expect("HTTP request");
        if headers.starts_with("GET ") {
            let _ = stream.write_all(&http_ok(
                "application/json",
                r#"{"data":[{"id":"writer-m"},{"id":"editor-m"}]}"#,
            ));
            return;
        }
        let req: Value = serde_json::from_str(body).expect("chat JSON");
        let prompt_text = req["messages"][0]["content"]
            .as_str()
            .expect("message text")
            .to_owned();
        recorded_srv.lock().expect("lock recorded").push(req);
        let chunk = json!({
            "id": "chat-1",
            "model": "served-writer-m",
            "choices": [{
                "index": 0,
                "delta": { "content": format!("ans:{prompt_text}") },
                "finish_reason": "stop"
            }]
        });
        let _ = stream.write_all(&http_ok(
            "text/event-stream",
            &format!("data: {chunk}\n\ndata: [DONE]\n\n"),
        ));
    });

    let temp = TempDir::new().expect("tempdir");
    let ws_dir = temp.path().join("ws");
    std::fs::create_dir_all(&ws_dir).expect("ws dir");
    std::fs::write(
        ws_dir.join("runvil.toml"),
        concat!(
            "[models]\n",
            "writer = { model = 'mock-ep/writer-m', temperature = 0, max_tokens = 4096 }\n",
            "editor = 'mock-ep/editor-m'\n",
        ),
    )
    .expect("write runvil.toml");
    std::fs::write(
        ws_dir.join("article.md"),
        concat!(
            "---\n",
            "runvil: 0\n",
            "name: article\n",
            "description: Three-layer options and fork replay\n",
            "models:\n",
            "  writer: {}\n",
            "  editor: {}\n",
            "---\n\n",
            "## Section1\n\n",
            "```lua\n",
            "local w = models.get('writer')\n",
            "assert(w.temperature == 0 and w.max_tokens == 4096, 'unexpected workspace options')\n",
            "local local_cap = models.get(w, { max_tokens = 512 })\n",
            "assert(local_cap.temperature == 0 and local_cap.max_tokens == 512, 'unexpected lua override')\n",
            "var.draft = models.infer(models.get('writer'), 'draft')\n",
            "```\n\n",
            "## Section2\n\n",
            "```lua\n",
            "var.rev = models.infer(models.get('writer'), 'revise')\n",
            "```\n\n",
            "## Section3\n\n",
            "```lua\n",
            "local w = models.get('writer')\n",
            "assert(w.temperature == 0.5 and w.max_tokens == 2048, 'unexpected replay options')\n",
            "local sum = models.infer(w, 'summary')\n",
            "return var.draft .. '|' .. var.rev .. '|' .. sum\n",
            "```\n",
        ),
    )
    .expect("write article.md");

    let creds_dir = temp.path().join("creds");
    let store = agent_auth::CredentialStore::open_vault_only(creds_dir.clone());
    store
        .upsert_custom_endpoint(
            "mock-ep",
            "Mock Ep",
            &format!("http://{}/v1", mock.addr),
            agent_auth::Dialect::OpenAi,
            Some(ORIGINAL_KEY),
        )
        .expect("register mock-ep");

    let handle = start_server(ServeOptions {
        port: 0,
        no_keyring: false,
        credentials_dir: Some(creds_dir),
        publish_daemon_file: false,
        ..ServeOptions::default()
    })
    .await
    .expect("start daemon");

    let client = loopback_client();
    let (sid, _) = init_session(&client, &handle).await;

    let opened = call_tool(
        &client,
        &handle,
        &sid,
        1,
        "runvil_open",
        json!({ "directory": ws_dir }),
    )
    .await;
    let ws_id = opened["result"]["structuredContent"]["workspace_id"]
        .as_str()
        .expect("workspace_id");

    let fetched = call_tool(
        &client,
        &handle,
        &sid,
        2,
        "runvil_get_workspace",
        json!({ "workspace_id": ws_id }),
    )
    .await;
    let ws_models = &fetched["result"]["structuredContent"]["models"];
    assert_eq!(
        ws_models["writer"],
        json!({
            "model": "mock-ep/writer-m",
            "temperature": 0.0,
            "max_tokens": 4096
        }),
        "{fetched}"
    );
    assert_eq!(ws_models["editor"], json!("mock-ep/editor-m"), "{fetched}");

    let journal_path = temp.path().join("runs.db");
    let first = call_tool(
        &client,
        &handle,
        &sid,
        3,
        "runvil_run",
        json!({
            "workspace_id": ws_id,
            "prompt": "article.md",
            "journal": journal_path,
            "stop_after": "Section1",
            "wait_seconds": 15
        }),
    )
    .await;
    let first_body = &first["result"]["structuredContent"];
    assert_eq!(first_body["status"], "paused", "{first}");
    assert_eq!(first_body["section"], "Section1", "{first}");
    let parent_run_id = first_body["run_id"].as_u64().expect("parent run_id");
    {
        let bodies = recorded.lock().expect("lock recorded");
        assert_eq!(bodies.len(), 1, "{bodies:?}");
        assert_eq!(bodies[0]["model"], "writer-m");
        assert_eq!(bodies[0]["messages"][0]["content"], "draft");
        assert_eq!(bodies[0]["temperature"], json!(0.0));
        assert_eq!(bodies[0]["max_tokens"], json!(4096));
    }

    let replayed = call_tool(
        &client,
        &handle,
        &sid,
        4,
        "runvil_replay",
        json!({
            "workspace_id": ws_id,
            "run_id": parent_run_id,
            "journal": journal_path,
            "roles": {
                "writer": {
                    "model": "mock-ep/writer-m",
                    "temperature": 0.5,
                    "max_tokens": 2048
                }
            },
            "wait_seconds": 15
        }),
    )
    .await;
    let replay_body = &replayed["result"]["structuredContent"];
    assert_eq!(replay_body["status"], "completed", "{replayed}");
    assert_eq!(replay_body["run_id"], parent_run_id + 1, "{replayed}");
    assert_eq!(
        replay_body["output"], "ans:draft|ans:revise|ans:summary",
        "{replayed}"
    );
    {
        let bodies = recorded.lock().expect("lock recorded");
        assert_eq!(bodies.len(), 3, "{bodies:?}");
        for (idx, expected_msg) in [(1, "revise"), (2, "summary")] {
            assert_eq!(bodies[idx]["model"], "writer-m");
            assert_eq!(bodies[idx]["messages"][0]["content"], expected_msg);
            assert_eq!(bodies[idx]["temperature"], json!(0.5));
            assert_eq!(bodies[idx]["max_tokens"], json!(2048));
        }
    }

    handle.shutdown().await;
    mock.stop();
}

#[tokio::test]
async fn reload_endpoint_updates_mcp_models_and_live_runs_without_restart() {
    let temp = tempfile::tempdir().expect("tempdir");
    let creds_dir = temp.path().join("creds");

    let mock = MockHttp::start(|mut stream| {
        let Some(raw) = read_req(&mut stream) else {
            return;
        };
        let (headers, _) = raw.split_once("\r\n\r\n").expect("HTTP request");
        if headers.starts_with("POST /v1/chat/completions ") {
            let chunk = json!({
                "id": "chat-reloaded",
                "model": "ornith",
                "choices": [{
                    "index": 0,
                    "delta": { "content": "reloaded-ok" },
                    "finish_reason": "stop"
                }]
            });
            let _ = stream.write_all(&http_ok(
                "text/event-stream",
                &format!("data: {chunk}\n\ndata: [DONE]\n\n"),
            ));
            return;
        }
        let body = r#"{"detail":"API endpoint not found"}"#;
        let resp = format!(
            "HTTP/1.1 404 Not Found\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(resp.as_bytes());
    });

    let store = agent_auth::CredentialStore::open_vault_only(creds_dir.clone());
    store
        .set_base_url("unsloth", Some(&format!("http://{}", mock.addr)))
        .expect("set initial unsloth url");
    store
        .set_default_model(Some("unsloth/initial"))
        .expect("set initial default");

    let handle = start_server(ServeOptions {
        port: 0,
        no_keyring: false,
        credentials_dir: Some(creds_dir),
        publish_daemon_file: false,
        ..ServeOptions::default()
    })
    .await
    .expect("start daemon");

    let client = loopback_client();
    let (sid, _) = init_session(&client, &handle).await;

    let before = call_tool(
        &client,
        &handle,
        &sid,
        1,
        "runvil_models",
        json!({ "discover": false }),
    )
    .await;
    assert_eq!(
        before["result"]["structuredContent"]["roles"]["default"],
        json!("unsloth/initial"),
        "{before}"
    );

    // Update both the base URL (adding /v1) and default model while the daemon stays running.
    store
        .set_base_url("unsloth", Some(&format!("http://{}/v1", mock.addr)))
        .expect("update unsloth url");
    store
        .set_default_model(Some("unsloth/ornith"))
        .expect("update default");

    let reload_url = format!("{}{}", handle.base_url(), agent_service::ROUTE_RELOAD);
    let unauth = client
        .post(&reload_url)
        .send()
        .await
        .expect("unauth reload");
    assert_eq!(unauth.status(), reqwest::StatusCode::UNAUTHORIZED);

    let reloaded = client
        .post(&reload_url)
        .bearer_auth(handle.daemon_token())
        .send()
        .await
        .expect("auth reload");
    assert_eq!(reloaded.status(), reqwest::StatusCode::OK);
    let reload_body: Value = reloaded.json().await.expect("reload json");
    assert_eq!(reload_body, json!({ "status": "reloaded" }));

    let after = call_tool(
        &client,
        &handle,
        &sid,
        2,
        "runvil_models",
        json!({ "discover": false }),
    )
    .await;
    assert_eq!(
        after["result"]["structuredContent"]["roles"]["default"],
        json!("unsloth/ornith"),
        "{after}"
    );

    let run = call_tool(
        &client,
        &handle,
        &sid,
        3,
        "runvil_run",
        json!({
            "source": "---\nname: ping\ndescription: Ping\nrunvil: 0\n---\n\n## Ping\n\nSay ok.\n\n```lua\nreturn models.infer(prose)\n```\n",
            "wait_seconds": 15
        }),
    )
    .await;
    assert_eq!(
        run["result"]["structuredContent"]["status"],
        json!("completed"),
        "{run}"
    );
    assert_eq!(
        run["result"]["structuredContent"]["output"],
        json!("reloaded-ok"),
        "{run}"
    );

    handle.shutdown().await;
    mock.stop();
}
