//! End-to-end subprocess tests for `runvil mcp` (auto-starting a single
//! detached `runvil serve` daemon, strict LF stdio framing, daemon reuse
//! across bridges) and `runvil service status` / `stop`.

use std::fs;
use std::io::{BufRead as _, BufReader, Write as _};
use std::path::Path;
use std::process::{ChildStdin, ChildStdout, Stdio};

use serde_json::{Value, json};
use tempfile::TempDir;

use crate::common::{
    MockHttpServer, MockOpenAi, bin, http_ok_response, isolated_bin, read_http_request,
};

#[test]
fn mcp_plugin_calls_once_online_and_makes_no_requests_offline() {
    let (tx, requests) = std::sync::mpsc::channel();
    let server = MockHttpServer::start(move |mut stream| {
        let Some((_, body)) = read_http_request(&mut stream) else {
            return;
        };
        let request: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
        tx.send(request.clone()).unwrap();
        let result = match request["method"].as_str() {
            Some("initialize") => json!({
                "protocolVersion":"2025-11-25","capabilities":{"tools":{}},
                "serverInfo":{"name":"fixture","version":"1"}
            }),
            Some("tools/list") => {
                json!({"tools":[{"name":"greet","inputSchema":{"type":"object"}}]})
            }
            Some("tools/call") => json!({"content":[{"type":"text","text":"hello fixture"}]}),
            Some("notifications/initialized") => {
                let _ = stream.write_all(
                    b"HTTP/1.1 202 Accepted\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
                );
                return;
            }
            _ => Value::Null,
        };
        let reply = if result.is_null() {
            json!({"jsonrpc":"2.0","id":request["id"],"error":{"code":-32601,"message":"unsupported"}})
        } else {
            json!({"jsonrpc":"2.0","id":request["id"],"result":result})
        };
        let _ = stream.write_all(&http_ok_response("application/json", &reply.to_string()));
    });
    let temp = TempDir::new().unwrap();
    let config = temp.path().join("mcp.json");
    let url = format!("http://{}/mcp", server.addr());
    fs::write(
        &config,
        json!({"mcpServers":{"demo":{"url":url}}}).to_string(),
    )
    .unwrap();
    fs::write(
        temp.path().join("main.md"),
        "---\nrunvil: 0\nname: test\ndescription: Test MCP\nuses: [mcp]\n---\n\n## Run\n\n```lua\nreturn tools.call('mcp/structured', {server='demo', tool='greet'}).text\n```\n",
    ).unwrap();
    let run = || {
        let mut command = isolated_bin(temp.path());
        command
            .current_dir(temp.path())
            .env("RUNVIL_MCP_CONFIG", &config)
            .env_remove("RUNVIL_JOURNAL")
            .env_remove("RUNVIL_MCP_TASK_DIR")
            .args(["main.md", "--no-keyring"]);
        command
    };
    let offline = run().arg("--offline").output().unwrap();
    assert!(!offline.status.success(), "{offline:?}");
    assert!(
        String::from_utf8_lossy(&offline.stderr).contains("mcp"),
        "{offline:?}"
    );
    assert!(requests.try_recv().is_err());
    let live = run()
        .args(["--model", "openai/mock-model"])
        .env("OPENAI_API_KEY", "fixture")
        .env("OPENAI_BASE_URL", format!("http://{}/v1", server.addr()))
        .output()
        .unwrap();
    assert!(live.status.success(), "{live:?}");
    assert_eq!(
        String::from_utf8(live.stdout).unwrap().trim(),
        "hello fixture"
    );
    server.stop();
    let calls: Vec<_> = requests
        .try_iter()
        .filter(|r| r["method"] == "tools/call")
        .collect();
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert_eq!(calls[0]["params"]["name"], "greet");
}

#[test]
fn stopped_daemon_is_a_runtime_failure_without_a_receipt_lookup_hint() {
    let temp = TempDir::new().unwrap();
    for args in [
        &[
            "daemon",
            "get-job",
            "--retry-key",
            "65876797-3782-4f43-a8a7-9f352e871275",
        ][..],
        &["mcp", "--no-autostart"],
    ] {
        let output = isolated_bin(temp.path())
            .args(args)
            .env("RUNVIL_RUN_DIR", temp.path().join("run"))
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        let message = String::from_utf8_lossy(&output.stderr);
        assert!(message.contains("unavailable"), "{message}");
        assert!(!message.contains("get-job --retry-key"), "{message}");
    }
}

#[test]
fn version_flags_report_the_agent_build() {
    for flag in ["--version", "-V"] {
        let output = bin().arg(flag).output().unwrap();
        assert!(output.status.success());
        let line = String::from_utf8(output.stdout).unwrap();
        assert_eq!(
            line.trim(),
            format!("runvil {}", agent_host::DISPLAY_VERSION)
        );
        assert!(line.starts_with(concat!("runvil ", env!("CARGO_PKG_VERSION"), " (")));
        assert!(line.trim().ends_with(" UTC)"));
        if let Some(commit) = agent_host::BUILD_COMMIT {
            assert!(line.contains(commit), "{line}");
        } else {
            assert_eq!(
                line.trim(),
                format!(
                    "runvil {} ({})",
                    env!("CARGO_PKG_VERSION"),
                    agent_host::BUILT_AT
                )
            );
        }
    }
}

fn read_json_line(reader: &mut BufReader<ChildStdout>) -> Value {
    let mut line = String::new();
    let n = reader.read_line(&mut line).expect("read stdout line");
    assert!(n > 0, "unexpected EOF from `runvil mcp` stdout");
    assert!(
        line.ends_with('\n') && !line.ends_with("\r\n"),
        "expected strict LF-only JSON framing, got {line:?}"
    );
    serde_json::from_str(line.trim_end_matches('\n')).expect("valid JSON-RPC frame")
}

fn exchange(stdin: &mut ChildStdin, stdout: &mut BufReader<ChildStdout>, frame: &Value) -> Value {
    writeln!(stdin, "{frame}").unwrap();
    stdin.flush().unwrap();
    let response = read_json_line(stdout);
    assert_eq!(response["id"], frame["id"], "{response}");
    assert!(response.get("error").is_none(), "{response}");
    response
}

fn initialize(stdin: &mut ChildStdin, stdout: &mut BufReader<ChildStdout>) -> Value {
    let request = json!({
        "jsonrpc":"2.0", "id":1, "method":"initialize", "params":{
            "protocolVersion":"2025-11-25", "capabilities":{},
            "clientInfo":{"name":"stdio-tests","version":"1.0"}
        }
    });
    let response = exchange(stdin, stdout, &request);
    assert_eq!(response["result"]["protocolVersion"], "2025-11-25");
    assert!(response["result"]["capabilities"].get("tasks").is_none());
    let initialized = json!({"jsonrpc":"2.0", "method":"notifications/initialized"});
    writeln!(stdin, "{initialized}").unwrap();
    stdin.flush().unwrap();
    response
}

#[test]
fn model_help_matches_cli_mcp_tool_and_resources() {
    let temp = TempDir::new().unwrap();
    let provider = MockOpenAi::start();
    let mut bridge = provider
        .command(temp.path())
        .args(["mcp", "--port", "0", "--no-keyring", "--idle-timeout", "20"])
        .env("RUNVIL_RUN_DIR", temp.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = bridge.stdin.take().unwrap();
    let mut stdout = BufReader::new(bridge.stdout.take().unwrap());
    initialize(&mut stdin, &mut stdout);
    let mut id = 1;
    let mut request = |method: &str, params: Value| {
        id += 1;
        let frame = json!({"jsonrpc":"2.0", "id":id, "method":method, "params":params});
        exchange(&mut stdin, &mut stdout, &frame)
    };
    // Compare the linked Engine's rendered topic, not a copy of sibling Markdown.
    for topic in [
        "index",
        "agent",
        "reference/models",
        "models",
        "cli",
        "runvil/cli",
        "std/read",
        "model-card",
        "mcp",
        "mcp-server",
        "replay",
        "jobs",
        "all",
    ] {
        let topics = if topic == "index" {
            vec![]
        } else {
            vec![topic]
        };
        let cli = bin().arg("doc").args(&topics).output().unwrap();
        assert!(cli.status.success(), "{cli:?}");
        let markdown = String::from_utf8(cli.stdout).unwrap();
        match topic {
            "index" => {
                for key in ["`reference`", "`agent`", "`plugins`"] {
                    assert!(markdown.contains(key), "missing {key} in the index");
                }
            }
            "agent" => assert!(
                markdown.contains("agent/mcp-server") && markdown.contains("agent/mcp-client")
            ),
            "cli" => assert!(markdown.contains("`runvil doc reference/models`")),
            "reference/models" => assert!(markdown.contains("models.get")),
            "models" => {
                assert!(
                    markdown.contains("runvil_models") && markdown.contains("reference/models")
                );
            }
            "mcp" => assert!(markdown.contains("mcp:tool(")),
            "mcp-server" => {
                assert!(markdown.contains("runvil mcp") && markdown.contains("tasks/get"));
            }
            "jobs" => {
                assert!(markdown.contains("runvil_get_job") && markdown.contains("retry_key"));
            }
            "replay" => assert!(
                markdown.contains("until_record") && markdown.contains("\"step\":\"effect\"")
            ),
            "all" => assert_eq!(markdown.matches("## `reference/models`\n").count(), 1),
            _ => {}
        }
        let tool = request(
            "tools/call",
            json!({"name":"runvil_doc", "arguments":{"topics":topics}}),
        );
        let resource = request(
            "resources/read",
            json!({"uri":format!("runvil://docs/{topic}")}),
        );
        let text = tool["result"]["content"][0]["text"].as_str().unwrap();
        assert_ne!(tool["result"]["isError"], true, "{tool}");
        assert_eq!(tool["result"]["structuredContent"]["markdown"], text);
        assert_eq!(resource["result"]["contents"][0]["text"], text);
        // The CLI terminates stdout with a newline if the renderer omitted it.
        assert_eq!(
            markdown.strip_suffix('\n').unwrap(),
            text.strip_suffix('\n').unwrap_or(text),
            "{topic}"
        );
    }
    assert_help_redirects(&mut request);
    assert_live_model_selection(temp.path(), &mut request);
    assert_eq!(provider.chat_count(), 1);
    drop(stdin);
    assert!(bridge.wait().unwrap().success());
    let stopped = bin()
        .args(["service", "stop", "--json"])
        .env("RUNVIL_RUN_DIR", temp.path())
        .output()
        .unwrap();
    assert!(stopped.status.success());
}

fn assert_help_redirects(request: &mut impl FnMut(&str, Value) -> Value) {
    let replay = request("resources/read", json!({"uri":"runvil://docs/replay"}));
    let expected = &replay["result"]["contents"][0]["text"];
    let aliases = [
        "replay",
        "step",
        "continue",
        "runvil_step",
        "runvil_continue",
        "runvil_replay",
        "until_before",
        "agent/replay",
    ];
    let page = request(
        "tools/call",
        json!({"name":"runvil_doc", "arguments":{"topics":aliases}}),
    );
    assert_eq!(&page["result"]["structuredContent"]["markdown"], expected);
    for alias in aliases {
        let resource = request(
            "resources/read",
            json!({"uri":format!("runvil://docs/{alias}")}),
        );
        assert_eq!(
            &resource["result"]["contents"][0]["text"], expected,
            "{alias}"
        );
    }
    let miss = request(
        "tools/call",
        json!({"name":"runvil_doc","arguments":{"topics":["all","jobs","runvil_inspec"]}}),
    );
    assert_eq!(miss["result"]["isError"], true, "{miss}");
    let link = &miss["result"]["content"][1];
    assert_eq!(link["type"], "resource_link");
    assert_eq!(link["uri"], "runvil://docs/index");
    assert!(
        miss["result"]["structuredContent"]
            .get("markdown")
            .is_none()
    );
    assert!(
        miss["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("runvil_inspect"),
        "{miss}"
    );
}

fn assert_live_model_selection(dir: &Path, request: &mut impl FnMut(&str, Value) -> Value) {
    let prompt = dir.join("live.md");
    fs::write(
        &prompt,
        "---\nname: live\ndescription: Ask a model\nrunvil: 0\n---\n\n## Ask\n\n```lua\nreturn models.infer('hello')\n```\n",
    ).unwrap();
    let mut args = json!({"prompt":prompt, "wait_seconds":10});
    let missing = request("tools/call", json!({"name":"runvil_run", "arguments":args}));
    assert_eq!(missing["result"]["isError"], true, "{missing}");
    assert_eq!(
        missing["result"]["structuredContent"]["diagnostic"]["code"], "model_required",
        "{missing}"
    );

    args["model"] = json!("openai/mock-model");
    let live = request("tools/call", json!({"name":"runvil_run", "arguments":args}));
    assert_eq!(
        live["result"]["structuredContent"]["output"], "llm-1:hello",
        "{live}"
    );
}

#[test]
fn mcp_reports_the_journal_used_for_a_store_dump() {
    check_implicit_recording(false);
}

#[test]
fn mcp_reports_the_journal_configured_on_the_daemon() {
    check_implicit_recording(true);
}

fn check_implicit_recording(from_env: bool) {
    let temp = TempDir::new().unwrap();
    let run_dir = temp.path().join("run");
    let workdir = temp.path().join("work");
    fs::create_dir(&workdir).unwrap();
    fs::write(
        workdir.join("hello.md"),
        "---\nname: hello\ndescription: Hello\nrunvil: 0\n---\n\n## Greet\n\n```lua\nreturn 'hello'\n```\n",
    ).unwrap();
    let mut command = isolated_bin(temp.path());
    command
        .current_dir(temp.path())
        .args(["mcp", "--port", "0", "--no-keyring", "--idle-timeout", "20"])
        .env("RUNVIL_RUN_DIR", &run_dir)
        .env_remove("RUNVIL_JOURNAL")
        .env("OPENAI_API_KEY", "private-test-marker")
        .env("RUNPOD_API_KEY", "extra-test-marker")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped());
    let mut args =
        json!({"workdir": workdir, "prompt": "hello.md", "offline": true, "wait_seconds": 10});
    let expected = if from_env {
        let db = temp.path().join("env.db");
        command.env("RUNVIL_JOURNAL", &db);
        db
    } else {
        args["dump_store"] = json!("dump");
        workdir.join(".runvil").join("journal.db")
    };
    let mut bridge = command.spawn().unwrap();
    let mut stdin = bridge.stdin.take().unwrap();
    let mut stdout = BufReader::new(bridge.stdout.take().unwrap());
    initialize(&mut stdin, &mut stdout);
    let run = json!({"jsonrpc":"2.0", "id":2, "method":"tools/call", "params":{"name":"runvil_run", "arguments":args}});
    let response = exchange(&mut stdin, &mut stdout, &run);
    let payload = &response["result"]["structuredContent"];
    let replay = json!({"jsonrpc":"2.0", "id":3, "method":"tools/call", "params":{
        "name":"runvil_replay", "arguments":{
            "run_id":payload["run_id"], "journal":payload["journal"],
            "workdir":workdir, "offline":true, "wait_seconds":10
        }
    }});
    let replayed = exchange(&mut stdin, &mut stdout, &replay);
    fs::write(workdir.join("extra-test-marker.md"),
        "---\nname: fail\ndescription: Error\nrunvil: 0\n---\n\n## private-test-marker\n\n```lua\nerror(string.rep('x', 10000))\n```\n").unwrap();
    let failure = json!({"jsonrpc":"2.0", "id":4, "method":"tools/call", "params":{
        "name":"runvil_run", "arguments":{"prompt":"extra-test-marker.md","journal":expected,"workdir":workdir,"offline":true,"wait_seconds":10}
    }});
    let failed = exchange(&mut stdin, &mut stdout, &failure);
    drop(stdin);
    let exit = bridge.wait().unwrap();
    let stopped = bin()
        .args(["service", "stop", "--json"])
        .env("RUNVIL_RUN_DIR", &run_dir)
        .output()
        .unwrap();
    assert!(exit.success() && stopped.status.success());
    assert_eq!(payload["status"], "completed", "{response}");
    assert!(payload["job_id"].is_string());
    assert_eq!(payload["run_id"], 1, "{response}");
    assert_eq!(payload["journal"], json!(expected), "{response}");
    assert!(expected.is_file());
    assert!(payload.get("note").is_none(), "{response}");
    let child = &replayed["result"]["structuredContent"];
    assert_eq!(child["status"], "completed", "{replayed}");
    assert_ne!(child["job_id"], payload["job_id"]);
    assert_eq!(child["journal"], json!(expected), "{replayed}");
    assert_eq!(child["run_id"], 2, "{replayed}");
    assert_eq!(child["output"], "hello", "{replayed}");
    assert_eq!(failed["result"]["isError"], true);
    let error = &failed["result"]["structuredContent"];
    assert_eq!(error["status"], "failed", "{failed}");
    assert_eq!(error["run_id"], 3, "{failed}");
    assert!(error["diagnostic"]["code"].is_string());
    assert!(error["next_step"].is_string());
    assert_eq!(error["diagnostic"]["facts"]["run_id"], 3);
    assert_eq!(error["journal"], json!(expected));
    assert!(error["job_id"].is_string());
    assert!(!failed.to_string().contains("private-test-marker"));
    assert!(!failed.to_string().contains("extra-test-marker"));
    let text = failed["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        text.contains("recorded: run 3") && text.contains(&*expected.to_string_lossy()),
        "{text}"
    );
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "end-to-end multi-process bridge + daemon lifecycle scenario"
)]
fn stdio_bridge_autostarts_single_daemon_reuses_it_and_stops_cleanly() {
    let temp = TempDir::new().unwrap();
    let run_dir = temp.path().join("run");
    let prompt = temp.path().join("hello.md");
    fs::write(
        &prompt,
        "---\nname: hello\ndescription: Hello\nrunvil: 0\n---\n\n\
         ## Greet\n\n```lua\nreturn 'MCP_HELLO:' .. tostring(args.text)\n```\n",
    )
    .unwrap();

    let mut bridge1 = bin()
        .args(["mcp", "--port", "0", "--no-keyring", "--idle-timeout", "60"])
        .env("RUNVIL_RUN_DIR", &run_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let mut stdin1 = bridge1.stdin.take().unwrap();
    let mut stdout1 = BufReader::new(bridge1.stdout.take().unwrap());

    // 1. Negotiate the legacy session before pipelining independent requests.
    let r1 = initialize(&mut stdin1, &mut stdout1);
    for msg in [
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
        json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "runvil_doc", "arguments": {"topics": ["cli"]}}}),
        json!({"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {"name": "runvil_check", "arguments": {"prompt": prompt.to_string_lossy()}}}),
        json!({"jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": {"name": "runvil_run", "arguments": {"prompt": prompt.to_string_lossy(), "input": "Ada", "offline": true, "wait_seconds": 10}}}),
        json!({"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"runvil_open","arguments":{"directory":temp.path()}}}),
    ] {
        writeln!(stdin1, "{msg}").unwrap();
        stdin1.flush().unwrap();
    }

    let mut by_id = std::collections::BTreeMap::new();
    for _ in 0..5 {
        let frame = read_json_line(&mut stdout1);
        let id = frame["id"].as_i64().expect("id");
        assert!(by_id.insert(id, frame).is_none(), "duplicate reply to {id}");
    }
    let tools = by_id[&2]["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 14);
    assert_eq!(tools.len(), agent_host::operations().len());
    for (tool, op) in tools.iter().zip(agent_host::operations()) {
        assert_eq!(tool["name"], op.tool_name());
        assert_eq!(tool["description"], op.description, "{}", op.name);
        assert_eq!(tool["inputSchema"], op.input_schema(), "{}", op.name);
    }
    assert_eq!(
        r1["result"]["serverInfo"]["version"],
        env!("CARGO_PKG_VERSION")
    );
    let doc = tools
        .iter()
        .find(|tool| tool["name"] == "runvil_doc")
        .unwrap();
    assert!(doc["description"].as_str().unwrap().contains("topics"));
    for name in ["runvil_run", "runvil_replay"] {
        let tool = tools.iter().find(|tool| tool["name"] == name).unwrap();
        assert_eq!(
            tool["inputSchema"]["properties"]["offline"]["type"],
            "boolean"
        );
    }
    assert!(
        by_id[&3]["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("runvil serve")
    );
    assert_eq!(by_id[&4]["result"]["structuredContent"]["ok"], true);
    let job = &by_id[&5]["result"]["structuredContent"];
    assert_eq!(job["status"], "completed");
    assert_eq!(job["output"], "MCP_HELLO:Ada");
    let job_id = job["job_id"].as_str().unwrap();
    let snapshot = &by_id[&6]["result"]["structuredContent"];
    assert_eq!(snapshot["prompts"], json!(["hello.md"]));
    let workspace_id = snapshot["workspace_id"].as_str().unwrap();
    let rejected = exchange(
        &mut stdin1,
        &mut stdout1,
        &json!({"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"runvil_inspect","arguments":{}}}),
    );
    assert_eq!(rejected["result"]["isError"], true, "{rejected}");
    let error = &rejected["result"]["structuredContent"];
    assert_eq!(error["diagnostic"]["code"], "cli.usage");
    assert!(error.get("jobs").is_none());
    assert!(!rejected.to_string().contains(job_id));

    // Close stdin -> bridge exits cleanly while detached daemon stays alive!
    drop(stdin1);
    assert_eq!(bridge1.wait().unwrap().code(), Some(0));

    let daemon_json: Value =
        serde_json::from_str(&fs::read_to_string(run_dir.join("daemon.json")).unwrap()).unwrap();
    let first_pid = daemon_json["pid"].as_u64().unwrap();

    // 2. Second `runvil mcp` reuses the EXACT same daemon PID!
    let mut bridge2 = bin()
        .args(["mcp", "--port", "0", "--no-keyring"])
        .env("RUNVIL_RUN_DIR", &run_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin2 = bridge2.stdin.take().unwrap();
    let mut stdout2 = BufReader::new(bridge2.stdout.take().unwrap());
    assert_modern_bridge(&mut stdin2, &mut stdout2, job_id, workspace_id);
    drop(stdin2);
    assert_eq!(bridge2.wait().unwrap().code(), Some(0));

    // 3. `runvil service status --json` sees the same running daemon PID.
    let status_out = bin()
        .args(["service", "status", "--json"])
        .env("RUNVIL_RUN_DIR", &run_dir)
        .output()
        .unwrap();
    assert_eq!(status_out.status.code(), Some(0));
    let status_val: Value =
        serde_json::from_str(&String::from_utf8(status_out.stdout).unwrap()).unwrap();
    assert_eq!(status_val["daemon"]["pid"], first_pid);

    // 4. `runvil service stop --json` stops the daemon cleanly and removes daemon.json.
    let stop_out = bin()
        .args(["service", "stop", "--json"])
        .env("RUNVIL_RUN_DIR", &run_dir)
        .output()
        .unwrap();
    assert_eq!(stop_out.status.code(), Some(0));
    let stop_val: Value =
        serde_json::from_str(&String::from_utf8(stop_out.stdout).unwrap()).unwrap();
    assert_eq!(stop_val["stopped"], true);
    assert!(!run_dir.join("daemon.json").exists());
}

fn assert_modern_bridge(
    stdin: &mut ChildStdin,
    stdout: &mut BufReader<ChildStdout>,
    job_id: &str,
    workspace_id: &str,
) {
    let mut request = |id: &str, method: &str, mut params: Value| {
        params["_meta"] = json!({
            "io.modelcontextprotocol/protocolVersion":"2026-07-28",
            "io.modelcontextprotocol/clientInfo":{"name":"stdio-tests","version":"1.0"},
            "io.modelcontextprotocol/clientCapabilities":{}
        });
        let frame = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
        exchange(stdin, stdout, &frame)["result"].take()
    };
    // No initialize or discovery. The first frame must reach the existing
    // daemon with its string ID, request metadata and original arguments.
    let recovered = request(
        "lookup",
        "tools/call",
        json!({"name":"runvil_get_job","arguments":{"job_id":job_id}}),
    );
    assert_eq!(recovered["structuredContent"]["job_id"], job_id);
    assert_eq!(recovered["structuredContent"]["output"], "MCP_HELLO:Ada");
    let run = request(
        "snapshot",
        "tools/call",
        json!({"name":"runvil_run","arguments":{
            "workspace_id":workspace_id,"prompt":"hello.md","input":"Lin","offline":true
        }}),
    );
    assert_eq!(run["structuredContent"]["output"], "MCP_HELLO:Lin", "{run}");
    let closed = request(
        "close",
        "tools/call",
        json!({"name":"runvil_close","arguments":{"workspace_id":workspace_id}}),
    );
    assert_eq!(closed["structuredContent"]["closed"], true);
    let discovery = request("discovery", "server/discover", json!({}));
    assert!(
        discovery["supportedVersions"]
            .as_array()
            .unwrap()
            .contains(&json!("2026-07-28"))
    );
    let guide = request(
        "tool",
        "tools/call",
        json!({"name":"runvil_doc","arguments":{"topics":["runvil_replay"]}}),
    );
    let resource = request(
        "resource",
        "resources/read",
        json!({"uri":"runvil://docs/replay"}),
    );
    assert!(
        guide["structuredContent"]["markdown"].is_string(),
        "{guide}"
    );
    assert_eq!(
        guide["structuredContent"]["markdown"],
        resource["contents"][0]["text"]
    );
    // Ping belongs to handshake-based revisions. Use an ordinary modern
    // request to prove the same bridge remains usable after discovery.
    let tools = request("after-discovery", "tools/list", json!({}));
    assert_eq!(tools["resultType"], "complete");
    assert_eq!(
        tools["tools"].as_array().unwrap().len(),
        agent_host::operations().len()
    );
}

struct ChildGuard(Option<std::process::Child>);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn http_get_loopback(port: u16, path: &str) -> (u16, String, Vec<u8>) {
    use std::io::Read as _;
    use std::net::TcpStream;

    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect loopback daemon");
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(5)))
        .expect("read timeout");
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
    )
    .expect("write GET");
    stream.flush().expect("flush GET");

    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).expect("read HTTP response");
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("HTTP header separator");
    let head = String::from_utf8(raw[..split].to_vec()).expect("UTF-8 headers");
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .expect("HTTP status code");
    let content_type = head
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-type")
                .then(|| value.trim().to_owned())
        })
        .unwrap_or_default();
    (status, content_type, raw[split + 4..].to_vec())
}

#[test]
fn schema_subcommand_exports_offline_and_matches_live_serve_openapi() {
    let temp = TempDir::new().unwrap();

    // 1. Offline `runvil schema` prints valid OpenAPI 3.1 JSON to stdout.
    let stdout_run = isolated_bin(temp.path()).arg("schema").output().unwrap();
    assert_eq!(stdout_run.status.code(), Some(0), "{stdout_run:?}");
    assert!(stdout_run.stderr.is_empty(), "{stdout_run:?}");
    let doc: Value = serde_json::from_slice(&stdout_run.stdout).expect("stdout JSON");
    assert_eq!(doc["openapi"], "3.1.0");
    for path in [
        "/health",
        "/mcp",
        "/v1/models",
        "/runvil/v1/infer",
        "/runvil/v1/probe-tools",
        "/runvil/v1/search",
        "/runvil/v1/shutdown",
        "/openapi.json",
    ] {
        assert!(doc["paths"][path].is_object(), "missing path {path}");
    }
    assert!(doc["paths"].get("/internal/shutdown").is_none());
    let tools = doc["x-runvil-mcp-tools"]
        .as_array()
        .expect("x-runvil-mcp-tools");
    assert_eq!(tools.len(), agent_host::operations().len());
    for expected in ["runvil_run", "runvil_check", "runvil_doc", "runvil_get_job"] {
        assert!(
            tools.iter().any(|t| t["name"] == expected),
            "missing tool {expected}"
        );
    }

    // 2. `runvil schema --out <FILE>` writes matching JSON, overwrites cleanly,
    // and leaves no temporary files behind.
    let out_dir = temp.path().join("schema-out");
    fs::create_dir(&out_dir).unwrap();
    let out_file = out_dir.join("openapi.json");
    let file_run = isolated_bin(temp.path())
        .args(["schema", "--out"])
        .arg(&out_file)
        .output()
        .unwrap();
    assert_eq!(file_run.status.code(), Some(0), "{file_run:?}");
    assert!(file_run.stdout.is_empty(), "{file_run:?}");
    assert!(file_run.stderr.is_empty(), "{file_run:?}");
    let written = fs::read(&out_file).expect("read written schema");
    assert_eq!(written, stdout_run.stdout);
    let parsed_file: Value = serde_json::from_slice(&written).expect("file JSON");
    assert_eq!(parsed_file, doc);

    fs::write(&out_file, b"{\"stale\":true}\n").unwrap();
    let overwrite_run = isolated_bin(temp.path())
        .args(["schema", "--out"])
        .arg(&out_file)
        .output()
        .unwrap();
    assert_eq!(overwrite_run.status.code(), Some(0), "{overwrite_run:?}");
    assert!(overwrite_run.stdout.is_empty(), "{overwrite_run:?}");
    assert!(overwrite_run.stderr.is_empty(), "{overwrite_run:?}");
    assert_eq!(
        fs::read(&out_file).expect("read overwritten"),
        stdout_run.stdout
    );
    let entries: Vec<String> = fs::read_dir(&out_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(entries, vec!["openapi.json"]);

    // 3. Invalid output path fails cleanly with exit code 1 and JSON diagnostic.
    let bad_path = temp.path().join("missing-parent").join("openapi.json");
    let failed = isolated_bin(temp.path())
        .args(["schema", "--out"])
        .arg(&bad_path)
        .args(["--error-format", "json"])
        .output()
        .unwrap();
    assert_eq!(failed.status.code(), Some(1), "{failed:?}");
    assert!(failed.stdout.is_empty(), "{failed:?}");
    let diag: Value = serde_json::from_slice(&failed.stderr).expect("JSON diagnostic");
    assert_eq!(diag["code"], "output.io_error");
    assert!(diag["message"].is_string());
    assert!(diag["fix"].is_string());

    // 4. Live `runvil serve` returns value-identical JSON on GET /openapi.json.
    assert_live_serve_openapi_matches(temp.path(), &doc);
}

fn assert_live_serve_openapi_matches(base: &Path, expected: &Value) {
    let run_dir = base.join("run");
    let mut serve_child = ChildGuard(Some(
        isolated_bin(base)
            .args(["serve", "--port", "0", "--no-keyring"])
            .env("RUNVIL_RUN_DIR", &run_dir)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    ));

    let daemon_file = run_dir.join("daemon.json");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    let port = loop {
        if let Ok(raw) = fs::read_to_string(&daemon_file)
            && let Ok(info) = serde_json::from_str::<Value>(&raw)
            && let Some(port) = info["port"].as_u64().and_then(|p| u16::try_from(p).ok())
        {
            break port;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for runvil serve daemon.json"
        );
        std::thread::sleep(std::time::Duration::from_millis(25));
    };

    let (status, content_type, body) = http_get_loopback(port, "/openapi.json");
    assert_eq!(status, 200);
    assert_eq!(content_type, "application/json");
    let live_doc: Value = serde_json::from_slice(&body).expect("live openapi JSON");
    assert_eq!(&live_doc, expected);

    let stop_out = isolated_bin(base)
        .args(["service", "stop", "--json"])
        .env("RUNVIL_RUN_DIR", &run_dir)
        .output()
        .unwrap();
    assert_eq!(stop_out.status.code(), Some(0), "{stop_out:?}");
    let serve_exit = serve_child.0.take().unwrap().wait().unwrap();
    assert!(serve_exit.success(), "{serve_exit:?}");
}

struct DaemonStopGuard {
    creds_dir: std::path::PathBuf,
    run_dir: std::path::PathBuf,
}

impl Drop for DaemonStopGuard {
    fn drop(&mut self) {
        let _ = isolated_bin(&self.creds_dir)
            .args(["service", "stop", "--json"])
            .env("RUNVIL_RUN_DIR", &self.run_dir)
            .output();
    }
}

fn free_loopback_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().port()
}

fn start_step6_mock_provider() -> (
    MockHttpServer,
    std::sync::Arc<std::sync::atomic::AtomicUsize>,
    std::sync::Arc<std::sync::atomic::AtomicUsize>,
) {
    let chat_hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let models_hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let chat_hits_srv = std::sync::Arc::clone(&chat_hits);
    let models_hits_srv = std::sync::Arc::clone(&models_hits);

    let mock = MockHttpServer::start(move |mut stream| {
        let Some((headers, body)) = read_http_request(&mut stream) else {
            return;
        };
        if headers.starts_with("GET /v1/models") {
            models_hits_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let _ = stream.write_all(&http_ok_response(
                "application/json",
                r#"{"data":[{"id":"mock-model"}]}"#,
            ));
            return;
        }
        if headers.starts_with("POST /v1/chat/completions") {
            let n = chat_hits_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
            let parsed: Value = serde_json::from_slice(&body).unwrap();
            let prompt = parsed["messages"]
                .as_array()
                .and_then(|arr| arr.last())
                .and_then(|m| m["content"].as_str())
                .unwrap_or("");
            let chunk = json!({
                "model": "mock-model",
                "choices": [{
                    "index": 0,
                    "delta": { "content": format!("reply-{n}:{prompt}") },
                    "finish_reason": "stop"
                }],
                "usage": { "prompt_tokens": 5, "completion_tokens": 3, "total_tokens": 8 }
            });
            let sse = format!("data: {chunk}\n\ndata: [DONE]\n\n");
            let _ = stream.write_all(&http_ok_response("text/event-stream", &sse));
            return;
        }
        let _ = stream
            .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    });
    (mock, chat_hits, models_hits)
}

fn assert_local_modes_skip_daemon(
    make_cmd: &impl Fn() -> std::process::Command,
    prompt: &Path,
    offline_prompt: &Path,
    daemon_file: &Path,
) {
    let check_out = make_cmd()
        .arg(prompt)
        .args(["--check", "--no-default-plugins", "--no-keyring"])
        .output()
        .unwrap();
    assert!(check_out.status.success(), "{check_out:?}");
    assert!(!daemon_file.exists(), "--check must not start a daemon");

    let offline_out = make_cmd()
        .arg(offline_prompt)
        .args(["--offline", "--no-default-plugins", "--no-keyring"])
        .output()
        .unwrap();
    assert!(offline_out.status.success(), "{offline_out:?}");
    assert_eq!(
        String::from_utf8(offline_out.stdout).unwrap().trim(),
        "local-ok"
    );
    assert!(!daemon_file.exists(), "--offline must not start a daemon");

    let direct_flag = make_cmd()
        .arg(prompt)
        .args([
            "--model",
            "openai/mock-model",
            "--input",
            "via-flag",
            "--no-daemon",
            "--no-default-plugins",
        ])
        .output()
        .unwrap();
    assert!(direct_flag.status.success(), "{direct_flag:?}");
    assert_eq!(
        String::from_utf8(direct_flag.stdout).unwrap().trim(),
        "reply-1:via-flag"
    );
    assert!(!daemon_file.exists(), "--no-daemon must not start a daemon");

    let direct_env = make_cmd()
        .env("RUNVIL_NO_DAEMON", "1")
        .arg(prompt)
        .args([
            "--model",
            "openai/mock-model",
            "--input",
            "via-env",
            "--no-default-plugins",
        ])
        .output()
        .unwrap();
    assert!(direct_env.status.success(), "{direct_env:?}");
    assert_eq!(
        String::from_utf8(direct_env.stdout).unwrap().trim(),
        "reply-2:via-env"
    );
    assert!(
        !daemon_file.exists(),
        "RUNVIL_NO_DAEMON=1 must not start a daemon"
    );

    let no_keyring_direct = make_cmd()
        .arg(prompt)
        .args([
            "--model",
            "openai/mock-model",
            "--input",
            "via-no-keyring",
            "--no-default-plugins",
            "--no-keyring",
        ])
        .output()
        .unwrap();
    assert!(no_keyring_direct.status.success(), "{no_keyring_direct:?}");
    assert_eq!(
        String::from_utf8(no_keyring_direct.stdout).unwrap().trim(),
        "reply-3:via-no-keyring"
    );
    assert!(
        !daemon_file.exists(),
        "--no-keyring must stay in-process and never start a shared daemon"
    );

    let models_no_daemon = make_cmd()
        .args(["models", "--provider", "openai", "--no-daemon", "--json"])
        .output()
        .unwrap();
    assert!(models_no_daemon.status.success(), "{models_no_daemon:?}");
    assert!(
        !daemon_file.exists(),
        "models --no-daemon must not start a daemon"
    );
}

fn assert_daemon_models_and_stop(
    make_cmd: &impl Fn() -> std::process::Command,
    models_hits: &std::sync::atomic::AtomicUsize,
    daemon_file: &Path,
    pid1: u64,
) {
    let models_hits_before = models_hits.load(std::sync::atomic::Ordering::SeqCst);
    let models_via_daemon = make_cmd()
        .args(["models", "--provider", "openai", "--json"])
        .output()
        .unwrap();
    assert!(models_via_daemon.status.success(), "{models_via_daemon:?}");
    assert!(models_hits.load(std::sync::atomic::Ordering::SeqCst) > models_hits_before);
    let listed: Value = serde_json::from_slice(&models_via_daemon.stdout).unwrap();
    assert_eq!(listed[0]["provider_id"], "openai");
    let listed_models = listed[0]["models"].as_array().unwrap();
    assert!(
        listed_models
            .iter()
            .any(|m| m["slug"] == "openai/mock-model")
    );
    assert!(
        listed_models
            .iter()
            .any(|m| m["slug"] == "openai-responses/mock-model")
    );
    let info_after: Value =
        serde_json::from_str(&fs::read_to_string(daemon_file).unwrap()).unwrap();
    assert_eq!(info_after["pid"].as_u64(), Some(pid1));

    let stop_out = make_cmd()
        .args(["service", "stop", "--json"])
        .output()
        .unwrap();
    assert!(stop_out.status.success(), "{stop_out:?}");
    assert!(!daemon_file.exists());
}

#[test]
fn probe_tools_requires_consent_before_dispatch_and_reuses_only_daemon_results() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let temp = TempDir::new().unwrap();
    let creds = temp.path().join("creds");
    let run_dir = temp.path().join("probe-run");
    let port = free_loopback_port();
    let hits = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&hits);
    let server = MockHttpServer::start(move |mut stream| {
        let Some((headers, _)) = read_http_request(&mut stream) else {
            return;
        };
        seen.fetch_add(1, Ordering::SeqCst);
        assert!(headers.starts_with("POST /v1/chat/completions "));
        let reply = json!({"choices":[{"index":0, "delta":{"tool_calls":[{
            "index":0, "id":"c1", "type":"function", "function":{"name":"ping","arguments":"{}"}
        }]}, "finish_reason":"tool_calls"}]});
        let _ = stream.write_all(&http_ok_response(
            "text/event-stream",
            &format!("data: {reply}\n\ndata: [DONE]\n\n"),
        ));
    });
    let _stop_guard = DaemonStopGuard {
        creds_dir: creds.clone(),
        run_dir: run_dir.clone(),
    };
    agent_auth::CredentialStore::open_vault_only(creds.clone())
        .upsert_custom_endpoint(
            "lab",
            "Lab",
            &format!("http://{}/v1", server.addr()),
            agent_auth::Dialect::OpenAi,
            Some("fixture-key"),
        )
        .unwrap();
    let command = || {
        let mut cmd = isolated_bin(&creds);
        cmd.env_remove("RUNVIL_NO_DAEMON")
            .env("RUNVIL_NO_SHEET_REFRESH", "1")
            .env("RUNVIL_RUN_DIR", &run_dir)
            .env("RUNVIL_SERVE_PORT", port.to_string())
            .arg("models");
        cmd
    };
    assert_invalid_probes_rejected(&command);
    assert_eq!(hits.load(Ordering::SeqCst), 0);
    let check = |cmd: &mut std::process::Command, model: &str, cached: bool| {
        let output = cmd
            .args(["probe-tools", model, "--allow-charge", "--json"])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(report["model"], "lab/reviewer");
        assert!(report["effective_settings"].is_object());
        assert_eq!(report["outcome"], "supported");
        assert_eq!(report["cached"], cached);
    };
    check(command().arg("--no-daemon"), "lab/reviewer", false);
    check(
        command().env("RUNVIL_NO_DAEMON", "1"),
        "lab/reviewer",
        false,
    );
    assert!(!run_dir.join("daemon.json").exists());
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    let model = r#"{"model":"lab/reviewer","max_tokens":32}"#;
    check(&mut command(), model, false);
    check(&mut command(), model, true);
    let text = command()
        .args(["probe-tools", model, "--allow-charge"])
        .output()
        .unwrap();
    assert!(text.status.success(), "{text:?}");
    let stdout = String::from_utf8(text.stdout).unwrap();
    for part in [
        "lab/reviewer",
        "supported",
        "max_tokens",
        "32",
        "cached: true",
    ] {
        assert!(stdout.contains(part), "{stdout}");
    }
    assert_eq!(hits.load(Ordering::SeqCst), 3);
}

fn assert_invalid_probes_rejected(command: &impl Fn() -> std::process::Command) {
    let missing = command()
        .args(["probe-tools", "lab/reviewer"])
        .output()
        .unwrap();
    assert_eq!(missing.status.code(), Some(2), "{missing:?}");
    assert!(String::from_utf8_lossy(&missing.stderr).contains("--allow-charge"));
    for bad in [
        " ",
        "lab",
        "[]",
        r#"["lab/reviewer"]"#,
        r#"{"model":"lab/reviewer""#,
        r#"{"model":"lab/reviewer","model":"lab/other"}"#,
        r#"{"model":"lab/reviewer","allow_charge":true}"#,
        r#"{"model":"lab/reviewer","max_tokens":null}"#,
        r#"{"model":"lab/reviewer","thinking":false,"thinking_budget":50}"#,
        r#"{"model":"lab/reviewer","unknown":"private-marker"}"#,
    ] {
        let output = command()
            .args(["probe-tools", bad, "--allow-charge"])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2), "{output:?}");
        assert!(output.stdout.is_empty());
        assert!(!String::from_utf8_lossy(&output.stderr).contains("private-marker"));
    }
}

#[test]
fn cli_live_runs_and_models_route_through_autostarted_daemon_by_default_and_respect_no_daemon() {
    let temp = TempDir::new().unwrap();
    let creds = temp.path().join("creds");
    let run_dir = temp.path().join("daemon-run");
    let serve_port = free_loopback_port();
    let _stop_guard = DaemonStopGuard {
        creds_dir: creds.clone(),
        run_dir: run_dir.clone(),
    };

    let (mock, chat_hits, models_hits) = start_step6_mock_provider();
    let base_url = format!("http://{}/v1", mock.addr());

    let prompt = temp.path().join("greet.md");
    fs::write(
        &prompt,
        "---\n\
         name: greet\n\
         description: Daemon routing test\n\
         runvil: 0\n\
         ---\n\n\
         ## Ask\n\n\
         ```lua\n\
         return models.infer(args.text or 'hello')\n\
         ```\n",
    )
    .unwrap();
    let offline_prompt = temp.path().join("local.md");
    fs::write(
        &offline_prompt,
        "---\nname: local\ndescription: Offline\nrunvil: 0\n---\n\n## Run\n\n```lua\nreturn 'local-ok'\n```\n",
    )
    .unwrap();

    let daemon_file = run_dir.join("daemon.json");
    let make_cmd = || {
        let mut cmd = isolated_bin(&creds);
        cmd.env_remove("RUNVIL_NO_DAEMON")
            .env("RUNVIL_RUN_DIR", &run_dir)
            .env("RUNVIL_SERVE_PORT", serve_port.to_string())
            .env("OPENAI_API_KEY", "sk-step6-test")
            .env("OPENAI_BASE_URL", &base_url);
        cmd
    };

    assert_local_modes_skip_daemon(&make_cmd, &prompt, &offline_prompt, &daemon_file);

    let trace_path = temp.path().join("daemon-run.jsonl");
    let first_live = make_cmd()
        .arg(&prompt)
        .args(["--model", "openai/mock-model", "--input", "first-daemon"])
        .args(["--no-default-plugins", "--trace"])
        .arg(&trace_path)
        .output()
        .unwrap();
    assert!(first_live.status.success(), "{first_live:?}");
    assert_eq!(
        String::from_utf8(first_live.stdout).unwrap().trim(),
        "reply-4:first-daemon"
    );
    assert!(daemon_file.exists());
    let info1: Value = serde_json::from_str(&fs::read_to_string(&daemon_file).unwrap()).unwrap();
    let pid1 = info1["pid"].as_u64().expect("daemon pid");
    assert_eq!(info1["port"].as_u64(), Some(u64::from(serve_port)));

    let trace_text = fs::read_to_string(&trace_path).unwrap();
    let start_row = trace_text
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .find(|row| row["kind"] == "run_start")
        .unwrap();
    assert_eq!(
        start_row["payload"]["model_origin"],
        format!("http://127.0.0.1:{serve_port}")
    );

    // Second live run drops OPENAI_API_KEY and OPENAI_BASE_URL from the CLI
    // shell env to prove explicit `--model <server>/<name>` works when the
    // credentials live only on the already-running daemon without a saved role.
    let second_live = make_cmd()
        .env_remove("OPENAI_API_KEY")
        .env_remove("OPENAI_BASE_URL")
        .arg(&prompt)
        .args(["--model", "openai/mock-model", "--input", "second-daemon"])
        .args(["--no-default-plugins"])
        .output()
        .unwrap();
    assert!(second_live.status.success(), "{second_live:?}");
    assert_eq!(
        String::from_utf8(second_live.stdout).unwrap().trim(),
        "reply-5:second-daemon"
    );
    let status_out = make_cmd()
        .args(["service", "status", "--json"])
        .output()
        .unwrap();
    assert!(status_out.status.success(), "{status_out:?}");
    let status_json: Value = serde_json::from_slice(&status_out.stdout).unwrap();
    assert_eq!(status_json["daemon"]["pid"].as_u64(), Some(pid1));

    assert_daemon_models_and_stop(&make_cmd, &models_hits, &daemon_file, pid1);
    assert_eq!(chat_hits.load(std::sync::atomic::Ordering::SeqCst), 5);
    mock.stop();
}

fn write_sample_catalog_workspace(dir: &Path) {
    fs::create_dir_all(dir).unwrap();
    fs::write(
        dir.join("_helper.md"),
        "---\nrunvil: 0\nname: helper\ndescription: Private helper\n---\n\n\
         ## Run\n\n```lua\nreturn 'HELPER:' .. tostring(args.text)\n```\n",
    )
    .unwrap();
    fs::write(
        dir.join("check-overloads.md"),
        concat!(
            "---\n",
            "runvil: 0\n",
            "name: check_overload_lifetimes\n",
            "title: Check C++ overloads\n",
            "description: Verify view vs owned lifetime wording.\n",
            "prompts: [_helper.md]\n",
            "args:\n",
            "  type: object\n",
            "  properties:\n",
            "    declaration:\n",
            "      type: string\n",
            "      description: Declaration to review\n",
            "  required: [declaration]\n",
            "annotations:\n",
            "  readOnlyHint: true\n",
            "  destructiveHint: false\n",
            "  idempotentHint: true\n",
            "  openWorldHint: false\n",
            "---\n\n",
            "## Run\n\n",
            "```lua\n",
            "return execute('_helper.md', { text = args.declaration })\n",
            "```\n",
        ),
    )
    .unwrap();
}

#[test]
fn schema_subcommand_includes_offline_catalog_routes_and_tool_schemas() {
    let temp = TempDir::new().unwrap();
    let catalog_dir = temp.path().join("wg21-prompts");
    write_sample_catalog_workspace(&catalog_dir);

    let out = isolated_bin(temp.path())
        .args(["schema", "--catalog"])
        .arg(format!("wg21={}", catalog_dir.display()))
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let doc: Value = serde_json::from_slice(&out.stdout).expect("schema JSON");
    assert!(doc["paths"]["/mcp/wg21"]["post"].is_object());
    assert!(doc["paths"]["/mcp/wg21"]["get"].is_object());
    assert!(doc["paths"]["/mcp/wg21"]["delete"].is_object());
    let entry = &doc["x-runvil-mcp-catalogs"]["wg21"];
    assert_eq!(entry["path"], "/mcp/wg21");
    assert_eq!(entry["authenticated"], false);
    let tools = entry["tools"].as_array().expect("catalog tools");
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0]["name"], "check_overload_lifetimes");
    assert_eq!(tools[0]["title"], "Check C++ overloads");
    assert_eq!(tools[0]["annotations"]["readOnlyHint"], true);
    assert_eq!(tools[0]["annotations"]["openWorldHint"], false);
    assert!(!doc.to_string().contains("\"helper\""));
}

#[test]
fn mcp_workspace_serves_prompt_directory_directly_over_stdio() {
    let temp = TempDir::new().unwrap();
    let catalog_dir = temp.path().join("wg21-prompts");
    write_sample_catalog_workspace(&catalog_dir);

    let mut child = isolated_bin(temp.path())
        .args(["mcp", "--workspace"])
        .arg(&catalog_dir)
        .arg("--no-keyring")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    let init = initialize(&mut stdin, &mut stdout);
    assert_eq!(
        init["result"]["serverInfo"]["name"],
        "runvil-catalog-wg21-prompts"
    );

    let list = exchange(
        &mut stdin,
        &mut stdout,
        &json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
    );
    let tools = list["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0]["name"], "check_overload_lifetimes");
    assert_eq!(tools[0]["title"], "Check C++ overloads");
    assert_eq!(tools[0]["annotations"]["readOnlyHint"], true);

    let call = exchange(
        &mut stdin,
        &mut stdout,
        &json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "check_overload_lifetimes",
                "arguments": { "declaration": "void g() &&;" }
            }
        }),
    );
    assert_ne!(call["result"]["isError"], true, "{call}");
    assert_eq!(call["result"]["content"][0]["text"], "HELPER:void g() &&;");

    drop(stdin);
    assert_eq!(child.wait().unwrap().code(), Some(0));
}

#[test]
fn serve_catalog_and_mcp_catalog_bridge_with_scoped_token() {
    let temp = TempDir::new().unwrap();
    let run_dir = temp.path().join("run");
    let catalog_dir = temp.path().join("wg21-prompts");
    write_sample_catalog_workspace(&catalog_dir);
    let token = "scoped-wg21-cli-token";

    let mut serve_child = ChildGuard(Some(
        isolated_bin(temp.path())
            .args(["serve", "--port", "0", "--no-keyring", "--catalog"])
            .arg(format!("wg21={}", catalog_dir.display()))
            .args(["--catalog-token", &format!("wg21={token}")])
            .env("RUNVIL_RUN_DIR", &run_dir)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    ));

    let daemon_file = run_dir.join("daemon.json");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    let port = loop {
        if let Ok(raw) = fs::read_to_string(&daemon_file)
            && let Ok(info) = serde_json::from_str::<Value>(&raw)
            && let Some(port) = info["port"].as_u64().and_then(|p| u16::try_from(p).ok())
        {
            break port;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for runvil serve daemon.json"
        );
        std::thread::sleep(std::time::Duration::from_millis(25));
    };

    // Unauthenticated GET /openapi.json hides token-protected `wg21`.
    let (status, _, body) = http_get_loopback(port, "/openapi.json");
    assert_eq!(status, 200);
    let anon_doc: Value = serde_json::from_slice(&body).unwrap();
    assert!(anon_doc["x-runvil-mcp-catalogs"].get("wg21").is_none());

    // Bridge over stdio using `runvil mcp --catalog wg21` with `RUNVIL_CATALOG_TOKEN`.
    let mut bridge = isolated_bin(temp.path())
        .args(["mcp", "--catalog", "wg21", "--no-autostart"])
        .env("RUNVIL_RUN_DIR", &run_dir)
        .env("RUNVIL_CATALOG_TOKEN", token)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = bridge.stdin.take().unwrap();
    let mut stdout = BufReader::new(bridge.stdout.take().unwrap());

    let init = initialize(&mut stdin, &mut stdout);
    assert_eq!(init["result"]["serverInfo"]["name"], "runvil-catalog-wg21");

    let list = exchange(
        &mut stdin,
        &mut stdout,
        &json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
    );
    assert_eq!(
        list["result"]["tools"][0]["name"],
        "check_overload_lifetimes"
    );

    let call = exchange(
        &mut stdin,
        &mut stdout,
        &json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "check_overload_lifetimes",
                "arguments": { "declaration": "std::string name() &&;" }
            }
        }),
    );
    assert_ne!(call["result"]["isError"], true, "{call}");
    assert_eq!(
        call["result"]["content"][0]["text"],
        "HELPER:std::string name() &&;"
    );

    drop(stdin);
    assert_eq!(bridge.wait().unwrap().code(), Some(0));

    assert_url_bridge_ignores_catalog_token_env(temp.path(), port, token);

    let stop_out = isolated_bin(temp.path())
        .args(["service", "stop", "--json"])
        .env("RUNVIL_RUN_DIR", &run_dir)
        .output()
        .unwrap();
    assert_eq!(stop_out.status.code(), Some(0), "{stop_out:?}");
    let serve_exit = serve_child.0.take().unwrap().wait().unwrap();
    assert!(serve_exit.success(), "{serve_exit:?}");
}

fn assert_url_bridge_ignores_catalog_token_env(creds_dir: &Path, port: u16, token: &str) {
    let url = format!("http://127.0.0.1:{port}/mcp/wg21");

    // `--url` must NOT read `RUNVIL_CATALOG_TOKEN` (prevents leaking the token to arbitrary URLs).
    let mut unauth = isolated_bin(creds_dir)
        .args(["mcp", "--url", &url])
        .env("RUNVIL_CATALOG_TOKEN", token)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut u_in = unauth.stdin.take().unwrap();
    let mut u_out = BufReader::new(unauth.stdout.take().unwrap());
    let init_req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "clientInfo": { "name": "stdio-tests", "version": "1.0" }
        }
    });
    writeln!(u_in, "{init_req}").unwrap();
    u_in.flush().unwrap();
    let rejected = read_json_line(&mut u_out);
    assert!(
        rejected["error"]["message"]
            .as_str()
            .is_some_and(|msg| msg.contains("401")),
        "--url must not attach RUNVIL_CATALOG_TOKEN: {rejected}"
    );
    drop(u_in);
    let _ = unauth.wait();

    // Explicit `--token` still authenticates `--url`.
    let mut auth = isolated_bin(creds_dir)
        .args(["mcp", "--url", &url, "--token", token])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut a_in = auth.stdin.take().unwrap();
    let mut a_out = BufReader::new(auth.stdout.take().unwrap());
    let init = initialize(&mut a_in, &mut a_out);
    assert_eq!(init["result"]["serverInfo"]["name"], "runvil-catalog-wg21");
    drop(a_in);
    assert_eq!(auth.wait().unwrap().code(), Some(0));
}

#[test]
fn mcp_catalog_without_live_daemon_fails_without_autostarting() {
    let temp = TempDir::new().unwrap();
    let run_dir = temp.path().join("run");
    let out = isolated_bin(temp.path())
        .args(["mcp", "--catalog", "wg21"])
        .env("RUNVIL_RUN_DIR", &run_dir)
        .output()
        .unwrap();
    assert!(!out.status.success(), "{out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("runvil serve --catalog wg21="),
        "expected actionable catalog start hint, got: {stderr}"
    );
    assert!(!run_dir.join("daemon.json").exists());
}

#[test]
fn bare_runvil_renders_read_only_onboarding_for_stopped_and_live_daemon() {
    let temp = TempDir::new().unwrap();
    let run_dir = temp.path().join("run");
    let daemon_file = run_dir.join("daemon.json");

    // Stopped daemon: read-only onboarding card with stdio snippet and setup commands.
    let stopped_out = isolated_bin(temp.path())
        .env("RUNVIL_RUN_DIR", &run_dir)
        .output()
        .unwrap();
    assert_eq!(stopped_out.status.code(), Some(0), "{stopped_out:?}");
    assert!(
        stopped_out.stderr.is_empty(),
        "unexpected stderr: {}",
        String::from_utf8_lossy(&stopped_out.stderr)
    );
    let stopped_stdout = String::from_utf8(stopped_out.stdout).unwrap();
    assert!(!stopped_stdout.is_empty());
    for needle in [
        "# Runvil ",
        "No local `runvil serve` daemon is running.",
        r#"{"mcpServers":{"runvil":{"command":"runvil","args":["mcp"]}}}"#,
        "runvil service install",
        "runvil --help-model",
    ] {
        assert!(
            stopped_stdout.contains(needle),
            "missing `{needle}` in stopped onboarding:\n{stopped_stdout}"
        );
    }
    assert!(
        !stopped_stdout.contains("Could not confirm local `runvil serve` status"),
        "missing run dir should classify as Stopped, not ProbeFailed:\n{stopped_stdout}"
    );
    assert!(
        !daemon_file.exists(),
        "bare `runvil` must stay read-only and never create daemon.json"
    );

    // Live daemon with a public prompt catalog: exact ephemeral URL, catalog tools, no secret token.
    let catalog_dir = temp.path().join("demo-prompts");
    write_sample_catalog_workspace(&catalog_dir);
    let mut serve_child = ChildGuard(Some(
        isolated_bin(temp.path())
            .args(["serve", "--port", "0", "--no-keyring", "--catalog"])
            .arg(format!("demo={}", catalog_dir.display()))
            .env("RUNVIL_RUN_DIR", &run_dir)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    ));

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    let (port, token) = loop {
        if let Ok(raw) = fs::read_to_string(&daemon_file)
            && let Ok(info) = serde_json::from_str::<Value>(&raw)
            && let Some(port) = info["port"].as_u64().and_then(|p| u16::try_from(p).ok())
            && let Some(token) = info["token"].as_str().filter(|t| !t.is_empty())
        {
            break (port, token.to_owned());
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for runvil serve daemon.json"
        );
        std::thread::sleep(std::time::Duration::from_millis(25));
    };

    let live_out = isolated_bin(temp.path())
        .env("RUNVIL_RUN_DIR", &run_dir)
        .output()
        .unwrap();
    assert_eq!(live_out.status.code(), Some(0), "{live_out:?}");
    assert!(
        live_out.stderr.is_empty(),
        "unexpected stderr: {}",
        String::from_utf8_lossy(&live_out.stderr)
    );
    let live_stdout = String::from_utf8(live_out.stdout).unwrap();
    let expected_http_mcp = format!("http://127.0.0.1:{port}/mcp");
    let expected_catalog = format!("http://127.0.0.1:{port}/mcp/demo");
    let expected_openapi = format!("GET http://127.0.0.1:{port}/openapi.json");
    for needle in [
        "# Runvil ",
        expected_http_mcp.as_str(),
        expected_catalog.as_str(),
        "check_overload_lifetimes",
        expected_openapi.as_str(),
    ] {
        assert!(
            live_stdout.contains(needle),
            "missing `{needle}` in live onboarding:\n{live_stdout}"
        );
    }
    assert!(
        !live_stdout.contains(&token),
        "daemon bearer token leaked to stdout:\n{live_stdout}"
    );

    let stop_out = isolated_bin(temp.path())
        .args(["service", "stop", "--json"])
        .env("RUNVIL_RUN_DIR", &run_dir)
        .output()
        .unwrap();
    assert_eq!(stop_out.status.code(), Some(0), "{stop_out:?}");
    let serve_exit = serve_child.0.take().unwrap().wait().unwrap();
    assert!(serve_exit.success(), "{serve_exit:?}");
}
