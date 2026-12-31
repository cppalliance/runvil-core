//! Shared process runner and loopback `MockHttpServer` fixtures for
//! `runvil` integration tests.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use serde_json::{Value, json};

const HTTP_NOT_FOUND: &[u8] =
    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";

pub(crate) fn bin() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_runvil"));
    // Keep hermetic CLI integration tests from touching a user's live daemon
    // on port 8190; daemon-routing tests explicitly clear `RUNVIL_NO_DAEMON`.
    command.env("RUNVIL_NO_DAEMON", "1");
    command
}

pub(crate) fn isolated_bin(dir: &Path) -> Command {
    let mut command = bin();
    for entry in agent_auth::catalog() {
        command
            .env_remove(&entry.key_env)
            .env_remove(&entry.url_env);
    }
    command
        .env("RUNVIL_CREDENTIALS_DIR", dir)
        .env("RUNVIL_RUN_DIR", dir.join(".isolated-run"))
        .env("NO_PROXY", "*")
        .env_remove("RUNVIL_MODEL")
        .env_remove("RUNVIL_INCLUDE_DIRS")
        .env_remove("RUNVIL_SEARCH_RPS")
        .env_remove("RUNVIL_SERVE_PORT");
    command
}

pub(crate) struct MockHttpServer {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockHttpServer {
    pub(crate) fn start<F>(handler: F) -> Self
    where
        F: Fn(TcpStream) + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            for stream in listener.incoming() {
                if stop_bg.load(Ordering::SeqCst) {
                    break;
                }
                if let Ok(stream) = stream {
                    handler(stream);
                }
            }
        });

        Self {
            addr,
            stop,
            handle: Some(handle),
        }
    }

    pub(crate) fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub(crate) fn stop(self) {
        drop(self);
    }
}

impl Drop for MockHttpServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(self.addr);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

pub(crate) fn http_ok_response(content_type: &str, body: &str) -> Vec<u8> {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len(),
    )
    .into_bytes()
}

pub(crate) fn read_http_request(stream: &mut TcpStream) -> Option<(String, Vec<u8>)> {
    let mut buf = Vec::new();
    let mut chunk = [0_u8; 4096];
    let header_end = loop {
        let count = stream.read(&mut chunk).ok()?;
        if count == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..count]);
        if let Some(pos) = buf.windows(4).position(|window| window == b"\r\n\r\n") {
            break pos + 4;
        }
    };

    let header_str = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let content_length = header_str
        .lines()
        .find_map(|line| {
            let (key, val) = line.split_once(':')?;
            if key.trim().eq_ignore_ascii_case("content-length") {
                val.trim().parse::<usize>().ok()
            } else {
                None
            }
        })
        .unwrap_or(0);

    while buf.len() < header_end + content_length {
        let count = stream.read(&mut chunk).ok()?;
        if count == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..count]);
    }
    let body_end = buf.len().min(header_end + content_length);
    Some((header_str, buf[header_end..body_end].to_vec()))
}

pub(crate) struct MockBraveServer {
    server: MockHttpServer,
    requests: Arc<Mutex<Vec<(String, String)>>>,
}

impl MockBraveServer {
    pub(crate) fn start() -> Self {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&requests);
        let server = MockHttpServer::start(move |mut stream| {
            handle_mock_brave_http(&mut stream, &log);
        });
        Self { server, requests }
    }

    pub(crate) fn base_url(&self) -> String {
        format!("http://{}/res/v1", self.server.addr())
    }

    pub(crate) fn last_request(&self) -> (String, String) {
        self.requests.lock().unwrap().last().unwrap().clone()
    }

    pub(crate) fn search_count(&self) -> usize {
        self.requests.lock().unwrap().len()
    }

    pub(crate) fn stop(self) {
        self.server.stop();
    }
}

fn handle_mock_brave_http(stream: &mut TcpStream, requests: &Mutex<Vec<(String, String)>>) {
    let Some((header_str, _)) = read_http_request(stream) else {
        return;
    };
    let first_line = header_str.lines().next().unwrap_or("");
    let path = first_line
        .split_whitespace()
        .nth(1)
        .unwrap_or("")
        .to_owned();
    let token = header_str
        .lines()
        .find_map(|line| {
            let (key, val) = line.split_once(':')?;
            if key.trim().eq_ignore_ascii_case("x-subscription-token") {
                Some(val.trim().to_owned())
            } else {
                None
            }
        })
        .unwrap_or_default();
    requests.lock().unwrap().push((path, token));

    if first_line.starts_with("GET /res/v1/web/search") {
        let json_body = json!({
            "web": {
                "results": [{
                    "title": "<b>Rust</b> &amp; Lua",
                    "url": "https://docs.example.com/guide?utm_source=ads&fbclid=999&keep=1",
                    "description": "Clean <i>description</i>",
                    "age": "2 days ago",
                    "profile": { "name": "Example Docs" },
                    "extra_snippets": ["Fast <em>embeddable</em> scripting"]
                }]
            }
        })
        .to_string();
        let _ = stream.write_all(&http_ok_response("application/json", &json_body));
        return;
    }

    let _ = stream.write_all(HTTP_NOT_FOUND);
}

pub(crate) struct MockOpenAi {
    server: MockHttpServer,
    chats: Arc<AtomicUsize>,
}

impl MockOpenAi {
    pub(crate) fn start() -> Self {
        let chats = Arc::new(AtomicUsize::new(0));
        let chats_bg = Arc::clone(&chats);
        let server = MockHttpServer::start(move |mut stream| {
            let Some((headers, body)) = read_http_request(&mut stream) else {
                return;
            };
            if !headers.starts_with("POST /private-model-path/v1/chat/completions ") {
                let _ = stream.write_all(HTTP_NOT_FOUND);
                return;
            }
            let call_num = chats_bg.fetch_add(1, Ordering::SeqCst) + 1;
            let request = serde_json::from_slice(&body).unwrap();
            let _ = stream.write_all(&reply_to_chat(&request, call_num));
        });
        Self { server, chats }
    }

    pub(crate) fn origin(&self) -> String {
        format!("http://{}", self.server.addr())
    }

    pub(crate) fn command(&self, dir: &Path) -> Command {
        let mut cmd = isolated_bin(dir);
        cmd.env(
            "OPENAI_BASE_URL",
            format!("{}/private-model-path/v1", self.origin()),
        );
        cmd
    }

    pub(crate) fn chat_count(&self) -> usize {
        self.chats.load(Ordering::SeqCst)
    }

    pub(crate) fn reset_chat_count(&self) {
        self.chats.store(0, Ordering::SeqCst);
    }

    pub(crate) fn stop(self) {
        self.server.stop();
    }
}

fn reply_to_chat(request: &Value, call_num: usize) -> Vec<u8> {
    assert_eq!(request["model"], "mock-model");
    assert_eq!(request["stream"], true);
    let last = request["messages"].as_array().unwrap().last().unwrap();
    let content = last["content"].as_str().unwrap();
    if last["role"] == "user"
        && let Some(query) = content.strip_prefix("need-web-search:")
    {
        assert_eq!(request["tools"][0]["function"]["name"], "web_search");
        let delta = json!({"tool_calls": [{
            "index": 0, "id": "call_ws_1", "type": "function",
            "function": {"name": "web_search", "arguments": json!({"query": query}).to_string()}
        }]});
        return chat_reply(&delta, &Value::Null);
    }
    if last["role"] == "tool" {
        assert_eq!(last["tool_call_id"], "call_ws_1");
        let result: Value = serde_json::from_str(content).unwrap();
        let hit = &result["results"][0];
        let url = hit["url"].as_str().unwrap();
        let title = hit["title"].as_str().unwrap();
        return chat_reply(
            &json!({"content": format!("summary:{url}:{title}")}),
            &usage(120, 30),
        );
    }
    let (text, usage) = build_chat_reply(call_num, content);
    chat_reply(&json!({"content": text}), &usage)
}

pub(crate) fn chat_reply(delta: &Value, usage: &Value) -> Vec<u8> {
    let finish = if delta.get("tool_calls").is_some() {
        "tool_calls"
    } else {
        "stop"
    };
    let chunk = json!({
        "model": "mock-model",
        "choices": [{"index": 0, "delta": delta, "finish_reason": finish}],
        "usage": usage
    });
    let sse = format!("data: {chunk}\n\ndata: [DONE]\n\n");
    http_ok_response("text/event-stream", &sse)
}

pub(crate) fn usage(prompt: u32, completion: u32) -> Value {
    json!({
        "prompt_tokens": prompt, "completion_tokens": completion, "total_tokens": prompt + completion
    })
}

fn build_chat_reply(call_num: usize, last_text: &str) -> (String, Value) {
    if let Some(rest) = last_text.strip_prefix("usage:") {
        let parts = rest.splitn(5, ':').collect::<Vec<_>>();
        if parts.len() == 5 {
            let mut metrics = usage(parts[0].parse().unwrap(), parts[2].parse().unwrap());
            metrics["prompt_tokens_details"] =
                json!({"cached_tokens": parts[1].parse::<u32>().unwrap()});
            metrics["completion_tokens_details"] =
                json!({"reasoning_tokens": parts[3].parse::<u32>().unwrap()});
            let tag = parts[4];
            return (format!("llm-{call_num}:{tag}"), metrics);
        }
    }

    (format!("llm-{call_num}:{last_text}"), usage(100, 20))
}
