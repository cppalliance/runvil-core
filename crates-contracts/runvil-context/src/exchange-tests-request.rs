//! Request construction and validation.

use std::num::NonZeroU32;

use serde::Serialize;
use serde_json::{Value, json};

use super::*;
use runvil_types::{
    ErrorCode, ErrorFact, ModelBindingOptions, ModelControlSupport, ModelControls, ModelRole,
    ModelTarget, SamplingTemperature, ThinkingEffort, ThinkingRequest, ThinkingSupport,
};

fn assert_json<T: Serialize>(value: &T, expected: &Value) {
    let actual = serde_json::to_value(value).expect("value serializes");
    assert_eq!(&actual, expected);
}

fn json_object() -> Value {
    json!({"type": "object", "properties": {}})
}

fn ctx(window: u32) -> NonZeroU32 {
    NonZeroU32::new(window).expect("test context window is non-zero")
}

fn test_id(name: &str) -> ModelId {
    ModelId::new("test", name).expect("test model alias is valid")
}

fn binding(alias: &str) -> ModelBinding {
    ModelBinding::new(
        ModelTarget::role(ModelRole::new(alias).expect("test role is valid")),
        "a model",
        test_id(alias),
        ModelBindingOptions::new(),
        ctx(8_192),
    )
}

#[test]
fn binding_uses_effective_wire_name_and_validates_tool_schemas() {
    let request = |tools: &[Arc<ToolDescriptor>]| {
        InferenceRequest::from_binding(&binding("m"), vec![SharedItem::user("hi")], tools)
    };
    let custom = Arc::new(
        ToolDescriptor::new("fetch", "Fetch a URL.", json_object())
            .with_pack("web")
            .with_changes_files(true)
            .with_wire_name("WebFetch"),
    );
    let body = request(&[custom]).expect("valid explicit wire name builds");
    assert_json(
        &body.tools()[0],
        &json!({"name":"WebFetch","description":"Fetch a URL.","input_schema":json_object()}),
    );

    let bad_name = Arc::new(ToolDescriptor::new("1search", "d", json_object()));
    let error = request(&[bad_name]).expect_err("invalid effective wire name must fail");
    assert_eq!(error.code, ErrorCode::ToolSchemaInvalid);
    assert_eq!(
        error.facts.get(&ErrorFact::Reason),
        Some(&Value::from("invalid_name"))
    );

    let bad_schema = Arc::new(ToolDescriptor::new("search", "d", json!("scalar")));
    let error = request(&[bad_schema]).expect_err("non-object input_schema must fail");
    assert_eq!(error.code, ErrorCode::ToolSchemaInvalid);
    assert_eq!(
        error.facts.get(&ErrorFact::Reason),
        Some(&Value::from("non_object_schema"))
    );

    let packed = Arc::new(ToolDescriptor::new("fetch", "Fetch.", json_object()).with_pack("web"));
    let colliding = Arc::new(ToolDescriptor::new("web_fetch", "Other.", json_object()));
    let error = request(&[Arc::clone(&packed), colliding])
        .expect_err("duplicate effective wire name must fail");
    assert_eq!(error.code, ErrorCode::ToolSchemaInvalid);
    assert_eq!(
        error.facts.get(&ErrorFact::Name),
        Some(&Value::from("web_fetch"))
    );
    assert_eq!(
        error.facts.get(&ErrorFact::Reason),
        Some(&Value::from("duplicate_name"))
    );

    let disambiguated = Arc::new(
        ToolDescriptor::new("web_fetch", "Other.", json_object()).with_wire_name("DirectWebFetch"),
    );
    let body =
        request(&[packed, disambiguated]).expect("distinct explicit wire_name resolves collision");
    assert_eq!(body.tools()[0].name, "web_fetch");
    assert_eq!(body.tools()[1].name, "DirectWebFetch");
}

#[test]
fn inference_options_and_invocation_builders_read_back_every_field() {
    let bare = ModelBindingOptions::new();
    assert_eq!(bare, ModelBindingOptions::default());
    assert_eq!(
        (bare.temperature, bare.max_tokens, bare.thinking),
        (None, None, None)
    );
    assert_eq!(InferenceOptions::from(&bare), InferenceOptions::default());
    let cap = NonZeroU32::new(256).expect("256 is non-zero");
    let expected_inv = ModelBindingOptions::new()
        .with_temperature(Some(SamplingTemperature::new(0.2).expect("0.2 is valid")))
        .with_max_tokens(Some(cap))
        .with_thinking(Some(true));
    let bound = binding("analyst")
        .with_invocation(expected_inv.clone())
        .with_catalog_info(ModelDescriptor::new(
            test_id("analyst"),
            "",
            ctx(8192),
            ThinkingSupport::Switchable,
        ));
    let set = InferenceRequest::from_binding(&bound, vec![SharedItem::user("hello")], &[])
        .expect("binding");
    assert_eq!(set.model(), bound.id());
    assert_eq!(set.options().temperature, expected_inv.temperature);
    assert_eq!(set.options().max_tokens, expected_inv.max_tokens);
    assert_eq!(set.options().thinking, Some(ThinkingRequest::Enabled));
    let error = set.clone().with_model(test_id("picked")).unwrap_err();
    assert_eq!(error.facts[&ErrorFact::Reason], "requirement_conflict");
    let requested = set.requested_options().clone();
    let picked = set
        .with_options(requested)
        .with_model(test_id("picked"))
        .unwrap();
    assert_eq!(picked.model().name(), "picked");
    assert_eq!(
        picked.options().temperature.map(SamplingTemperature::get),
        Some(0.2)
    );
    assert_eq!(picked.options().max_tokens, Some(cap));
    assert_eq!(
        InferenceOptions::from(&expected_inv.with_thinking(Some(false))).thinking,
        Some(ThinkingRequest::Disabled)
    );
}

#[test]
fn retargeting_preserves_messages_and_options() {
    let local = ModelId::new("first", "analyst").unwrap();
    let other = ModelId::new("second", "analyst").unwrap();
    let request = InferenceRequest::prompt(local, "hi").with_options(InferenceOptions {
        temperature: Some(SamplingTemperature::new(0.2).unwrap()),
        max_tokens: NonZeroU32::new(128),
        thinking: Some(ThinkingRequest::Adaptive),
        ..InferenceOptions::default()
    });
    let next = request.clone().with_model(other.clone()).unwrap();
    assert_eq!(next.model(), &other);
    assert_eq!(next.messages(), request.messages());
    assert_eq!(next.options(), request.options());
}

#[test]
fn invalid_messages_are_rejected_on_decode() {
    for invalid in [
        json!("hi"),
        json!({"blocks":[]}),
        json!({"role":"user","blocks":[]}),
        json!({"role":"user","content":"old"}),
    ] {
        assert!(serde_json::from_value::<SharedItem>(invalid).is_err());
    }
}

#[test]
fn history_requires_exact_local_results_but_allows_reused_ids_in_later_turns() {
    let call = ToolCall::from_parts("a", "echo", json!({})).expect("valid call");
    let assistant = SharedItem::new(
        MessageRole::Assistant,
        vec![MessageBlock::tool_call(call.clone())],
    );
    let answer = SharedItem::tool("a", "42");
    let build = |messages| {
        InferenceRequest::new(test_id("m"), messages, vec![], InferenceOptions::default())
    };
    let provider = SharedItem::new(
        MessageRole::Assistant,
        vec![MessageBlock::tool_call(
            call.with_executor(ToolExecutor::Provider),
        )],
    );
    for messages in [
        vec![answer.clone()],
        vec![assistant.clone()],
        vec![assistant.clone(), SharedItem::tool("other", "42")],
        vec![assistant.clone(), answer.clone(), answer.clone()],
        vec![
            assistant.clone(),
            SharedItem::user("interrupted"),
            answer.clone(),
        ],
        vec![assistant.clone(), assistant.clone(), answer.clone()],
        vec![provider, answer.clone()],
        vec![SharedItem::text(MessageRole::Tool, "missing call id")],
        vec![SharedItem::from_blocks(
            MessageRole::User,
            assistant.blocks.clone(),
        )],
    ] {
        assert!(build(messages).is_err());
    }
    let history = vec![assistant.clone(), answer.clone(), assistant, answer];
    let request = build(history.clone()).expect("ids are scoped to one exchange");
    assert_eq!(request.messages(), history);
}

#[test]
fn resolve_for_shared_reuses_the_descriptor_arc_and_keeps_route_checks() {
    let info = Arc::new(
        ModelDescriptor::new(
            test_id("m"),
            "initial",
            ctx(8_192),
            ThinkingSupport::Switchable,
        )
        .with_effort_levels(vec!["low".into(), "high".into()]),
    );
    let request = InferenceRequest::prompt(test_id("m"), "hi")
        .with_options(InferenceOptions::default().with_effort(ThinkingEffort::Highest));
    let frozen = request
        .resolve_for_shared(&info)
        .expect("shared resolution succeeds");
    assert_eq!(
        frozen.requested_options().effort,
        Some(ThinkingEffort::Highest)
    );
    assert_eq!(frozen.options().effort.as_ref().unwrap().as_str(), "high");
    let saved = Arc::clone(&frozen.frozen.as_ref().expect("frozen").info);
    assert!(Arc::ptr_eq(&saved, &info));

    let mut redescribed = (*info).clone();
    redescribed.description = "updated".into();
    let redescribed = Arc::new(redescribed);
    assert!(frozen.clone().resolve_for_shared(&redescribed).is_ok());

    let changed = Arc::new((*info).clone().with_effort_levels(vec!["low".into()]));
    let err = frozen.resolve_for_shared(&changed).unwrap_err();
    assert_eq!(err.facts[&ErrorFact::Reason], "requirement_conflict");
}

#[test]
fn shared_validation_helpers_match_request_construction() {
    assert!(validate_history(&[SharedItem::user("ok")]).is_ok());
    assert!(validate_history(&[SharedItem::tool("orphan", "val")]).is_err());

    let tool = ToolOffer {
        name: "search".into(),
        description: "Search".into(),
        input_schema: json_object(),
    };
    assert!(validate_tool_offers(std::slice::from_ref(&tool)).is_ok());
    assert!(validate_tool_offers(&[tool.clone(), tool]).is_err());
}

#[test]
fn requests_and_continuations_share_projected_history_and_schemas() -> Result<(), Error> {
    let initial = Projection::from(vec![SharedItem::user("question")]);
    let tools = vec![ToolOffer {
        name: "check".into(),
        description: String::new(),
        input_schema: json_object(),
    }];
    let request = InferenceRequest::new(
        test_id("m"),
        initial.clone(),
        tools,
        InferenceOptions::default(),
    )?;
    let snapshot = request.clone();
    assert!(std::ptr::eq(initial.as_ref(), snapshot.messages()));
    let next = Projection::from(vec![initial[0].clone(), SharedItem::assistant("answer")]);
    let continued = request.with_messages(next.clone())?;
    assert!(std::ptr::eq(next.as_ref(), continued.projection().as_ref()));
    assert!(std::ptr::eq(snapshot.tools(), continued.tools()));
    assert!(std::ptr::eq(
        &raw const *snapshot.messages()[0],
        &raw const *continued.messages()[0]
    ));
    Ok(())
}

fn profile() -> ModelDescriptor {
    ModelDescriptor::new(
        ModelId::new("local", "review").expect("fixture identity"),
        "text",
        ctx(32_768),
        ThinkingSupport::Switchable,
    )
    .with_provider("private-route")
    .with_effort_levels(vec!["minimal".into(), "high".into(), "max".into()])
    .with_default_effort("high")
    .with_max_output(ctx(24_576))
    .with_controls(ModelControls {
        default_max_tokens: Some(ctx(4096)),
        ..ModelControls::default()
    })
}

#[track_caller]
fn refused(result: Result<InferenceRequest, Error>, expected: &str) {
    let error = result.expect_err("selection should fail");
    assert_eq!(error.facts[&ErrorFact::Reason], expected, "{error}");
    assert!(error.prose.contains("local/review:"), "{error}");
    assert!(!error.is_unsupported_effort(), "{error}");
}

#[test]
fn tool_rules_apply_to_offers_and_later_tool_history() -> Result<(), Error> {
    let mut info = profile();
    info.controls.default_thinking = Some(true);
    info.controls.tools = ModelControlSupport::WithoutThinking;
    let tool = ToolOffer {
        name: "check".into(),
        description: String::new(),
        input_schema: json!({}),
    };
    let request = InferenceRequest::new(
        info.id.clone(),
        vec![SharedItem::user("hi")],
        vec![tool],
        InferenceOptions::default(),
    )?;
    refused(request.resolve_for(&info), "conflicting_settings");
    info.controls.tools = ModelControlSupport::Unsupported;
    let request = InferenceRequest::prompt(info.id.clone(), "hi").resolve_for(&info)?;
    let call = ToolCall::from_parts("a", "check", json!({}))?;
    let history = vec![
        SharedItem::new(MessageRole::Assistant, vec![MessageBlock::tool_call(call)]),
        SharedItem::tool("a", "done"),
    ];
    refused(request.with_messages(history), "unsupported_setting");
    Ok(())
}

#[test]
fn frozen_turns_recheck_tools_images_and_current_availability() -> Result<(), Error> {
    use runvil_types::{ImageSource, ModelDeprecation};

    let mut info = profile();
    info.controls.tools_with_image_input = Some(false);
    info.input.image = Some(true);
    let image = ImageSource {
        url: "data:image/png;base64,AA==".into(),
    };
    let picture = SharedItem::new(
        MessageRole::User,
        vec![MessageBlock::new(BlockContent::Image(image.clone()))],
    );
    let tool = ToolOffer {
        name: "check".into(),
        description: "Check an image".into(),
        input_schema: json_object(),
    };
    let offered = InferenceRequest::new(
        info.id.clone(),
        vec![SharedItem::user("image")],
        vec![tool],
        InferenceOptions::default(),
    )?
    .resolve_for(&info)?;
    refused(
        offered.with_messages(vec![picture.clone()]),
        "unsupported_setting",
    );
    let call = ToolCall::from_parts("a", "check", json!({}))?;
    let mut reply = ToolReply::text(&call, "image");
    let assistant = SharedItem::new(MessageRole::Assistant, vec![MessageBlock::tool_call(call)]);
    let plain = InferenceRequest::from_binding(
        &ModelBinding::catalog(info.clone()),
        vec![picture.clone()],
        &[],
    )?;
    plain.clone().with_messages(vec![
        assistant.clone(),
        SharedItem::tool_reply(reply.clone()),
    ])?;
    reply.content.push(ToolReplyPart::Image(image));
    let history = vec![assistant, SharedItem::tool_reply(reply)];
    refused(
        plain.clone().with_messages(history.clone()),
        "unsupported_setting",
    );
    refused(
        InferenceRequest::from_binding(&ModelBinding::catalog(info.clone()), history, &[]),
        "unsupported_setting",
    );
    let retired = info.clone().with_deprecation(ModelDeprecation {
        status: "retired".into(),
        date: None,
        replacement: None,
    });
    refused(plain.resolve_for(&retired), "model_unavailable");
    info.input.image = Some(false);
    refused(
        InferenceRequest::from_binding(&ModelBinding::catalog(info), vec![picture], &[]),
        "unsupported_setting",
    );
    Ok(())
}

#[test]
fn standalone_and_binding_freeze_the_same_options_and_detect_live_drift() -> Result<(), Error> {
    let info = profile();
    let handle = ModelBinding::new(
        ModelTarget::role(ModelRole::new("reviewer").expect("valid role")),
        info.description(),
        info.id().clone(),
        ModelBindingOptions::new(),
        info.context(),
    )
    .with_catalog_info(info.clone())
    .configure(ModelBindingOptions::new().with_effort("highest"), false)?;
    let bound = InferenceRequest::from_binding(&handle, vec![SharedItem::user("hi")], &[])?;
    let request = InferenceRequest::prompt(info.id.clone(), "hi")
        .with_options(InferenceOptions::default().with_effort(ThinkingEffort::Highest));
    let effective = InferenceRequest::resolve_parts(
        &info,
        request.model(),
        request.messages(),
        request.tools(),
        request.options(),
    )?;
    let request = request.resolve_for(&info)?;
    assert_eq!(&effective, request.options());
    assert_eq!(request, bound);
    assert_eq!(
        json!(request.options()),
        json!({"thinking":{"type":"enabled"},"effort":"max","max_tokens":4096})
    );
    let mut live = info.clone();
    live.description.push_str(" updated");
    let continued = request
        .with_messages(vec![SharedItem::user("again")])?
        .resolve_for(&live)?;
    assert_eq!(continued.requested_options(), bound.requested_options());
    assert_eq!(continued.options(), bound.options());
    live.effort_levels.push("new".into());
    refused(continued.resolve_for(&live), "requirement_conflict");
    let fresh = bound
        .clone()
        .with_options(bound.requested_options().clone());
    let updated = fresh.resolve_for(&live)?;
    assert_eq!(updated.options().effort.as_ref().unwrap().as_str(), "new");
    live = info.clone();
    live.output.text = Some(false);
    refused(bound.clone().resolve_for(&live), "requirement_conflict");
    refused(
        InferenceRequest::prompt(live.id.clone(), "hi").resolve_for(&live),
        "unsupported_setting",
    );
    live = info.clone();
    live.context = Some(ctx(16_384));
    refused(bound.clone().resolve_for(&live), "requirement_conflict");
    live = info;
    live.id = ModelId::new("different", "review")?;
    refused(bound.resolve_for(&live), "requirement_conflict");
    Ok(())
}

#[test]
fn inference_request_round_trips_losslessly_and_validates_wire_input() -> Result<(), Error> {
    let info = profile();
    let tool = ToolOffer {
        name: "read_file".into(),
        description: "Read a file.".into(),
        input_schema: json!({"type": "object", "properties": {"path": {"type": "string"}}}),
    };
    let signed_thinking = MessageBlock::new(BlockContent::Reasoning {
        text: Some(String::new()),
    })
    .with_replay(runvil_types::ProviderReplayData {
        provider: "anthropic".into(),
        format: "thinking.v1".into(),
        payload: json!({"signature": "sig-A"}),
    });
    let call = ToolCall::from_parts("toolu_7", "read_file", json!({"path": "VERSION"}))?;
    let assistant = SharedItem::new(
        MessageRole::Assistant,
        vec![
            signed_thinking,
            MessageBlock::text("I'll check VERSION."),
            MessageBlock::tool_call(call.clone()),
        ],
    );
    let history = vec![
        SharedItem::user("Which version do we ship?"),
        assistant,
        SharedItem::tool_reply(ToolReply::text(&call, "1.4.0")),
    ];
    let resolved = InferenceRequest::new(
        info.id().clone(),
        history,
        vec![tool],
        InferenceOptions::default().with_effort(ThinkingEffort::Highest),
    )?
    .resolve_for(&info)?;

    let wire = serde_json::to_value(&resolved).expect("request serializes");
    assert_eq!(
        wire["options"],
        json!({"thinking": {"type": "enabled"}, "effort": "max", "max_tokens": 4096})
    );
    assert!(wire.get("frozen").is_none());

    let decoded: InferenceRequest = serde_json::from_value(wire).expect("request deserializes");
    assert_eq!(decoded.model(), resolved.model());
    assert_eq!(decoded.messages(), resolved.messages());
    assert_eq!(decoded.tools(), resolved.tools());
    assert_eq!(decoded.options(), resolved.options());
    assert_eq!(decoded.requested_options(), resolved.options());

    // Plain prompt omits empty tools and default options on the wire and round-trips identically.
    let plain = InferenceRequest::prompt(test_id("m"), "hello");
    let plain_wire = serde_json::to_value(&plain).expect("plain serializes");
    assert!(plain_wire.get("tools").is_none());
    assert!(plain_wire.get("options").is_none());
    let plain_back: InferenceRequest =
        serde_json::from_value(plain_wire).expect("plain deserializes");
    assert_eq!(plain_back, plain);

    // Invalid wire payloads are rejected on deserialize.
    let bad_payloads = [
        // Unknown top-level field
        json!({
            "model": {"server": "test", "name": "m"},
            "messages": [{"role": "user", "blocks": [{"type": "text", "text": "hi"}]}],
            "extra": 1
        }),
        // Unpaired client tool call without a reply
        json!({
            "model": {"server": "test", "name": "m"},
            "messages": [{
                "role": "assistant",
                "blocks": [{
                    "type": "tool_call",
                    "id": "call_1",
                    "name": "read_file",
                    "arguments": {},
                    "executor": "client"
                }]
            }]
        }),
        // Invalid tool schema (non-object)
        json!({
            "model": {"server": "test", "name": "m"},
            "messages": [{"role": "user", "blocks": [{"type": "text", "text": "hi"}]}],
            "tools": [{"name": "read_file", "input_schema": "not-an-object"}]
        }),
        // Duplicate tool names
        json!({
            "model": {"server": "test", "name": "m"},
            "messages": [{"role": "user", "blocks": [{"type": "text", "text": "hi"}]}],
            "tools": [
                {"name": "dup", "input_schema": {"type": "object"}},
                {"name": "dup", "input_schema": {"type": "object"}}
            ]
        }),
    ];
    for bad in bad_payloads {
        assert!(
            serde_json::from_value::<InferenceRequest>(bad.clone()).is_err(),
            "expected invalid request wire payload to fail: {bad}"
        );
    }
    Ok(())
}

#[cfg(feature = "schema")]
#[test]
fn request_and_response_json_schemas_generate() {
    let item_schema = serde_json::to_value(schemars::schema_for!(SharedItem)).expect("item schema");
    assert_eq!(item_schema["title"], "SharedItem");
    assert_eq!(item_schema["additionalProperties"], false);

    let req_schema =
        serde_json::to_value(schemars::schema_for!(InferenceRequest)).expect("request schema");
    assert_eq!(req_schema["title"], "InferenceRequest");
    assert_eq!(req_schema["additionalProperties"], false);
    assert!(req_schema["properties"]["model"].is_object());
    assert!(req_schema["properties"]["messages"].is_object());
    assert!(req_schema["properties"]["tools"].is_object());
    assert!(req_schema["properties"]["options"].is_object());

    let resp_schema =
        serde_json::to_value(schemars::schema_for!(InferenceResponse)).expect("response schema");
    assert_eq!(resp_schema["title"], "InferenceResponse");
    assert_eq!(resp_schema["additionalProperties"], false);
    assert!(resp_schema["properties"]["model"].is_object());
    assert!(resp_schema["properties"]["output"].is_object());
    assert!(resp_schema["properties"]["stop_reason"].is_object());
    assert!(resp_schema["properties"]["usage"].is_object());
}
