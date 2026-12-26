//! Request construction and validation.

use std::num::NonZeroU32;

use serde::Serialize;
use serde_json::{Value, json};

use super::*;
use crate::{
    ErrorCode, ErrorFact, ModelBindingOptions, SamplingTemperature, ThinkingRequest,
    ThinkingSupport,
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
        alias,
        "a model",
        test_id(alias),
        ModelBindingOptions::new(),
        ctx(8_192),
    )
}

#[test]
fn binding_uses_effective_wire_name_and_validates_tool_schemas() {
    let request = |tools: &[Arc<ToolDescriptor>]| {
        InferenceRequest::from_binding(&binding("m"), vec![Message::user("hi")], tools)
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
    let set =
        InferenceRequest::from_binding(&bound, vec![Message::user("hello")], &[]).expect("binding");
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
fn invalid_settings_and_messages_are_rejected_on_decode() {
    for invalid in [
        json!({"temperature":2.01}),
        json!({"max_tokens":0}),
        json!({"thinking_budget":0}),
        json!({"thinking_budget":-1}),
        json!({"effort":42}),
        json!({"model":"override"}),
    ] {
        assert!(serde_json::from_value::<InferenceOptions>(invalid).is_err());
    }
    for invalid in [
        json!("hi"),
        json!({"blocks":[]}),
        json!({"role":"user","blocks":[]}),
        json!({"role":"user","content":"old"}),
    ] {
        assert!(serde_json::from_value::<Message>(invalid).is_err());
    }
}

#[test]
fn history_requires_exact_local_results_but_allows_reused_ids_in_later_turns() {
    let call = ToolCall::from_parts("a", "echo", json!({})).expect("valid call");
    let assistant = Message::new(
        MessageRole::Assistant,
        vec![MessageBlock::tool_call(call.clone())],
    );
    let answer = Message::tool("a", "42");
    let build = |messages| {
        InferenceRequest::new(test_id("m"), messages, vec![], InferenceOptions::default())
    };
    let provider = Message::new(
        MessageRole::Assistant,
        vec![MessageBlock::tool_call(
            call.with_executor(ToolExecutor::Provider),
        )],
    );
    for messages in [
        vec![answer.clone()],
        vec![assistant.clone()],
        vec![assistant.clone(), Message::tool("other", "42")],
        vec![assistant.clone(), answer.clone(), answer.clone()],
        vec![
            assistant.clone(),
            Message::user("interrupted"),
            answer.clone(),
        ],
        vec![assistant.clone(), assistant.clone(), answer.clone()],
        vec![provider, answer.clone()],
        vec![Message::text(MessageRole::Tool, "missing call id")],
        vec![Message::new(MessageRole::User, assistant.blocks.clone())],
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
        .with_options(InferenceOptions::default().with_effort(crate::ThinkingEffort::Highest));
    let frozen = request
        .resolve_for_shared(&info)
        .expect("shared resolution succeeds");
    assert_eq!(
        frozen.requested_options().effort,
        Some(crate::ThinkingEffort::Highest)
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
    assert!(validate_history(&[Message::user("ok")]).is_ok());
    assert!(validate_history(&[Message::tool("orphan", "val")]).is_err());

    let tool = ToolOffer {
        name: "search".into(),
        description: "Search".into(),
        input_schema: json_object(),
    };
    assert!(validate_tool_offers(std::slice::from_ref(&tool)).is_ok());
    assert!(validate_tool_offers(&[tool.clone(), tool]).is_err());
}
