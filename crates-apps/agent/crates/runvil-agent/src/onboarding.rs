//! Read-only live environment probe and onboarding card rendered for bare `runvil`.

use std::fmt::Write as _;
use std::path::Path;
use std::time::Duration;

use agent_service::{DEFAULT_PORT, DaemonInfo, HealthSnapshot};
use serde_json::Value;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpStream;

const OPENAPI_PROBE_TIMEOUT: Duration = Duration::from_millis(250);
const MAX_HEADER_BYTES: usize = 32 * 1024;
const MAX_OPENAPI_BYTES: usize = 2 * 1024 * 1024;
const READ_CHUNK_BYTES: usize = 4096;

const STDIO_MCP_SNIPPET: &str = r#"{"mcpServers":{"runvil":{"command":"runvil","args":["mcp"]}}}"#;

#[derive(Debug, Clone, PartialEq, Eq)]
struct MountedCatalog {
    slug: String,
    path: String,
    tools: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct LiveDaemonView {
    port: u16,
    pid: u32,
    version: String,
    active_jobs: u64,
    uptime_secs: u64,
    catalogs: Vec<MountedCatalog>,
}

impl LiveDaemonView {
    // Deliberately excludes `info.token` so rendering can never leak the
    // daemon bearer secret.
    fn from_daemon(
        info: &DaemonInfo,
        health: &HealthSnapshot,
        catalogs: Vec<MountedCatalog>,
    ) -> Self {
        let version = if health.version.is_empty() {
            info.version.clone()
        } else {
            health.version.clone()
        };
        Self {
            port: info.port,
            pid: info.pid,
            version,
            active_jobs: health.active_jobs,
            uptime_secs: health.uptime_secs,
            catalogs,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum DaemonState {
    Running(LiveDaemonView),
    Stopped,
    ProbeFailed(String),
}

pub(crate) async fn render_live() -> String {
    let dir = agent_service::run_dir();
    let state = probe_daemon(&dir).await;
    render_onboarding(agent_host::DISPLAY_VERSION, &state)
}

async fn probe_daemon(dir: &Path) -> DaemonState {
    match agent_service::read_live_daemon(dir).await {
        Ok(Some((info, health))) => {
            let catalogs = probe_public_catalogs(info.port).await;
            DaemonState::Running(LiveDaemonView::from_daemon(&info, &health, catalogs))
        }
        Ok(None) => DaemonState::Stopped,
        Err(err) => DaemonState::ProbeFailed(err.to_string()),
    }
}

async fn probe_public_catalogs(port: u16) -> Vec<MountedCatalog> {
    let Ok(Some(body)) =
        tokio::time::timeout(OPENAPI_PROBE_TIMEOUT, fetch_openapi_body(port)).await
    else {
        return Vec::new();
    };
    let Ok(doc) = serde_json::from_slice::<Value>(&body) else {
        return Vec::new();
    };
    parse_public_catalogs(&doc)
}

fn parse_public_catalogs(doc: &Value) -> Vec<MountedCatalog> {
    let Some(map) = doc.get("x-runvil-mcp-catalogs").and_then(Value::as_object) else {
        return Vec::new();
    };
    let mut catalogs = Vec::with_capacity(map.len());
    for (slug, entry) in map {
        if entry.get("authenticated").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        let path = entry
            .get("path")
            .and_then(Value::as_str)
            .filter(|p| p.starts_with('/'))
            .map_or_else(|| format!("/mcp/{slug}"), ToOwned::to_owned);
        let tools = entry
            .get("tools")
            .and_then(Value::as_array)
            .map_or_default(|items| {
                items
                    .iter()
                    .filter_map(|tool| tool.get("name").and_then(Value::as_str))
                    .map(ToOwned::to_owned)
                    .collect()
            });
        catalogs.push(MountedCatalog {
            slug: slug.clone(),
            path,
            tools,
        });
    }
    catalogs.sort_by(|a, b| a.slug.cmp(&b.slug));
    catalogs
}

async fn fetch_openapi_body(port: u16) -> Option<Vec<u8>> {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await.ok()?;
    let _ = stream.set_nodelay(true);
    let request = format!(
        "GET /openapi.json HTTP/1.1\r\n\
         Host: 127.0.0.1:{port}\r\n\
         Accept: application/json\r\n\
         Connection: close\r\n\
         \r\n"
    );
    stream.write_all(request.as_bytes()).await.ok()?;
    stream.flush().await.ok()?;
    read_http_200_body(&mut stream).await
}

struct ResponseHead {
    status: u16,
    content_length: Option<usize>,
    chunked: bool,
}

async fn read_http_200_body(stream: &mut TcpStream) -> Option<Vec<u8>> {
    let mut buf = Vec::with_capacity(4096);
    let mut scratch = [0_u8; READ_CHUNK_BYTES];
    let header_end = loop {
        if let Some(pos) = find_crlf_crlf(&buf) {
            break pos;
        }
        if buf.len() >= MAX_HEADER_BYTES {
            return None;
        }
        let read = stream.read(&mut scratch).await.ok()?;
        if read == 0 {
            return None;
        }
        buf.extend_from_slice(&scratch[..read]);
    };

    let head = parse_response_head(&buf[..header_end])?;
    if head.status != 200 {
        return None;
    }
    let mut body = buf.split_off(header_end + 4);

    if head.chunked {
        return read_chunked_body(stream, body).await;
    }
    if let Some(expected) = head.content_length {
        if expected > MAX_OPENAPI_BYTES {
            return None;
        }
        while body.len() < expected {
            let read = stream.read(&mut scratch).await.ok()?;
            if read == 0 {
                return None;
            }
            body.extend_from_slice(&scratch[..read]);
        }
        body.truncate(expected);
        return Some(body);
    }

    loop {
        if body.len() > MAX_OPENAPI_BYTES {
            return None;
        }
        let read = stream.read(&mut scratch).await.ok()?;
        if read == 0 {
            break;
        }
        body.extend_from_slice(&scratch[..read]);
    }
    Some(body)
}

fn parse_response_head(raw: &[u8]) -> Option<ResponseHead> {
    let text = std::str::from_utf8(raw).ok()?;
    let mut lines = text.split("\r\n");
    let status_line = lines.next()?;
    let mut parts = status_line.split_ascii_whitespace();
    if !parts.next()?.starts_with("HTTP/1.") {
        return None;
    }
    let status: u16 = parts.next()?.parse().ok()?;

    let mut content_length = None;
    let mut chunked = false;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let trimmed = value.trim();
        if name.eq_ignore_ascii_case("content-length") {
            let parsed: usize = trimmed.parse().ok()?;
            if content_length.is_some_and(|prev| prev != parsed) {
                return None;
            }
            content_length = Some(parsed);
        } else if name.eq_ignore_ascii_case("transfer-encoding")
            && trimmed
                .split(',')
                .any(|token| token.trim().eq_ignore_ascii_case("chunked"))
        {
            chunked = true;
        }
    }

    Some(ResponseHead {
        status,
        content_length,
        chunked,
    })
}

async fn read_chunked_body(stream: &mut TcpStream, mut raw: Vec<u8>) -> Option<Vec<u8>> {
    let mut decoded = Vec::new();
    let mut cursor = 0_usize;
    let mut scratch = [0_u8; READ_CHUNK_BYTES];

    loop {
        let line_end = loop {
            if let Some(rel) = find_crlf(&raw[cursor..]) {
                break cursor + rel;
            }
            if raw.len() > MAX_OPENAPI_BYTES {
                return None;
            }
            let read = stream.read(&mut scratch).await.ok()?;
            if read == 0 {
                return None;
            }
            raw.extend_from_slice(&scratch[..read]);
        };

        let size_line = std::str::from_utf8(&raw[cursor..line_end]).ok()?;
        let size_hex = size_line.split(';').next().unwrap_or("").trim();
        let chunk_len = usize::from_str_radix(size_hex, 16).ok()?;
        cursor = line_end + 2;

        if chunk_len == 0 {
            return Some(decoded);
        }
        if decoded.len().saturating_add(chunk_len) > MAX_OPENAPI_BYTES {
            return None;
        }

        let needed = cursor.checked_add(chunk_len)?.checked_add(2)?;
        while raw.len() < needed {
            if raw.len() > MAX_OPENAPI_BYTES {
                return None;
            }
            let read = stream.read(&mut scratch).await.ok()?;
            if read == 0 {
                return None;
            }
            raw.extend_from_slice(&scratch[..read]);
        }
        if &raw[cursor + chunk_len..cursor + chunk_len + 2] != b"\r\n" {
            return None;
        }
        decoded.extend_from_slice(&raw[cursor..cursor + chunk_len]);
        cursor += chunk_len + 2;
    }
}

fn find_crlf_crlf(bytes: &[u8]) -> Option<usize> {
    bytes.windows(4).position(|window| window == b"\r\n\r\n")
}

fn find_crlf(bytes: &[u8]) -> Option<usize> {
    bytes.windows(2).position(|window| window == b"\r\n")
}

fn render_onboarding(display_version: &str, state: &DaemonState) -> String {
    let mut out = String::with_capacity(1200);
    let _ = writeln!(out, "# Runvil {display_version}\n");
    let _ = writeln!(out, "## Daemon status\n");

    match state {
        DaemonState::Running(daemon) => render_running_section(&mut out, daemon),
        DaemonState::Stopped => {
            let _ = writeln!(out, "No local `runvil serve` daemon is running.\n");
            render_setup_section(&mut out);
        }
        DaemonState::ProbeFailed(reason) => {
            let _ = writeln!(
                out,
                "Could not confirm local `runvil serve` status ({reason}). Run `runvil service status` to inspect.\n"
            );
            render_setup_section(&mut out);
        }
    }

    render_cli_and_docs_section(&mut out);
    out
}

fn render_running_section(out: &mut String, daemon: &LiveDaemonView) {
    let port = daemon.port;
    let _ = writeln!(
        out,
        "Running at `http://127.0.0.1:{port}` (pid {}, version {}, active_jobs {}, uptime {}s).\n",
        daemon.pid, daemon.version, daemon.active_jobs, daemon.uptime_secs
    );
    let _ = writeln!(out, "### Connect over MCP\n");
    let _ = writeln!(out, "Streamable HTTP:\n");
    let _ = writeln!(
        out,
        "```json\n{{\"mcpServers\":{{\"runvil\":{{\"url\":\"http://127.0.0.1:{port}/mcp\"}}}}}}\n```\n"
    );
    let _ = writeln!(out, "Stdio bridge (auto-discovers this daemon):\n");
    let _ = writeln!(out, "```json\n{STDIO_MCP_SNIPPET}\n```\n");

    if !daemon.catalogs.is_empty() {
        let _ = writeln!(out, "### Mounted prompt catalogs\n");
        for catalog in &daemon.catalogs {
            if catalog.tools.is_empty() {
                let _ = writeln!(
                    out,
                    "- `http://127.0.0.1:{port}{}` (no published tools)",
                    catalog.path
                );
            } else {
                let tools = catalog
                    .tools
                    .iter()
                    .map(|name| format!("`{name}`"))
                    .collect::<Vec<_>>()
                    .join(", ");
                let _ = writeln!(
                    out,
                    "- `http://127.0.0.1:{port}{}` - tools: {tools}",
                    catalog.path
                );
            }
        }
        out.push('\n');
    }

    let _ = writeln!(out, "### Loopback HTTP gateway\n");
    let _ = writeln!(out, "- Schema: `GET http://127.0.0.1:{port}/openapi.json`");
    let _ = writeln!(
        out,
        "- Authenticated routes (`Authorization: Bearer <token>` from `~/.runvil/run/daemon.json` or `RUNVIL_RUN_DIR`): `GET /v1/models`, `POST /runvil/v1/infer`, `POST /runvil/v1/search`, `POST /runvil/v1/shutdown`\n"
    );
}

fn render_setup_section(out: &mut String) {
    let _ = writeln!(out, "### Connect over MCP\n");
    let _ = writeln!(
        out,
        "Fastest setup (on-demand stdio bridge, auto-starts `runvil serve` automatically):\n"
    );
    let _ = writeln!(out, "```json\n{STDIO_MCP_SNIPPET}\n```\n");
    let _ = writeln!(
        out,
        "Always-on loopback daemon (HTTP MCP + shared gateway on `127.0.0.1:{DEFAULT_PORT}`):\n"
    );
    let _ = writeln!(out, "- Background start: `runvil service start`");
    let _ = writeln!(out, "- Install login service: `runvil service install`");
    let _ = writeln!(out, "- Foreground: `runvil serve`\n");
    let _ = writeln!(out, "Mount a prompt directory directly as MCP tools:\n");
    let _ = writeln!(out, "- Over stdio: `runvil mcp --workspace <DIR>`");
    let _ = writeln!(
        out,
        "- On the daemon: `runvil serve --catalog <slug>=<DIR>`\n"
    );
    let _ = writeln!(out, "### Provider credentials\n");
    let _ = writeln!(
        out,
        "- Inspect or configure keys: `runvil auth status`, `runvil login`, `runvil auth set <provider>`\n"
    );
}

fn render_cli_and_docs_section(out: &mut String) {
    let _ = writeln!(out, "## CLI and docs\n");
    let _ = writeln!(
        out,
        "- Run or check prompts: `runvil <file.md>`, `runvil --source \"<markdown>\"`, `runvil -`, `runvil --check <file.md>`"
    );
    let _ = writeln!(
        out,
        "- Headless coding turns: `runvil exec \"<task>\"`, `runvil exec resume --last \"<follow-up>\"` (delegates to `rv-assistant exec`)"
    );
    let _ = writeln!(
        out,
        "- Docs and schemas: `runvil --help-model` (worked prompt example + topic index), `runvil doc <topic>`, `runvil schema` (OpenAPI 3.1 + MCP tool schemas), `runvil --help` (all CLI flags)"
    );
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use tokio::net::TcpListener;

    use super::*;

    fn sample_daemon_info(port: u16, token: &str) -> DaemonInfo {
        DaemonInfo {
            process_start_time: DaemonInfo::current_start_time(),
            port,
            pid: 4242,
            token: token.to_owned(),
            version: String::from("0.3.0"),
            build_id: String::from("0.3.0-100-1700000000"),
            started_at: String::from("2026-12-31T00:00:00Z"),
        }
    }

    fn sample_health() -> HealthSnapshot {
        HealthSnapshot {
            status: String::from("ok"),
            version: String::from("0.3.0"),
            build_id: String::from("0.3.0-100-1700000000"),
            pid: 4242,
            active_jobs: 2,
            uptime_secs: 95,
        }
    }

    #[test]
    fn renders_stopped_daemon_onboarding_card() {
        let rendered = render_onboarding("0.3.0 (test)", &DaemonState::Stopped);
        for needle in [
            "# Runvil 0.3.0 (test)",
            "No local `runvil serve` daemon is running.",
            STDIO_MCP_SNIPPET,
            "127.0.0.1:8190",
            "runvil service start",
            "runvil service install",
            "runvil serve",
            "runvil mcp --workspace <DIR>",
            "runvil serve --catalog <slug>=<DIR>",
            "runvil auth status",
            "runvil login",
            "runvil auth set <provider>",
            "runvil <file.md>",
            "runvil --source \"<markdown>\"",
            "runvil -",
            "runvil --check <file.md>",
            "runvil exec \"<task>\"",
            "runvil --help-model",
            "runvil doc <topic>",
            "runvil schema",
            "runvil --help",
        ] {
            assert!(rendered.contains(needle), "missing `{needle}`:\n{rendered}");
        }
    }

    #[test]
    fn renders_probe_failure_gracefully_with_setup_instructions() {
        let rendered = render_onboarding(
            "0.3.0 (test)",
            &DaemonState::ProbeFailed(String::from("GET /health timed out")),
        );
        assert!(rendered.contains("GET /health timed out"), "{rendered}");
        assert!(rendered.contains("runvil service status"), "{rendered}");
        assert!(rendered.contains(STDIO_MCP_SNIPPET), "{rendered}");
        assert!(rendered.contains("runvil --help-model"), "{rendered}");
    }

    #[test]
    fn renders_running_daemon_without_catalogs_and_never_leaks_token() {
        let secret = "super-secret-daemon-bearer-token-98765";
        let info = sample_daemon_info(8242, secret);
        let health = sample_health();
        let view = LiveDaemonView::from_daemon(&info, &health, Vec::new());
        let rendered = render_onboarding("0.3.0 (test)", &DaemonState::Running(view));

        for needle in [
            "# Runvil 0.3.0 (test)",
            "http://127.0.0.1:8242",
            "pid 4242",
            "version 0.3.0",
            "active_jobs 2",
            "uptime 95s",
            r#"{"mcpServers":{"runvil":{"url":"http://127.0.0.1:8242/mcp"}}}"#,
            STDIO_MCP_SNIPPET,
            "GET http://127.0.0.1:8242/openapi.json",
            "GET /v1/models",
            "POST /runvil/v1/infer",
            "POST /runvil/v1/search",
            "POST /runvil/v1/shutdown",
            "daemon.json",
            "RUNVIL_RUN_DIR",
            "runvil --help-model",
        ] {
            assert!(rendered.contains(needle), "missing `{needle}`:\n{rendered}");
        }
        assert!(
            !rendered.contains("### Mounted prompt catalogs"),
            "{rendered}"
        );
        assert!(
            !rendered.contains(secret),
            "bearer token leaked:\n{rendered}"
        );
    }

    #[test]
    fn renders_running_daemon_with_public_catalogs_and_excludes_authenticated_and_token() {
        let doc = json!({
            "openapi": "3.1.0",
            "x-runvil-mcp-catalogs": {
                "demo": {
                    "path": "/mcp/demo",
                    "authenticated": false,
                    "tools": [
                        { "name": "check_overloads" },
                        { "name": "lint_wording" }
                    ]
                },
                "private_audit": {
                    "path": "/mcp/private_audit",
                    "authenticated": true,
                    "tools": [
                        { "name": "secret_tool" }
                    ]
                }
            }
        });
        let catalogs = parse_public_catalogs(&doc);
        assert_eq!(catalogs.len(), 1);
        assert_eq!(catalogs[0].slug, "demo");
        assert_eq!(catalogs[0].path, "/mcp/demo");
        assert_eq!(
            catalogs[0].tools,
            vec![
                String::from("check_overloads"),
                String::from("lint_wording")
            ]
        );

        let secret = "another-bearer-token-never-print";
        let info = sample_daemon_info(8345, secret);
        let health = sample_health();
        let view = LiveDaemonView::from_daemon(&info, &health, catalogs);
        let rendered = render_onboarding("0.3.0 (test)", &DaemonState::Running(view));

        assert!(
            rendered.contains("### Mounted prompt catalogs"),
            "{rendered}"
        );
        assert!(
            rendered.contains("http://127.0.0.1:8345/mcp/demo"),
            "{rendered}"
        );
        assert!(rendered.contains("`check_overloads`"), "{rendered}");
        assert!(rendered.contains("`lint_wording`"), "{rendered}");
        assert!(!rendered.contains("private_audit"), "{rendered}");
        assert!(!rendered.contains("secret_tool"), "{rendered}");
        assert!(
            !rendered.contains(secret),
            "bearer token leaked:\n{rendered}"
        );
    }

    #[tokio::test]
    async fn probe_public_catalogs_handles_content_length_chunked_and_errors() {
        let payload = json!({
            "x-runvil-mcp-catalogs": {
                "demo": {
                    "path": "/mcp/demo",
                    "authenticated": false,
                    "tools": [{ "name": "greet" }]
                }
            }
        })
        .to_string();

        // Content-Length 200.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let body = payload.clone();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut req = [0_u8; 512];
            let _ = sock.read(&mut req).await;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        });
        let catalogs = probe_public_catalogs(port).await;
        server.await.unwrap();
        assert_eq!(catalogs.len(), 1);
        assert_eq!(catalogs[0].slug, "demo");
        assert_eq!(catalogs[0].tools, vec![String::from("greet")]);

        // Chunked 200.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut req = [0_u8; 512];
            let _ = sock.read(&mut req).await;
            let mid = payload.len() / 2;
            let c1 = &payload[..mid];
            let c2 = &payload[mid..];
            let resp = format!(
                "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{c1}\r\n{:x}\r\n{c2}\r\n0\r\n\r\n",
                c1.len(),
                c2.len()
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        });
        let catalogs = probe_public_catalogs(port).await;
        server.await.unwrap();
        assert_eq!(catalogs.len(), 1);
        assert_eq!(catalogs[0].tools, vec![String::from("greet")]);

        // Non-200 degrades cleanly to empty.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut req = [0_u8; 512];
            let _ = sock.read(&mut req).await;
            let _ = sock
                .write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n")
                .await;
        });
        assert!(probe_public_catalogs(port).await.is_empty());
        server.await.unwrap();
    }
}
