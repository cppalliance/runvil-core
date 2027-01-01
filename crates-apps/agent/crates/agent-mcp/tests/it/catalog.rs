//! End-to-end integration tests for prompt-catalog MCP endpoints
//! (`/mcp/<catalog>`): `Prompt::tool_info()` schema & annotation fidelity,
//! private helper exclusion, locked `Workspace` confinement, SSE progress,
//! scoped MCP 2026 async Tasks, bearer-token isolation, and dynamic
//! `GET /openapi.json` visibility.

use std::fs;
use std::time::Duration;

use agent_mcp::{CatalogMount, ServeOptions, start_server};
use rmcp::model::TASKS_EXTENSION_ID;
use runvil_host::client::{ROUTE_INFER, ROUTE_MODELS, ROUTE_SEARCH};
use runvil_host::daemon::ROUTE_SHUTDOWN;
use runvil_types::SecretString;
use serde_json::{Value, json};
use tempfile::TempDir;

use super::{
    ACCEPT_BOTH, LEGACY, MODERN, PARKED, SLOW, loopback_client, post_rpc, rpc_reply, sse_frames,
};

async fn modern_catalog_rpc(
    client: &reqwest::Client,
    url: &str,
    token: Option<&str>,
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
        "io.modelcontextprotocol/clientInfo": {"name":"catalog-test","version":"1.0"},
        "io.modelcontextprotocol/clientCapabilities": caps
    });
    let mut req = client
        .post(url)
        .header("accept", ACCEPT_BOTH)
        .header("mcp-protocol-version", MODERN)
        .header("mcp-method", method);
    if let Some(tok) = token {
        req = req.bearer_auth(tok);
    }
    for key in ["name", "uri", "taskId"] {
        if let Some(name) = params[key].as_str() {
            req = req.header("mcp-name", name);
        }
    }
    let resp = req
        .json(&json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
        .send()
        .await
        .expect("modern catalog RPC");
    assert!(!resp.headers().contains_key("mcp-session-id"));
    rpc_reply(resp, &id).await
}

#[tokio::test]
async fn catalog_tools_list_call_private_helpers_and_workspace_confinement() {
    let temp = TempDir::new().expect("tempdir");
    let root = temp.path();
    fs::create_dir_all(root.join("sub")).expect("sub dir");
    fs::write(
        root.join("runvil.toml"),
        "[plugins]\nenable = ['std']\n[files]\nread = ['allowed']\n",
    )
    .expect("manifest");
    fs::write(
        root.join("_helper.md"),
        "---\nrunvil: 0\nname: private_helper\ndescription: Private helper\n---\n\n\
         ## Run\n\n```lua\nreturn 'H:' .. tostring(args.text)\n```\n",
    )
    .expect("helper");
    fs::write(
        root.join("sub/nested.md"),
        "---\nrunvil: 0\nname: nested_helper\ndescription: Nested helper\n---\n\n\
         ## Run\n\n```lua\nreturn 'N:' .. tostring(args.text)\n```\n",
    )
    .expect("nested");
    fs::write(
        root.join("check-overloads.md"),
        concat!(
            "---\n",
            "runvil: 0\n",
            "name: check_overload_lifetimes\n",
            "title: Check C++ overload lifetime wording\n",
            "description: Verify that const& and && overloads document view vs owned lifetime rules.\n",
            "prompts: [_helper.md, sub/nested.md]\n",
            "args:\n",
            "  type: object\n",
            "  properties:\n",
            "    declaration:\n",
            "      type: string\n",
            "      description: C++ declaration block to review\n",
            "  required: [declaration]\n",
            "annotations:\n",
            "  readOnlyHint: true\n",
            "  destructiveHint: false\n",
            "  idempotentHint: true\n",
            "  openWorldHint: false\n",
            "---\n\n",
            "## Run\n\n",
            "```lua\n",
            "local a = execute('_helper.md', { text = args.declaration })\n",
            "local b = execute('sub/nested.md', { text = args.declaration })\n",
            "return a .. '+' .. b\n",
            "```\n",
        ),
    )
    .expect("entry prompt");
    fs::write(
        root.join("confined.md"),
        "---\n\
         runvil: 0\n\
         name: read_outside_grant\n\
         description: Attempt to read outside workspace grants.\n\
         uses: [std]\n\
         ---\n\n\
         ## Run\n\n\
         ```lua\n\
         return tools.call('std/read', { path = '/forbidden/secret.txt' })\n\
         ```\n",
    )
    .expect("confined prompt");

    let handle = start_server(ServeOptions {
        port: 0,
        no_keyring: true,
        publish_daemon_file: false,
        catalogs: vec![CatalogMount::new("wg21", root)],
        ..ServeOptions::default()
    })
    .await
    .expect("start server");

    let client = loopback_client();
    let catalog_url = handle.catalog_url("wg21");

    // Unknown catalog slug -> 404 Not Found.
    let missing = client
        .post(handle.catalog_url("unknown"))
        .header("accept", ACCEPT_BOTH)
        .json(&json!({"jsonrpc":"2.0","id":1,"method":"ping"}))
        .send()
        .await
        .expect("unknown catalog");
    assert_eq!(missing.status(), reqwest::StatusCode::NOT_FOUND);

    // Modern 2026-07-28 tools/list exposes published prompts 1-to-1 and hides helpers & host tools.
    let modern_list = modern_catalog_rpc(
        &client,
        &catalog_url,
        None,
        1,
        "tools/list",
        json!({}),
        false,
    )
    .await;
    let tools = modern_list["result"]["tools"]
        .as_array()
        .expect("tools array");
    let names: Vec<&str> = tools
        .iter()
        .map(|t| t["name"].as_str().expect("tool name"))
        .collect();
    assert_eq!(
        names,
        vec!["check_overload_lifetimes", "read_outside_grant"]
    );
    let raw_list = modern_list.to_string();
    for forbidden in [
        "private_helper",
        "nested_helper",
        "runvil_run",
        "runvil_check",
        "runvil_export",
        &root.to_string_lossy(),
    ] {
        assert!(
            !raw_list.contains(forbidden),
            "leaked `{forbidden}` in {raw_list}"
        );
    }

    let check_tool = &tools[0];
    assert_eq!(check_tool["title"], "Check C++ overload lifetime wording");
    assert_eq!(
        check_tool["description"],
        "Verify that const& and && overloads document view vs owned lifetime rules."
    );
    assert_eq!(
        check_tool["inputSchema"]["required"],
        json!(["declaration"])
    );
    assert_eq!(
        check_tool["inputSchema"]["properties"]["declaration"]["type"],
        "string"
    );
    assert_eq!(
        check_tool["annotations"],
        json!({
            "readOnlyHint": true,
            "destructiveHint": false,
            "idempotentHint": true,
            "openWorldHint": false
        })
    );

    // Legacy initialize session also works on `/mcp/wg21/` (trailing slash).
    let slash_url = format!("{catalog_url}/");
    let (sid, init) = post_rpc(
        &client,
        &slash_url,
        None,
        &json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "initialize",
            "params": {
                "protocolVersion": LEGACY,
                "capabilities": {},
                "clientInfo": { "name": "legacy-client", "version": "1.0" }
            }
        }),
    )
    .await;
    assert_eq!(init["result"]["protocolVersion"], LEGACY);
    assert_eq!(init["result"]["serverInfo"]["name"], "runvil-catalog-wg21");
    let sid = sid.expect("legacy session id");
    post_rpc(
        &client,
        &slash_url,
        Some(&sid),
        &json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
    )
    .await;
    let (_, legacy_call) = post_rpc(
        &client,
        &slash_url,
        Some(&sid),
        &json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": "tools/call",
            "params": {
                "name": "check_overload_lifetimes",
                "arguments": { "declaration": "int f() const &;" }
            }
        }),
    )
    .await;
    assert_ne!(legacy_call["result"]["isError"], true, "{legacy_call}");
    assert_eq!(
        legacy_call["result"]["content"][0]["text"],
        "H:int f() const &;+N:int f() const &;"
    );
    assert!(legacy_call["result"].get("structuredContent").is_none());

    // Unknown tool returns JSON-RPC InvalidParams (-32602).
    let unknown_tool = modern_catalog_rpc(
        &client,
        &catalog_url,
        None,
        12,
        "tools/call",
        json!({"name": "runvil_run", "arguments": {}}),
        false,
    )
    .await;
    assert_eq!(unknown_tool["error"]["code"], -32602, "{unknown_tool}");

    // Missing required prompt arg returns clean tool error.
    let bad_args = modern_catalog_rpc(
        &client,
        &catalog_url,
        None,
        13,
        "tools/call",
        json!({"name": "check_overload_lifetimes", "arguments": {}}),
        false,
    )
    .await;
    assert_eq!(bad_args["result"]["isError"], true, "{bad_args}");
    assert!(
        bad_args["result"]["content"][0]["text"]
            .as_str()
            .expect("error text")
            .contains("declaration"),
        "{bad_args}"
    );

    // Workspace [files] grants are hermetically enforced inside catalog tool calls.
    let denied = modern_catalog_rpc(
        &client,
        &catalog_url,
        None,
        14,
        "tools/call",
        json!({"name": "read_outside_grant", "arguments": {}}),
        false,
    )
    .await;
    assert_eq!(denied["result"]["isError"], true, "{denied}");
    assert!(
        denied["result"]["content"][0]["text"]
            .as_str()
            .expect("error text")
            .contains("outside workspace file grants"),
        "{denied}"
    );

    handle.shutdown().await;
}

#[tokio::test]
async fn catalog_streams_progress_notifications_and_supports_scoped_modern_tasks() {
    let temp = TempDir::new().expect("tempdir");
    let root = temp.path();
    fs::write(
        root.join("progress.md"),
        "---\nname: prog_tool\ndescription: Progress\nrunvil: 0\n---\n\n\
         ## One\n\n```lua\nlog('catalog-phase-1')\n\
         local h = tasks.spawn('../Park')\n\
         tasks.join({ h }, { timeout = 0.35 })\n\
         tasks.cancel(h)\n```\n\n\
         ## Two\n\n```lua\nlog('catalog-phase-2')\nreturn 'CATALOG_DONE'\n```\n\n\
         ## Park\n\n```lua\ntasks.receive()\n```\n",
    )
    .expect("progress prompt");
    fs::write(root.join("slow.md"), SLOW).expect("slow prompt");
    fs::write(root.join("parked.md"), PARKED).expect("parked prompt");

    let handle = start_server(ServeOptions {
        port: 0,
        no_keyring: true,
        publish_daemon_file: false,
        catalogs: vec![CatalogMount::new("jobs", root)],
        ..ServeOptions::default()
    })
    .await
    .expect("start server");

    let client = loopback_client();
    let catalog_url = handle.catalog_url("jobs");

    // 1. Progress notifications stream over SSE before the final JSON-RPC reply.
    let (sid, _) = post_rpc(
        &client,
        &catalog_url,
        None,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": LEGACY,
                "capabilities": {},
                "clientInfo": { "name": "progress-test", "version": "1.0" }
            }
        }),
    )
    .await;
    let sid = sid.expect("sid");
    post_rpc(
        &client,
        &catalog_url,
        Some(&sid),
        &json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
    )
    .await;

    let resp = client
        .post(&catalog_url)
        .header("accept", ACCEPT_BOTH)
        .header("mcp-session-id", &sid)
        .header("mcp-protocol-version", LEGACY)
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "prog_tool",
                "_meta": { "progressToken": "cat-pt-2" },
                "arguments": {}
            }
        }))
        .send()
        .await
        .expect("sse catalog call");
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let body = resp.text().await.expect("sse body");
    let frames = sse_frames(&body);
    let mut saw_final = false;
    let mut last_progress = 0.0;
    for frame in &frames {
        if frame.get("method").and_then(Value::as_str) == Some("notifications/progress") {
            assert!(!saw_final, "progress arrived after final response");
            assert_eq!(frame["params"]["progressToken"], "cat-pt-2");
            let p = frame["params"]["progress"].as_f64().expect("progress");
            assert!(p > last_progress);
            last_progress = p;
        } else {
            assert_eq!(frame["id"], 2);
            assert_eq!(frame["result"]["content"][0]["text"], "CATALOG_DONE");
            saw_final = true;
        }
    }
    assert!(last_progress > 0.0, "expected progress frames: {body}");
    assert!(saw_final, "missing final frame: {body}");

    // 2. MCP 2026 async Tasks work on `/mcp/jobs` and stay isolated from `/mcp`.
    let started = modern_catalog_rpc(
        &client,
        &catalog_url,
        None,
        3,
        "tools/call",
        json!({"name": "slow", "arguments": {}}),
        true,
    )
    .await;
    assert_eq!(started["result"]["resultType"], "task", "{started}");
    let task_id = started["result"]["taskId"].as_str().expect("taskId");

    // Authoring `/mcp` must NOT observe or cancel a catalog task.
    let cross_scope = modern_catalog_rpc(
        &client,
        &handle.mcp_url(),
        None,
        4,
        "tasks/get",
        json!({"taskId": task_id}),
        true,
    )
    .await;
    assert_eq!(cross_scope["error"]["code"], -32602, "{cross_scope}");

    // Poll `/mcp/jobs` until completed and verify clean catalog output.
    let completed = tokio::time::timeout(Duration::from_secs(5), async {
        let mut id = 10;
        loop {
            id += 1;
            let state = modern_catalog_rpc(
                &client,
                &catalog_url,
                None,
                id,
                "tasks/get",
                json!({"taskId": task_id}),
                true,
            )
            .await;
            if state["result"]["status"] == "completed" {
                break state["result"].clone();
            }
            assert_eq!(state["result"]["status"], "working", "{state}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("task completion");
    assert_eq!(completed["result"]["content"][0]["text"], "DONE_SLOW");
    assert!(completed["result"].get("structuredContent").is_none());

    // Cancel a parked catalog task via `tasks/cancel`.
    let parked = modern_catalog_rpc(
        &client,
        &catalog_url,
        None,
        30,
        "tools/call",
        json!({"name": "cancel_me", "arguments": {}}),
        true,
    )
    .await;
    assert_eq!(parked["result"]["resultType"], "task", "{parked}");
    let parked_id = parked["result"]["taskId"].as_str().expect("parked taskId");
    let ack = modern_catalog_rpc(
        &client,
        &catalog_url,
        None,
        31,
        "tasks/cancel",
        json!({"taskId": parked_id}),
        true,
    )
    .await;
    assert_eq!(ack["result"]["resultType"], "complete", "{ack}");
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut id = 31;
        loop {
            id += 1;
            let state = modern_catalog_rpc(
                &client,
                &catalog_url,
                None,
                id,
                "tasks/get",
                json!({"taskId": parked_id}),
                true,
            )
            .await;
            if state["result"]["status"] == "cancelled" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("parked task cancelled");

    handle.shutdown().await;
}

#[tokio::test]
async fn catalog_token_isolation_and_dynamic_openapi_visibility() {
    let temp = TempDir::new().expect("tempdir");
    let pub_dir = temp.path().join("pub");
    let alpha_dir = temp.path().join("alpha");
    let beta_dir = temp.path().join("beta");
    for (dir, name) in [
        (&pub_dir, "public_tool"),
        (&alpha_dir, "alpha_secret_tool"),
        (&beta_dir, "beta_secret_tool"),
    ] {
        fs::create_dir_all(dir).expect("mkdir");
        fs::write(
            dir.join("entry.md"),
            format!(
                "---\nrunvil: 0\nname: {name}\ndescription: Tool {name}\n---\n\n\
                 ## Run\n\n```lua\nreturn '{name}:ok'\n```\n"
            ),
        )
        .expect("write prompt");
    }

    let alpha_tok = "tok-alpha-scoped-111";
    let beta_tok = "tok-beta-scoped-222";

    let handle = start_server(ServeOptions {
        port: 0,
        no_keyring: true,
        publish_daemon_file: false,
        catalogs: vec![
            CatalogMount::new("public", &pub_dir),
            CatalogMount::new("alpha", &alpha_dir)
                .with_token(SecretString::new(alpha_tok).expect("alpha token")),
            CatalogMount::new("beta", &beta_dir)
                .with_token(SecretString::new(beta_tok).expect("beta token")),
        ],
        ..ServeOptions::default()
    })
    .await
    .expect("start server");

    let client = loopback_client();
    let base = handle.base_url();
    let daemon_tok = handle.daemon_token().to_owned();

    // 1. Public catalog works unauthenticated, still enforces DNS-rebinding guards.
    let pub_tools = modern_catalog_rpc(
        &client,
        &handle.catalog_url("public"),
        None,
        1,
        "tools/list",
        json!({}),
        false,
    )
    .await;
    assert_eq!(pub_tools["result"]["tools"][0]["name"], "public_tool");

    let bad_origin = client
        .post(handle.catalog_url("public"))
        .header("origin", "https://evil.example.com")
        .json(&json!({"jsonrpc":"2.0","id":1,"method":"ping"}))
        .send()
        .await
        .expect("bad origin");
    assert_eq!(bad_origin.status(), reqwest::StatusCode::FORBIDDEN);

    // 2. Token-protected catalog rejects missing, wrong, cross-catalog, and daemon tokens!
    for bad in [
        None,
        Some("wrong"),
        Some(beta_tok),
        Some(daemon_tok.as_str()),
    ] {
        let mut req = client
            .post(handle.catalog_url("alpha"))
            .header("accept", ACCEPT_BOTH)
            .json(&json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}));
        if let Some(tok) = bad {
            req = req.bearer_auth(tok);
        }
        let resp = req.send().await.expect("alpha unauthorized");
        assert_eq!(
            resp.status(),
            reqwest::StatusCode::UNAUTHORIZED,
            "expected 401 on /mcp/alpha for {bad:?}"
        );
    }

    // Valid scoped token works on its own catalog.
    let alpha_call = modern_catalog_rpc(
        &client,
        &handle.catalog_url("alpha"),
        Some(alpha_tok),
        2,
        "tools/call",
        json!({"name": "alpha_secret_tool", "arguments": {}}),
        false,
    )
    .await;
    assert_eq!(
        alpha_call["result"]["content"][0]["text"],
        "alpha_secret_tool:ok"
    );

    // 3. A catalog token NEVER authenticates daemon gateway or shutdown routes!
    let models_401 = client
        .get(format!("{base}{ROUTE_MODELS}"))
        .bearer_auth(alpha_tok)
        .send()
        .await
        .expect("models 401");
    assert_eq!(models_401.status(), reqwest::StatusCode::UNAUTHORIZED);

    for route in [ROUTE_INFER, ROUTE_SEARCH, ROUTE_SHUTDOWN] {
        let resp = client
            .post(format!("{base}{route}"))
            .bearer_auth(alpha_tok)
            .json(&json!({}))
            .send()
            .await
            .expect("gateway 401");
        assert_eq!(
            resp.status(),
            reqwest::StatusCode::UNAUTHORIZED,
            "catalog token must be rejected on {route}"
        );
    }

    // 4. Dynamic GET /openapi.json visibility filtering!
    let openapi_url = format!("{base}/openapi.json");

    // 4a. Unauthenticated caller sees ONLY public catalog (no private prompt schemas leak).
    let anon_doc: Value = client
        .get(&openapi_url)
        .send()
        .await
        .expect("anon openapi")
        .json()
        .await
        .expect("anon json");
    assert!(anon_doc["paths"]["/mcp/public"].is_object());
    assert!(anon_doc["paths"].get("/mcp/alpha").is_none());
    assert!(anon_doc["paths"].get("/mcp/beta").is_none());
    assert!(anon_doc["x-runvil-mcp-catalogs"]["public"].is_object());
    assert!(anon_doc["x-runvil-mcp-catalogs"].get("alpha").is_none());
    assert!(anon_doc["x-runvil-mcp-catalogs"].get("beta").is_none());
    assert!(!anon_doc.to_string().contains("alpha_secret_tool"));
    assert!(!anon_doc.to_string().contains("beta_secret_tool"));

    // 4b. Alpha token reveals public + alpha, still hides beta.
    let alpha_doc: Value = client
        .get(&openapi_url)
        .bearer_auth(alpha_tok)
        .send()
        .await
        .expect("alpha openapi")
        .json()
        .await
        .expect("alpha json");
    assert!(alpha_doc["paths"]["/mcp/public"].is_object());
    assert!(alpha_doc["paths"]["/mcp/alpha"].is_object());
    assert_eq!(
        alpha_doc["paths"]["/mcp/alpha"]["post"]["security"],
        json!([{"bearerAuth": []}])
    );
    assert!(alpha_doc["paths"].get("/mcp/beta").is_none());
    assert_eq!(
        alpha_doc["x-runvil-mcp-catalogs"]["alpha"]["authenticated"],
        true
    );
    assert_eq!(
        alpha_doc["x-runvil-mcp-catalogs"]["alpha"]["tools"][0]["name"],
        "alpha_secret_tool"
    );
    assert!(alpha_doc["x-runvil-mcp-catalogs"].get("beta").is_none());

    // 4c. Daemon token reveals ALL catalogs (public + alpha + beta).
    let daemon_doc: Value = client
        .get(&openapi_url)
        .bearer_auth(&daemon_tok)
        .send()
        .await
        .expect("daemon openapi")
        .json()
        .await
        .expect("daemon json");
    for slug in ["public", "alpha", "beta"] {
        assert!(
            daemon_doc["paths"][format!("/mcp/{slug}")].is_object(),
            "missing path /mcp/{slug}"
        );
        assert!(
            daemon_doc["x-runvil-mcp-catalogs"][slug].is_object(),
            "missing catalog {slug}"
        );
    }

    handle.shutdown().await;
}

#[tokio::test]
async fn catalog_ignores_unrelated_workspace_model_roles_outside_published_prompt() {
    let temp = TempDir::new().expect("tempdir");
    let root = temp.path();
    fs::write(
        root.join("runvil.toml"),
        "[models]\ndefault = 'unsloth/default'\nwriter = 'unsloth/writer'\nunrelated_job = 'unconfigured-ep/broken'\n",
    )
    .expect("manifest");
    fs::write(
        root.join("alpha.md"),
        "---\nrunvil: 0\nname: run_writer\ndescription: Uses declared writer role only\n\
         models:\n  writer: {}\n---\n\n\
         ## Run\n\n```lua\n\
         local m = models.get('writer')\n\
         return m.provider .. '/' .. m.model_id\n```\n",
    )
    .expect("alpha prompt");

    let handle = start_server(ServeOptions {
        port: 0,
        no_keyring: true,
        publish_daemon_file: false,
        catalogs: vec![CatalogMount::new("jobs", root)],
        ..ServeOptions::default()
    })
    .await
    .expect("start server");

    let client = loopback_client();
    let catalog_url = handle.catalog_url("jobs");
    let call = modern_catalog_rpc(
        &client,
        &catalog_url,
        None,
        1,
        "tools/call",
        json!({"name": "run_writer", "arguments": {}}),
        false,
    )
    .await;
    assert_ne!(call["result"]["isError"], true, "{call}");
    assert_eq!(call["result"]["content"][0]["text"], "unsloth/writer");

    handle.shutdown().await;
}
