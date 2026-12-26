//! The Pack's two tools and the listing `get_dynamic_tools` answers: its
//! three shapes, each server's status, and the errors a model reads.

use std::time::Duration;

use runvil_types::{ErrorCode, ToolOutputTrust};
use serde_json::{Value, json};

use crate::fixture::Fixture;
use crate::support::{
    SECRET, Silent, call, invoke, invoke_as_script, list, pack_over, ready, ready_github, remote,
    settled,
};

fn named_tools() -> Value {
    json!([
        { "tool": "Echo", "description": "Echoes its arguments." },
        { "tool": "fail", "description": "Always fails." },
        { "tool": "hang", "description": "Never answers." },
    ])
}

#[tokio::test(flavor = "multi_thread")]
async fn the_pack_offers_two_tools_under_its_name_and_is_ready_while_a_server_loads() {
    let silent = Silent::start().await;
    let pack = pack_over(json!({ "slow": { "url": silent.url } }));

    let tools = pack.tools();
    let ids: Vec<String> = tools
        .iter()
        .map(|t| t.qualified_name().into_owned())
        .collect();
    assert_eq!(ids, ["mcp/get_dynamic_tools", "mcp/call_dynamic_tool"]);
    assert_eq!(
        tools[0].description,
        "List the tools of the configured MCP servers. With no arguments, list each server's \
         namespace, status, and tool names; with namespace, that server's tools and their input \
         schemas; with namespace and toolName, one tool."
    );
    assert_eq!(
        tools[1].description,
        "Call a tool of a configured MCP server by namespace and toolName, with arguments as a \
         JSON object that matches the tool's input schema. List the servers' tools first to see it."
    );
    assert_eq!(
        tools[1].input_schema["required"],
        json!(["namespace", "toolName"])
    );
    tokio::time::timeout(Duration::from_secs(1), pack.ready())
        .await
        .expect("ready answers at once")
        .expect("ready is Ok while a server is still connecting");
    assert_eq!(
        list(&pack, json!({})).await,
        json!({ "namespaces": [{ "namespace": "slow", "status": "loading" }] })
    );

    for config in [Value::Null, json!({})] {
        let empty = pack_over(config);
        assert_eq!(list(&empty, json!({})).await, json!({ "namespaces": [] }));
        assert_eq!(empty.tools().len(), 2);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn listing_shapes_for_all_namespaces_one_namespace_one_tool_and_script_caller_match() {
    let (_fixture, pack) = ready_github().await;
    let schema = json!({ "type": "object" });

    assert_eq!(
        list(&pack, json!({})).await,
        json!({ "namespaces": [{ "namespace": "GitHub", "status": "ready", "tools": named_tools() }] })
    );

    let output = invoke_as_script(&pack, "get_dynamic_tools", Value::Null)
        .await
        .expect("the listing answers");
    assert_eq!(output.trust(), ToolOutputTrust::Untrusted);
    let listing: Value = serde_json::from_str(output.text()).expect("the listing is JSON");
    assert_eq!(listing, list(&pack, json!({})).await);

    assert_eq!(
        list(&pack, json!({ "namespace": "GitHub" })).await,
        json!({
            "namespace": "GitHub",
            "status": "ready",
            "tools": [
                { "tool": "Echo", "description": "Echoes its arguments.", "inputSchema": schema },
                { "tool": "fail", "description": "Always fails.", "inputSchema": schema },
                { "tool": "hang", "description": "Never answers.", "inputSchema": schema },
            ]
        })
    );
    assert_eq!(
        list(&pack, json!({ "namespace": "GitHub", "toolName": "Echo" })).await,
        json!({
            "namespace": "GitHub",
            "tool": "Echo",
            "description": "Echoes its arguments.",
            "inputSchema": schema
        })
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn duplicate_names_fail_only_that_namespace_until_a_complete_retry() {
    let bad = Fixture::start().await;
    bad.set_last_page(&["Echo"]);
    let good = Fixture::start().await;
    let pack = pack_over(json!({
        "working": remote(&good, &json!({})),
        "broken": remote(&bad, &json!({})),
    }));
    ready(&pack, "working").await;
    let failed = settled(&pack, "broken").await;
    assert_eq!(failed["status"], "error", "{failed}");
    assert!(
        failed["reason"]
            .as_str()
            .expect("reason")
            .contains("duplicate tool name")
    );
    assert!(failed.get("tools").is_none());
    assert_eq!(
        list(&pack, json!({"namespace":"broken", "toolName":"Echo"})).await,
        failed
    );
    let summary = list(&pack, json!({})).await;
    assert_eq!(summary["namespaces"][0], failed);
    assert_eq!(summary["namespaces"][1]["tools"], named_tools());
    let err = call(&pack, "broken", "Echo", json!({}))
        .await
        .expect_err("unavailable");
    assert_eq!(err.code, ErrorCode::ToolOther);
    assert!(!bad.methods().iter().any(|m| m == "tools/call"));
    call(&pack, "working", "Echo", json!({}))
        .await
        .expect("sibling works");

    bad.set_last_page(&["echo", "Alpha"]);
    let full = ready(&pack, "broken").await;
    let summary = list(&pack, json!({})).await;
    for entry in [&full, &summary["namespaces"][0]] {
        let names: Vec<_> = entry["tools"]
            .as_array()
            .expect("tools")
            .iter()
            .map(|tool| tool["tool"].as_str().expect("tool name"))
            .collect();
        assert_eq!(names, ["Echo", "fail", "echo", "Alpha"]);
    }
    assert!(bad.methods().iter().filter(|m| *m == "initialize").count() >= 2);
}

#[tokio::test]
async fn duplicate_names_on_one_page_also_fail_startup() {
    let fixture = Fixture::start().await;
    fixture.set_last_page(&["same", "same"]);
    let pack = pack_over(json!({"remote": remote(&fixture, &json!({}))}));
    let failed = settled(&pack, "remote").await;
    assert_eq!(failed["status"], "error", "{failed}");
    assert!(
        failed["reason"]
            .as_str()
            .expect("reason")
            .contains("duplicate tool name")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn bad_entries_beside_a_remote_one_are_error_namespaces_and_the_remote_still_connects() {
    let fixture = Fixture::start().await;
    let pack = pack_over(json!({
        "local": { "command": "npx", "args": ["-y", "server"], "env": { "KEY": SECRET } },
        "remote": remote(&fixture, &json!({})),
        "unset": { "url": "https://example.test/${env:RUNVIL_TEST_UNSET_VARIABLE_0042}" },
    }));
    ready(&pack, "remote").await;

    let local = json!({
        "namespace": "local",
        "status": "error",
        "reason": "local MCP servers (command) are not supported yet"
    });
    let unset = json!({
        "namespace": "unset",
        "status": "error",
        "reason": "`url` uses ${env:RUNVIL_TEST_UNSET_VARIABLE_0042}, and \
                   RUNVIL_TEST_UNSET_VARIABLE_0042 is not set"
    });
    let listing = list(&pack, json!({})).await;
    assert_eq!(
        listing,
        json!({ "namespaces": [
            local,
            { "namespace": "remote", "status": "ready", "tools": named_tools() },
            unset,
        ] })
    );
    assert!(!listing.to_string().contains(SECRET), "{listing}");
    assert_eq!(list(&pack, json!({ "namespace": "local" })).await, local);
    assert_eq!(
        list(
            &pack,
            json!({ "namespace": "local", "toolName": "anything" })
        )
        .await,
        local
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tool_name_without_a_namespace_an_unknown_namespace_and_an_unknown_tool_are_refused() {
    let (_fixture, pack) = ready_github().await;
    for (args, expected_msg) in [
        (
            json!({ "toolName": "Echo" }),
            Some("`toolName` names a tool of one server, so it needs `namespace` too"),
        ),
        (
            json!({ "namespace": "github" }),
            Some(
                "no configured MCP server has the namespace `github`; call mcp/get_dynamic_tools \
                 with no arguments to list the namespaces",
            ),
        ),
        (
            json!({ "namespace": "GitHub", "toolName": "echo" }),
            Some(
                "the MCP server `GitHub` has no tool `echo`; call mcp/get_dynamic_tools with \
                 namespace `GitHub` to list its tools",
            ),
        ),
        (json!({ "namespace": 1 }), None),
        (json!(["GitHub"]), None),
    ] {
        let error = invoke(&pack, "get_dynamic_tools", args.clone())
            .await
            .expect_err("the listing refuses these arguments");
        assert_eq!(error.code, ErrorCode::ToolInvalidArguments, "{args}");
        if let Some(msg) = expected_msg {
            assert_eq!(error.to_string(), msg, "{args}");
        }
    }
}
