//! Integration tests for provider selection, wall-clock timeouts, and Brave
//! search through both direct tool calls and a model-driven tool loop.

use std::fs;
use std::io::Read as _;
use std::path::Path;
use std::process::Output;
use std::sync::mpsc;
use std::time::Duration;

use serde_json::{Value, json};
use tempfile::TempDir;

use crate::common::{MockBraveServer, MockHttpServer, MockOpenAi, isolated_bin, read_http_request};

#[test]
fn tools_only_runs_succeed_without_a_model_while_inference_and_missing_keys_fail_cleanly() {
    let temp = TempDir::new().unwrap();
    let dir = temp.path();
    let tools_only = dir.join("p.md");
    fs::write(
        &tools_only,
        "---\nname: p\ndescription: P\nrunvil: 0\n---\n\n## Run\n\n```lua\nreturn 'ok'\n```\n",
    )
    .unwrap();
    let infer_prompt = dir.join("infer.md");
    fs::write(
        &infer_prompt,
        "---\nname: infer\ndescription: Infer\nrunvil: 0\n---\n\n## Run\n\n```lua\nreturn models.infer('hello')\n```\n",
    )
    .unwrap();

    let dummy_key = "super-secret-cli-key-123456";
    let run = |prompt: &Path, args: &[&str]| {
        isolated_bin(dir)
            .arg(prompt)
            .args([
                "--no-keyring",
                "--no-default-plugins",
                "--error-format",
                "json",
            ])
            .args(["--brave-key", dummy_key])
            .args(args)
            .output()
            .unwrap()
    };

    // Tools-only prompt succeeds live with zero bound roles (no `--offline` needed).
    let no_model_ok = run(&tools_only, &[]);
    assert!(no_model_ok.status.success(), "{no_model_ok:?}");
    assert_eq!(no_model_ok.stdout, b"ok\n");

    // Implicit `models.infer` with zero bound roles fails cleanly at the call site.
    let missing_model = run(&infer_prompt, &[]);
    assert_eq!(missing_model.status.code(), Some(1), "{missing_model:?}");
    let stderr = String::from_utf8(missing_model.stderr).unwrap();
    assert!(!stderr.contains(dummy_key), "{stderr}");
    let diag: Value = serde_json::from_str(&stderr).unwrap();
    assert_eq!(diag["code"], "model_required", "{diag}");
    assert!(!diag["prose"].as_str().unwrap().is_empty());

    // Explicit `--model` with missing remote key still fails upfront with `provider.auth_failed`.
    let missing_key = run(&tools_only, &["--model", "openai/mock-model"]);
    assert_eq!(missing_key.status.code(), Some(3), "{missing_key:?}");
    let stderr = String::from_utf8(missing_key.stderr).unwrap();
    assert!(!stderr.contains(dummy_key), "{stderr}");
    let diag: Value = serde_json::from_str(&stderr).unwrap();
    assert_eq!(diag["code"], "provider.auth_failed", "{diag}");
    assert!(!diag["prose"].as_str().unwrap().is_empty());
    assert_eq!(diag["facts"]["name"], "OPENAI_API_KEY");

    let offline = run(&tools_only, &["--offline"]);
    assert!(offline.status.success(), "{offline:?}");
    assert_eq!(offline.stdout, b"ok\n");
}

#[test]
fn timeout_cancels_run_flushes_trace_and_exits_with_code_4() {
    let temp = TempDir::new().unwrap();
    let dir = temp.path();
    let prompt = dir.join("slow.md");
    fs::write(
        &prompt,
        "---\nname: slow\ndescription: Sleeps\nrunvil: 0\n---\n\n## Run\n\n```lua\nlocal t = tasks.spawn('Wait')\ntasks.join_any({ t }, { timeout = 5 })\ntasks.cancel(t)\nreturn 'done'\n```\n\n### Wait\n\n```lua\nreturn tasks.receive()\n```\n",
    )
    .unwrap();
    let trace_path = dir.join("timeout.jsonl");

    let out = isolated_bin(dir)
        .arg(&prompt)
        .arg("--offline")
        .arg("--timeout")
        .arg("1")
        .arg("--trace")
        .arg(&trace_path)
        .arg("--error-format")
        .arg("json")
        .output()
        .unwrap();
    assert_timeout(&out, &trace_path);
}

#[test]
fn timeout_interrupts_an_in_flight_chat_request() {
    let temp = TempDir::new().unwrap();
    let dir = temp.path();
    let prompt = dir.join("waiting.md");
    let trace = dir.join("timeout.jsonl");
    fs::write(
        &prompt,
        "---\nname: waiting\ndescription: Wait for reply\nrunvil: 0\n---\n\n## Ask\n\n```lua\nreturn models.infer('wait')\n```\n",
    ).unwrap();
    let (tx, rx) = mpsc::channel();
    let server = MockHttpServer::start(move |mut stream| {
        stream
            .set_read_timeout(Some(Duration::from_secs(8)))
            .unwrap();
        if let Some((headers, _)) = read_http_request(&mut stream) {
            tx.send(headers).unwrap();
            // Leave the response pending until the client cancels the request.
            let _ = stream.read(&mut [0]);
        }
    });
    let out = isolated_bin(dir)
        .arg(prompt)
        .args([
            "--model",
            "openai/mock-model",
            "--no-default-plugins",
            "--no-keyring",
        ])
        .args(["--timeout", "2", "--error-format", "json", "--trace"])
        .arg(&trace)
        .env("OPENAI_BASE_URL", format!("http://{}/v1", server.addr()))
        .output()
        .unwrap();
    assert_timeout(&out, &trace);
    let headers = rx.try_recv().expect("chat request started before timeout");
    assert!(headers.starts_with("POST /v1/chat/completions "));
}

fn assert_timeout(out: &Output, trace_path: &Path) {
    assert_eq!(out.status.code(), Some(4), "{out:?}");
    let diag = serde_json::from_slice::<Value>(&out.stderr).unwrap();
    assert_eq!(diag["code"], json!("run.timeout"));

    let trace_text = fs::read_to_string(trace_path).unwrap();
    let records = trace_text
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(records.last().unwrap()["kind"], json!("run_end"));
    assert_eq!(
        records.last().unwrap()["payload"]["status"],
        json!("canceled")
    );
}

#[test]
fn direct_provider_mode_runs_brave_web_search_redacts_key_and_validates_search_rps() {
    let temp = TempDir::new().unwrap();
    let dir = temp.path();
    let prompt = dir.join("search.md");
    let trace_path = dir.join("trace.jsonl");
    let brave_secret = "BSA-direct-secret-brave-token-987654321";
    let gemini_secret = "AIzaSyDirectGeminiTestSecretKey123456";

    fs::write(
        &prompt,
        concat!(
            "---\n",
            "name: search\n",
            "description: Direct provider Brave search and Gemini catalog check\n",
            "runvil: 0\n",
            "uses: [web]\n",
            "models:\n",
            "  default: { min_context: 1000000, thinking: true, requires: [no-tools] }\n",
            "---\n\n",
            "## Run\n\n",
            "```lua\n",
            "local cur = models.current()\n",
            "assert(cur.context == 1048576, 'unexpected context: ' .. tostring(cur.context))\n",
            "assert(cur.max_output == 65536, 'unexpected max_output: ' .. tostring(cur.max_output))\n",
            "assert(cur.thinking == true, 'expected thinking=true')\n",
            "log('note: ' .. args.text)\n",
            "local raw = tools.call('web/search', { query = 'rust lua', count = 3 })\n",
            "local data = json.decode(raw)\n",
            "local hit = data.results[1]\n",
            "return data.query .. '|' .. hit.title .. '|' .. hit.url .. '|' .. hit.site_name .. '|' .. hit.extra_snippets[1]\n",
            "```\n",
        ),
    )
    .unwrap();

    let brave_server = MockBraveServer::start();

    let out = isolated_bin(dir)
        .arg(&prompt)
        .arg("--model")
        .arg("gemini/gemini-2.5-flash-lite")
        .arg("--brave-key")
        .arg(brave_secret)
        .arg("--search-rps")
        .arg("10")
        .arg("--input")
        .arg(format!("token={brave_secret}"))
        .arg("--trace")
        .arg(&trace_path)
        .arg("--no-user-plugins")
        .arg("--no-system-plugins")
        .env("GEMINI_API_KEY", gemini_secret)
        .env("BRAVE_API_KEY", "BSA-env-fallback-should-be-overridden")
        .env("BRAVE_SEARCH_BASE_URL", brave_server.base_url())
        .output()
        .unwrap();

    let stdout = String::from_utf8(out.stdout).unwrap();
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    assert_eq!(
        stdout,
        "rust lua|Rust & Lua|https://docs.example.com/guide?keep=1|Example Docs|Fast embeddable scripting\n"
    );

    let (seen_path, seen_token) = brave_server.last_request();
    assert!(seen_path.starts_with("/res/v1/web/search?"), "{seen_path}");
    assert!(seen_path.contains("q=rust+lua"), "{seen_path}");
    assert_eq!(seen_token, brave_secret);

    let trace_text = fs::read_to_string(&trace_path).unwrap();
    assert!(!trace_text.contains(brave_secret), "{trace_text}");
    assert!(!trace_text.contains(gemini_secret), "{trace_text}");

    assert_missing_brave_key_and_invalid_search_rps(dir, &prompt, gemini_secret);
    brave_server.stop();
}

fn assert_missing_brave_key_and_invalid_search_rps(dir: &Path, prompt: &Path, gemini_secret: &str) {
    // Omitting Brave credentials in direct provider mode rejects web search calls.
    let missing_brave = isolated_bin(dir)
        .arg(prompt)
        .arg("--model")
        .arg("gemini/gemini-2.5-flash-lite")
        .arg("--input")
        .arg("plain")
        .arg("--no-keyring")
        .arg("--no-user-plugins")
        .arg("--no-system-plugins")
        .env("GEMINI_API_KEY", gemini_secret)
        .output()
        .unwrap();
    assert_eq!(missing_brave.status.code(), Some(1));
    let missing_err = String::from_utf8(missing_brave.stderr).unwrap();
    assert!(
        missing_err.contains("web_search: the host offers no web search right now"),
        "{missing_err}"
    );

    // Zero or non-numeric search rate limits exit with code 2.
    let zero_flag_out = isolated_bin(dir)
        .arg(prompt)
        .arg("--search-rps")
        .arg("0")
        .arg("--error-format")
        .arg("json")
        .output()
        .unwrap();
    assert_eq!(zero_flag_out.status.code(), Some(2));
    let zero_flag_diag =
        serde_json::from_str::<Value>(&String::from_utf8(zero_flag_out.stderr).unwrap()).unwrap();
    assert_eq!(zero_flag_diag["code"], json!("cli.usage"));

    let invalid_env_out = isolated_bin(dir)
        .arg(prompt)
        .arg("--offline")
        .arg("--error-format")
        .arg("json")
        .env("RUNVIL_SEARCH_RPS", "abc")
        .output()
        .unwrap();
    assert_eq!(invalid_env_out.status.code(), Some(2));
    let invalid_env_diag =
        serde_json::from_str::<Value>(&String::from_utf8(invalid_env_out.stderr).unwrap()).unwrap();
    assert_eq!(invalid_env_diag["code"], json!("cli.invalid_env"));
}

#[test]
fn keyless_loopback_model_calls_brave_search_in_models_loop() {
    let temp = TempDir::new().unwrap();
    let dir = temp.path();
    let prompt = dir.join("loop_search.md");
    fs::write(
        &prompt,
        "---\n\
         name: loop_search\n\
         description: Direct model with Brave search inside models.loop\n\
         runvil: 0\n\
         uses: [web]\n\
         ---\n\n\
         ## Research\n\n\
         ```lua\n\
         tools.offer('web/search')\n\
         context:user('need-web-search:runvil')\n\
         return models.loop()\n\
         ```\n",
    )
    .unwrap();

    let server = MockOpenAi::start();
    let brave = MockBraveServer::start();
    let trace = dir.join("loop.jsonl");
    let secret = "BSA-loop-search-secret";
    let out = server
        .command(dir)
        .arg(&prompt)
        .args(["--model", "openai/mock-model", "--no-keyring"])
        .arg("--trace")
        .arg(&trace)
        .arg("--search-rps")
        .arg("20")
        .arg("--no-user-plugins")
        .arg("--no-system-plugins")
        .env("BRAVE_API_KEY", secret)
        .env("BRAVE_SEARCH_BASE_URL", brave.base_url())
        .output()
        .unwrap();
    let stdout = String::from_utf8(out.stdout).unwrap();
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    assert_eq!(
        stdout,
        "summary:https://docs.example.com/guide?keep=1:Rust & Lua\n"
    );
    assert_eq!(server.chat_count(), 2);
    assert_eq!(brave.search_count(), 1);
    let (path, token) = brave.last_request();
    assert!(path.contains("q=runvil"), "{path}");
    assert_eq!(token, secret);

    let trace = fs::read_to_string(trace).unwrap();
    assert!(!trace.contains(secret));
    assert!(!trace.contains("private-model-path"));
    let start = trace
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .find(|row| row["kind"] == "run_start")
        .unwrap();
    assert_eq!(start["payload"]["model_origin"], server.origin());
    server.stop();
    brave.stop();
}

#[test]
fn workspace_roles_cover_unexecuted_grandchildren_and_ignore_unlinked_prompts() {
    let dir = TempDir::new().unwrap();
    let write = |name: &str, requirements: &str| {
        fs::write(dir.path().join(format!("{name}.md")), format!(
            "---\nrunvil: 0\nname: {name}\ndescription: Window check\n{requirements}\n---\n\n## Run\n\n```lua\nreturn 'no inference'\n```\n"
        )).unwrap();
    };
    write("main", "prompts: [child.md]");
    write("child", "prompts: [leaf.md]");
    write("unlinked", "models:\n  strong:\n    min_context: 900000");
    fs::write(
        dir.path().join("runvil.toml"),
        "[models]\ndefault = \"openai/gpt-5.2\"\nstrong = \"openai/gpt-5.2\"\n",
    )
    .unwrap();
    fs::write(dir.path().join("mcp.json"), r#"{"mcpServers":{}}"#).unwrap();
    let run = |minimum| {
        write(
            "leaf",
            &format!("models:\n  strong:\n    min_context: {minimum}"),
        );
        isolated_bin(dir.path())
            .current_dir(dir.path())
            .env("OPENAI_API_KEY", "unused")
            .env("RUNVIL_MODEL", "unknown/overridden")
            .env("RUNVIL_MCP_CONFIG", dir.path().join("mcp.json"))
            .env_remove("RUNVIL_JOURNAL")
            .args([
                "--workspace",
                ".",
                "main.md",
                "--no-keyring",
                "--no-user-plugins",
                "--no-system-plugins",
            ])
            .output()
            .unwrap()
    };
    let exact = run(400_000);
    assert!(exact.status.success(), "{exact:?}");
    assert_eq!(
        String::from_utf8_lossy(&exact.stdout).trim(),
        "no inference"
    );
    let small = run(400_001);
    assert!(!small.status.success());
    let report = String::from_utf8_lossy(&small.stderr);
    for expected in [
        "requirements_unmet",
        "leaf.md",
        "strong",
        "400001",
        "400000",
        "--role",
    ] {
        assert!(report.contains(expected), "{report}");
    }
    assert!(!report.contains("--plugin"));
}
