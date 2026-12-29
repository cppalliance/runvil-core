use runvil_types::{
    ErrorCode, ErrorFact, ToolCall, ToolDescriptor, ToolExecutor, ToolId, ToolOutputTrust,
    ToolReplyPart,
};
use serde_json::{Value, json};

use crate::{DiscoveryTool, OfferMode, Resolution, ToolSet};

fn tool(id: &str) -> ToolDescriptor {
    ToolId::parse(id)
        .expect("fixture id")
        .into_tool_info(format!("{id} tool"), json!({ "type": "object" }))
}

fn client_call(id: &str, name: &str, args: Value) -> ToolCall {
    ToolCall::from_parts(id, name, args).expect("valid client call")
}

fn sited(set: &[crate::BoundTool]) -> Vec<String> {
    set.iter()
        .map(|bound| format!("{}={}", bound.wire_name(), bound.id()))
        .collect()
}

#[test]
fn static_precedence_and_deduplication_preserve_offer_order() {
    let mut builder = ToolSet::builder();
    builder.offer(tool("kit/b"), OfferMode::Static);
    builder.offer(
        tool("kit/b").with_description("duplicate"),
        OfferMode::Static,
    );
    builder.offer(tool("web/fetch"), OfferMode::Static);
    builder.offer(tool("web/fetch"), OfferMode::Dynamic);
    builder.offer(tool("gh/one"), OfferMode::Dynamic);
    builder.offer(tool("gh/one").with_description("dup"), OfferMode::Dynamic);
    let set = builder.build().expect("valid set");

    assert_eq!(
        sited(set.static_set()),
        [
            "kit_b=kit/b",
            "web_fetch=web/fetch",
            "GetDynamicTools=dynamic/search",
            "CallDynamicTool=dynamic/call",
        ]
    );
    assert_eq!(set.static_set()[0].description(), "kit/b tool");
    assert_eq!(sited(set.dynamic_set()), ["gh_one=gh/one"]);
    assert_eq!(set.dynamic_set()[0].description(), "gh/one tool");
    assert_eq!(
        set.offers()
            .iter()
            .map(|offer| offer.name.as_str())
            .collect::<Vec<_>>(),
        ["kit_b", "web_fetch", "GetDynamicTools", "CallDynamicTool"]
    );
}

#[test]
fn discovery_tools_join_static_set_only_when_dynamic_set_keeps_a_tool() {
    let mut empty_dyn = ToolSet::builder();
    empty_dyn.offer(tool("web/fetch"), OfferMode::Static);
    let none = empty_dyn.build().expect("valid");
    assert_eq!(sited(none.static_set()), ["web_fetch=web/fetch"]);

    let mut shadowed = ToolSet::builder();
    shadowed.offer(tool("web/fetch"), OfferMode::Static);
    shadowed.offer(tool("web/fetch"), OfferMode::Dynamic);
    let emptied = shadowed.build().expect("valid");
    assert_eq!(sited(emptied.static_set()), ["web_fetch=web/fetch"]);
    assert!(emptied.dynamic_set().is_empty());

    let mut active = ToolSet::builder();
    active.offer(tool("web/fetch"), OfferMode::Static);
    active.offer(tool("web/search"), OfferMode::Dynamic);
    active.offer(tool("gh/one"), OfferMode::Dynamic);
    let with_dyn = active.build().expect("valid");
    let search = &with_dyn.static_set()[1];
    assert!(
        search.description().ends_with(" (gh_one, web_search)"),
        "{}",
        search.description()
    );
    let call = &with_dyn.static_set()[2];
    assert_eq!(call.schema()["required"], json!(["toolName"]));
    assert!(search.schema().get("required").is_none());
}

#[test]
fn search_description_lists_at_most_one_hundred_names() {
    let build_desc = |count: usize| {
        let mut builder = ToolSet::builder();
        for n in (0..count).rev() {
            let name = format!("t{n:03}");
            builder.offer(
                ToolDescriptor::new(name.clone(), "desc", json!({ "type": "object" }))
                    .with_pack("adhoc")
                    .with_wire_name(name),
                OfferMode::Dynamic,
            );
        }
        builder.build().expect("valid").static_set()[0]
            .description()
            .to_owned()
    };
    let hundred_names: Vec<String> = (0..100).map(|n| format!("t{n:03}")).collect();
    assert!(build_desc(100).ends_with(&format!(" ({})", hundred_names.join(", "))));
    assert!(build_desc(102).ends_with(&format!(
        " ({}, and 2 more; call GetDynamicTools to search)",
        hundred_names.join(", ")
    )));
}

#[test]
fn wire_name_clashes_and_discovery_names_follow_scope_rules() {
    let mut within = ToolSet::builder();
    within.offer(tool("dup/a/b"), OfferMode::Static);
    within.offer(tool("dup/a.b"), OfferMode::Static);
    let err = within.build().expect_err("clash within set");
    assert_eq!(err.code, ErrorCode::ToolSetsInvalid);
    assert_eq!(
        err.to_string(),
        "the tools dup/a/b of the dup Pack in the Static Set and dup/a.b of the dup Pack in \
         the Static Set share the wire name \"dup_a_b\", and a wire name names one tool \
         across a section's Static Set and Dynamic Set; offer only one of them"
    );

    let mut across = ToolSet::builder();
    across.offer(
        tool("adhoc/web_search").with_wire_name("web_search"),
        OfferMode::Static,
    );
    across.offer(tool("web/search"), OfferMode::Dynamic);
    let err = across.build().expect_err("clash across sets");
    assert_eq!(err.code, ErrorCode::ToolSetsInvalid);
    assert!(err.to_string().contains("Static Set"));
    assert!(err.to_string().contains("Dynamic Set"));

    // Without any Dynamic Set tools, the discovery wire names are free.
    let taker = tool("web/discover").with_wire_name("GetDynamicTools");
    let mut no_dyn = ToolSet::builder();
    no_dyn.offer(taker.clone(), OfferMode::Static);
    no_dyn.build().expect("free without dynamic tools");

    let mut with_dyn = ToolSet::builder();
    with_dyn.offer(taker, OfferMode::Static);
    with_dyn.offer(tool("web/search"), OfferMode::Dynamic);
    let err = with_dyn.build().expect_err("clashes with dynamic/search");
    assert_eq!(err.code, ErrorCode::ToolSetsInvalid);
    assert!(err.to_string().contains("dynamic/search"));
}

#[test]
fn invalid_identities_reserved_dynamic_pack_and_bad_schemas_fail() {
    let mut missing_pack = ToolSet::builder();
    missing_pack.offer(
        ToolDescriptor::new("read", "Read", json!({ "type": "object" })),
        OfferMode::Static,
    );
    assert_eq!(
        missing_pack.build().expect_err("missing pack").code,
        ErrorCode::ToolSetsInvalid
    );

    let mut reserved = ToolSet::builder();
    reserved.offer(tool("dynamic/custom"), OfferMode::Static);
    assert_eq!(
        reserved.build().expect_err("reserved dynamic pack").code,
        ErrorCode::ToolSetsInvalid
    );

    let mut bad_wire = ToolSet::builder();
    bad_wire.offer(tool("9lives/fetch"), OfferMode::Static);
    let err = bad_wire.build().expect_err("leading digit");
    assert_eq!(err.code, ErrorCode::ToolSchemaInvalid);
    assert_eq!(
        err.facts.get(&ErrorFact::Name),
        Some(&json!("9lives_fetch"))
    );

    let mut bad_schema = ToolSet::builder();
    bad_schema.offer(
        ToolId::parse("tools/shape")
            .expect("valid")
            .into_tool_info("shape", json!("scalar")),
        OfferMode::Dynamic,
    );
    let err = bad_schema.build().expect_err("non-object schema");
    assert_eq!(err.code, ErrorCode::ToolSchemaInvalid);
    assert_eq!(err.facts.get(&ErrorFact::Name), Some(&json!("tools_shape")));
}

#[test]
fn resolve_handles_static_search_dynamic_refusal_unbound_and_provider_calls() {
    let long_desc = "a".repeat(250);
    let mut builder = ToolSet::builder();
    builder.offer(tool("tools/echo"), OfferMode::Static);
    builder.offer(
        tool("tools/lookup").with_description(&long_desc),
        OfferMode::Dynamic,
    );
    let set = builder.build().expect("valid");

    // Static invocation.
    match set
        .resolve(client_call("c1", "tools_echo", json!({ "v": 1 })))
        .expect("ok")
    {
        Resolution::Invoke(inv) => {
            assert_eq!(inv.binding.id().to_string(), "tools/echo");
            assert_eq!(inv.call.id, "c1");
            assert_eq!(inv.call.name, "tools_echo");
            assert_eq!(inv.call.arguments["v"], json!(1));
        }
        other => panic!("expected static invoke, got {other:?}"),
    }

    // List all truncates description at 200 chars and omits inputSchema.
    match set
        .resolve(client_call("c2", "GetDynamicTools", json!({})))
        .expect("ok")
    {
        Resolution::Reply(reply) => {
            assert!(!reply.is_error);
            assert_eq!(reply.counted_id, "dynamic/search");
            assert_eq!(reply.output.trust(), ToolOutputTrust::Untrusted);
            let parsed: Value = serde_json::from_str(reply.output.text()).expect("json");
            let desc = parsed[0]["description"].as_str().expect("string");
            assert!(desc.ends_with("... [truncated]"));
            assert_eq!(desc.chars().count(), 200 + "... [truncated]".len());
            assert!(parsed[0].get("inputSchema").is_none());
        }
        other => panic!("expected listing, got {other:?}"),
    }

    // Single toolName lookup keeps full description and includes inputSchema.
    match set
        .resolve(client_call(
            "c3",
            "GetDynamicTools",
            json!({ "toolName": "tools_lookup" }),
        ))
        .expect("ok")
    {
        Resolution::Reply(reply) => {
            let parsed: Value = serde_json::from_str(reply.output.text()).expect("json");
            assert_eq!(parsed["description"].as_str(), Some(long_desc.as_str()));
            assert_eq!(parsed["inputSchema"], json!({ "type": "object" }));
        }
        other => panic!("expected single lookup, got {other:?}"),
    }

    // CallDynamicTool reaches dynamic target and preserves outer call_id.
    let call_dyn = client_call(
        "c4",
        "CallDynamicTool",
        json!({ "toolName": "tools_lookup", "arguments": { "q": "rust" } }),
    );
    assert_eq!(
        set.dynamic_target(&call_dyn).map(|b| b.id().to_string()),
        Some("tools/lookup".to_owned())
    );
    match set.resolve(call_dyn).expect("ok") {
        Resolution::Invoke(inv) => {
            assert_eq!(inv.binding.id().to_string(), "tools/lookup");
            assert_eq!(inv.call.id, "c4");
            assert_eq!(inv.call.name, "tools_lookup");
            assert_eq!(inv.call.arguments["q"], json!("rust"));
        }
        other => panic!("expected dynamic invoke, got {other:?}"),
    }

    // Direct call to dynamic tool produces a trusted refusal counted under dynamic/call.
    match set
        .resolve(client_call("c5", "tools_lookup", json!({})))
        .expect("ok")
    {
        Resolution::Reply(reply) => {
            assert!(reply.is_error);
            assert_eq!(reply.counted_id, "dynamic/call");
            assert_eq!(reply.binding.id().to_string(), "tools/lookup");
            assert_eq!(reply.output.trust(), ToolOutputTrust::Trusted);
            let converted = reply.into_reply();
            assert_eq!(converted.call_id, "c5");
            assert!(converted.is_error);
            assert!(matches!(
                converted.content.as_slice(),
                [ToolReplyPart::Text { text }] if text.contains("CallDynamicTool")
            ));
        }
        other => panic!("expected refusal, got {other:?}"),
    }

    // Unknown wire name yields Unbound.
    match set
        .resolve(client_call("c6", "hallucinated", json!({})))
        .expect("ok")
    {
        Resolution::Unbound(call) => {
            assert_eq!(call.id, "c6");
            assert_eq!(call.name, "hallucinated");
        }
        other => panic!("expected unbound, got {other:?}"),
    }

    // Provider-executed calls are rejected with InvalidValue.
    let provider_call =
        client_call("c7", "tools_echo", json!({})).with_executor(ToolExecutor::Provider);
    let err = set
        .resolve(provider_call)
        .expect_err("provider call rejected");
    assert_eq!(err.code, ErrorCode::InvalidValue);
}

#[test]
fn discovery_refusals_and_regex_limits_match_contract() {
    let mut builder = ToolSet::builder();
    builder.offer(tool("tools/echo"), OfferMode::Static);
    builder.offer(tool("tools/lookup"), OfferMode::Dynamic);
    let set = builder.build().expect("valid");

    let overlong = "a".repeat(257);
    for (name, args, expected) in [
        (
            "GetDynamicTools",
            json!({ "toolName": "nope" }),
            "GetDynamicTools: no dynamic tool is named \"nope\"; call GetDynamicTools with a \
             pattern or no arguments to find the names",
        ),
        (
            "GetDynamicTools",
            json!({ "toolName": "tools_echo" }),
            "GetDynamicTools: \"tools_echo\" is in your tool list, not a dynamic tool; call it \
             directly",
        ),
        (
            "GetDynamicTools",
            json!({ "pattern": overlong }),
            "GetDynamicTools: pattern is 257 characters, over the limit of 256; shorten it",
        ),
        (
            "GetDynamicTools",
            json!({ "pattern": "(" }),
            "GetDynamicTools: pattern \"(\" is not a valid regex: unclosed group; fix it, or \
             omit it to list every tool",
        ),
        (
            "CallDynamicTool",
            json!({}),
            "CallDynamicTool: toolName is required; pass a name from GetDynamicTools",
        ),
        (
            "CallDynamicTool",
            json!({ "toolName": "tools_lookup", "arguments": "bad" }),
            "CallDynamicTool: arguments must be an object of the tool's arguments, got string",
        ),
    ] {
        match set.resolve(client_call("c", name, args)).expect("ok") {
            Resolution::Reply(reply) => {
                assert!(reply.is_error);
                assert_eq!(reply.output.trust(), ToolOutputTrust::Trusted);
                assert_eq!(reply.output.text(), expected);
            }
            other => panic!("expected refusal for {name}, got {other:?}"),
        }
    }

    // Oversized compiled regex fails safely as a trusted refusal.
    match set
        .resolve(client_call(
            "c_big",
            "GetDynamicTools",
            json!({ "pattern": "a{100}{100}" }),
        ))
        .expect("ok")
    {
        Resolution::Reply(reply) => {
            assert!(reply.is_error);
            assert!(reply.output.text().contains("not a valid regex"));
        }
        other => panic!("expected regex size refusal, got {other:?}"),
    }
}

#[test]
fn discovery_tool_ids_stay_under_a_reserved_pack() {
    for tool in DiscoveryTool::ALL {
        let id = ToolId::parse(tool.id()).expect("valid discovery id");
        assert!(runvil_types::is_reserved_pack_id(&id.pack()));
        assert_eq!(DiscoveryTool::of(&id), Some(tool));
    }
}
