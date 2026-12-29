//! Public daemon contracts across independent CLI processes and the linked MCP Plugin.

#![expect(
    clippy::expect_used,
    reason = "fail the test at the broken fixture or missing contract field"
)]

#[path = "daemon_contract/fixture.rs"]
mod fixture;

use std::path::Path;

use fixture::Daemon;

// Each test has its own daemon and retry index.
const KEY: &str = "65876797-3782-4f43-a8a7-9f352e871275";

#[tokio::test]
async fn unknown_model_provider_returns_a_usage_diagnostic() {
    let daemon = Daemon::start().await;
    let output = daemon.request(&["models", "--provider", "unknown"]).await;
    daemon.shutdown().await;
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    let body: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("structured tool error");
    assert_eq!(body["exit_code"], 2);
    assert_eq!(body["diagnostic"]["code"], "auth.unknown_provider");
    assert!(
        body["next_step"]
            .as_str()
            .expect("provider list")
            .contains("openai")
    );
}

#[tokio::test]
async fn recover_workspace_job_and_inspect_its_only_recording() {
    let daemon = Daemon::start().await;
    let workspace = daemon.open_snapshot().await;
    let submit = |input, wait| {
        [
            "run",
            "echo.md",
            "--workspace-id",
            workspace.as_str(),
            "--offline",
            "--wait-seconds",
            wait,
            "--retry-key",
            KEY,
            "--journal",
            "runs.db",
            "--input",
            input,
        ]
    };
    let receipt = daemon.call(&submit("Ada", "0")).await;
    let job = receipt["job_id"].as_str().expect("job receipt");
    assert!(!job.is_empty());
    assert!(!receipt.to_string().contains(KEY));

    // Recover as if the first reply had been lost: only the caller's key is known.
    let done = daemon
        .call(&["get-job", "--retry-key", KEY, "--wait-seconds", "25"])
        .await;
    assert_eq!(done["job_id"], job);
    assert_eq!(done["status"], "completed");
    assert_eq!(done["output"], "snapshot:Ada");
    assert!(!done.to_string().contains(KEY));
    let journal = Path::new(done["journal"].as_str().expect("recording path"));
    assert!(journal.is_absolute());
    assert_eq!(
        journal.canonicalize().expect("recorded journal"),
        daemon
            .root()
            .join("runs.db")
            .canonicalize()
            .expect("runs.db")
    );

    let duplicate = daemon.call(&submit("Ada", "0")).await;
    assert_eq!(duplicate["job_id"], job);
    let conflict = daemon.request(&submit("Grace", "0")).await;
    assert!(!conflict.status.success(), "{conflict:?}");
    let bytes = [conflict.stderr, conflict.stdout].concat();
    let message = String::from_utf8_lossy(&bytes);
    assert!(
        message.contains("retry_key") || message.contains("retry-key"),
        "{message}"
    );
    assert!(!message.contains(KEY));

    let list = daemon.call(&["runs", "--journal", "runs.db"]).await;
    let runs = list["runs"].as_array().expect("recording list");
    assert_eq!(runs.len(), 1, "{list}");
    let id = runs[0]["run_id"].as_u64().expect("recording ID");
    assert_eq!(done["run_id"], id);
    let report = daemon
        .call(&["inspect", &id.to_string(), "--journal", "runs.db"])
        .await;
    assert_eq!(report["run"]["run_id"], id);
    assert_eq!(report["run"]["status"], "completed");
    assert_eq!(report["run"]["result"], done["output"]);

    assert_eq!(daemon.call(&["close", &workspace]).await["closed"], true);
    // Changing only the wait budget still finds the retained job after close.
    let retained = daemon.call(&submit("Ada", "25")).await;
    assert_eq!(retained["job_id"], job);
    assert_eq!(retained["run_id"], id);
    daemon.shutdown().await;
}

const CALLER: &str = r#"---
runvil: 0
name: caller
description: Use both MCP transports with the same daemon snapshot
uses: [mcp]
---

## Run

```lua
local answers = {}
for _, server in ipairs({"http", "stdio"}) do
    local info = assert(mcp:server(server), server)
    assert(info.protocol_version == "2026-07-28" and info.capabilities.tasks, server)
    for _, helper in ipairs({"mcp/task", "mcp/structured"}) do
        local tag = server .. "/" .. helper
        local answer = tools.call(helper, {
            server = server, tool = "runvil_run",
            arguments = {
                workspace_id = args.text, prompt = "echo.md", input = tag,
                offline = true, wait_seconds = helper == "mcp/task" and 0 or 25
            }
        })
        local data = assert(answer.structuredContent, tag)
        assert(data.status == "completed" and data.taskId == nil, tag)
        answers[tag] = {job = data.job_id, output = data.output, text = answer.text}
    end
end
return json.encode(answers)
```
"#;

#[tokio::test]
async fn linked_plugin_calls_the_same_daemon_over_http_and_stdio() {
    let daemon = Daemon::start().await;
    let workspace = daemon.open_snapshot().await;
    let answers = daemon.run_caller(CALLER, &workspace).await;
    for tag in [
        "http/mcp/task",
        "http/mcp/structured",
        "stdio/mcp/task",
        "stdio/mcp/structured",
    ] {
        let answer = &answers[tag];
        let expected = format!("snapshot:{tag}");
        assert_eq!(answer["output"], expected, "{answers}");
        assert!(
            answer["text"]
                .as_str()
                .expect("text fallback")
                .contains(&expected)
        );
        // A private protocol taskId would not work as a public CLI job handle.
        let job = answer["job"].as_str().expect("public job ID");
        let retained = daemon.call(&["get-job", job]).await;
        assert_eq!(retained["job_id"], job);
        assert_eq!(retained["output"], expected);
    }
    assert_eq!(daemon.call(&["close", &workspace]).await["closed"], true);
    daemon.shutdown().await;
}
