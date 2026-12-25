//! Tests for messages, tool validation, model bindings, and request construction.

use std::num::NonZeroU32;

use serde::Serialize;
use serde_json::{Value, json};

use super::*;
use crate::ThinkingMode;
use crate::error::{make_context_overflow_error, make_invalid_parts_error, phrase};

const MODEL_CODES: &[(ErrorCode, &str, &str)] = &[
    (
        ErrorCode::ContextOverflow,
        "context_overflow",
        "the request is larger than the model's context window",
    ),
    (
        ErrorCode::RateLimited,
        "rate_limited",
        "the model backend is limiting the request rate",
    ),
    (
        ErrorCode::QuotaExhausted,
        "quota_exhausted",
        "the model backend says the usage quota is spent",
    ),
    (
        ErrorCode::Overloaded,
        "overloaded",
        "the model backend is overloaded",
    ),
    (
        ErrorCode::Refused,
        "refused",
        "the model backend refused the request on content policy grounds",
    ),
    (
        ErrorCode::Timeout,
        "timeout",
        "the model backend did not answer in time",
    ),
    (
        ErrorCode::Transport,
        "transport",
        "the connection to the model backend failed",
    ),
    (
        ErrorCode::ServerError,
        "server_error",
        "the model backend reported a fault of its own",
    ),
    (
        ErrorCode::Rejected,
        "rejected",
        "the model backend rejected the request",
    ),
    (
        ErrorCode::MalformedResponse,
        "malformed_response",
        "the model backend sent a reply that could not be understood",
    ),
    (
        ErrorCode::EmptyReply,
        "empty_reply",
        "the model replied with no text and no tool calls",
    ),
    (
        ErrorCode::Unavailable,
        "unavailable",
        "model access is turned off or not configured",
    ),
    (
        ErrorCode::InvalidParts,
        "invalid_parts",
        "the completion was built from invalid parts",
    ),
];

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

fn gateway_id(name: &str) -> ModelId {
    ModelId::gateway(name).expect("test model alias is valid")
}

fn binding(alias: &str) -> ModelBinding {
    ModelBinding::new(
        alias,
        "a model",
        gateway_id(alias),
        ModelInvocation::new(),
        ctx(8_192),
    )
}

#[track_caller]
fn window(tokens: u32) -> NonZeroU32 {
    NonZeroU32::new(tokens).expect("a fixture window is non-zero")
}

#[test]
fn ordered_multimodal_blocks_survive_the_wire() {
    use crate::{Block, Image};
    let multimodal = Message::new(
        Role::User,
        vec![
            Block::text("look at this"),
            Block::new(BlockKind::Image(Image {
                url: "data:image/png;base64,AAAA".into(),
            })),
        ],
    );
    let wire = json!({"role": "user", "blocks": [
        { "type": "text", "text": "look at this" },
        { "type": "image", "url": "data:image/png;base64,AAAA" },
    ]});
    assert_json(&multimodal, &wire);
    assert_eq!(
        serde_json::from_value::<Message>(wire).expect("image and text"),
        multimodal
    );
    assert_eq!(multimodal.content(), "");
    assert_eq!(multimodal.visible_text(), "look at this");
    let system = Message::system("be terse");
    assert_eq!(system.content(), "be terse");
    let plain = Message::user("hello");
    assert_json(
        &plain,
        &json!({ "role": "user", "blocks": [{"type":"text","text":"hello"}] }),
    );
}

#[test]
fn each_constructor_names_its_role() {
    assert_eq!(Message::system("s").role(), Role::System);
    assert_eq!(Message::user("u").role(), Role::User);
    assert_eq!(Message::assistant("a").role(), Role::Assistant);
    assert_eq!(Message::tool("call_1", "t").role(), Role::Tool);
}

#[test]
fn a_role_round_trips_through_serde_as_its_lowercase_name() {
    for (role, wire) in [
        (Role::System, "\"system\""),
        (Role::User, "\"user\""),
        (Role::Assistant, "\"assistant\""),
        (Role::Tool, "\"tool\""),
    ] {
        assert_eq!(
            serde_json::to_string(&role).expect("a role serializes"),
            wire
        );
        assert_eq!(
            serde_json::from_str::<Role>(wire).expect("a role deserializes"),
            role
        );
        assert_eq!(format!("\"{}\"", role.as_str()), wire);
        assert_eq!(role.to_string(), role.as_str());
    }
    assert!(
        serde_json::from_str::<Role>("\"System\"").is_err(),
        "the wire names are exact, never case-folded"
    );
}

#[test]
fn a_role_parses_from_its_name_and_a_refusal_lists_the_accepted_roles() {
    for role in [Role::System, Role::User, Role::Assistant, Role::Tool] {
        assert_eq!(role.as_str().parse::<Role>(), Ok(role));
    }
    let error = "wizard"
        .parse::<Role>()
        .expect_err("an unknown role is refused");
    let text = "invalid role `wizard`: required one of `system`, `user`, `assistant`, `tool`";
    assert_eq!(error.code, ErrorCode::InvalidValue);
    assert_eq!(
        error.facts.get(&ErrorFact::Name),
        Some(&Value::from("wizard"))
    );
    assert_eq!(error.message, text);
    assert_eq!(error.prose, text);
    assert_eq!(error.at, None);
}

#[test]
fn is_alias_follows_the_alias_grammar() {
    let len_63 = "z".repeat(63);
    let len_64 = "z".repeat(64);
    let len_65 = "a".repeat(65);
    for name in [
        "a",
        "A",
        "search",
        "web_fetch",
        "web-fetch2",
        "a_b-1",
        &len_63,
        &len_64,
    ] {
        assert!(is_alias(name), "{name:?} must be an alias");
    }
    for name in [
        "",
        "1search",
        "_search",
        "-search",
        "web fetch",
        "web.fetch",
        "web/fetch",
        "\u{e9}",
        &len_65,
    ] {
        assert!(!is_alias(name), "{name:?} must not be an alias");
    }
}

#[test]
fn validate_tool_schema_checks_wire_name_and_object_schema() {
    for name in ["a", "Web", "web_search-1", &format!("a{}", "z".repeat(63))] {
        validate_tool_schema(name, &json_object()).expect("a valid schema");
    }
    for name in [
        "",
        "1search",
        "_search",
        "web.search",
        "bad name",
        &format!("a{}", "z".repeat(64)),
    ] {
        assert_schema_refused(name, &json_object(), "invalid_name");
    }
    assert_schema_refused("ok", &json!([1, 2, 3]), "non_object_schema");
    assert_schema_refused("ok", &json!("scalar"), "non_object_schema");
}

#[test]
fn binding_uses_effective_wire_name_and_validates_tool_schemas() {
    let request = |tools: &[Arc<ToolInfo>]| {
        InferenceRequest::from_binding(&binding("m"), vec![Message::user("hi")], tools)
    };
    let custom = Arc::new(
        ToolInfo::new("fetch", "Fetch a URL.", json_object())
            .with_pack("web")
            .with_changes_files(true)
            .with_wire_name("WebFetch"),
    );
    let body = request(&[custom]).expect("valid explicit wire name builds");
    assert_json(
        &body.tools()[0],
        &json!({"name":"WebFetch","description":"Fetch a URL.","input_schema":json_object()}),
    );

    let bad_name = Arc::new(ToolInfo::new("1search", "d", json_object()));
    let error = request(&[bad_name]).expect_err("invalid effective wire name must fail");
    assert_eq!(error.code, ErrorCode::ToolSchemaInvalid);
    assert_eq!(
        error.facts.get(&ErrorFact::Reason),
        Some(&Value::from("invalid_name"))
    );

    let bad_schema = Arc::new(ToolInfo::new("search", "d", json!("scalar")));
    let error = request(&[bad_schema]).expect_err("non-object input_schema must fail");
    assert_eq!(error.code, ErrorCode::ToolSchemaInvalid);
    assert_eq!(
        error.facts.get(&ErrorFact::Reason),
        Some(&Value::from("non_object_schema"))
    );

    let packed = Arc::new(ToolInfo::new("fetch", "Fetch.", json_object()).with_pack("web"));
    let colliding = Arc::new(ToolInfo::new("web_fetch", "Other.", json_object()));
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
        ToolInfo::new("web_fetch", "Other.", json_object()).with_wire_name("DirectWebFetch"),
    );
    let body =
        request(&[packed, disambiguated]).expect("distinct explicit wire_name resolves collision");
    assert_eq!(body.tools()[0].name, "web_fetch");
    assert_eq!(body.tools()[1].name, "DirectWebFetch");
}

#[track_caller]
fn assert_schema_refused(name: &str, parameters: &Value, reason: &str) {
    let error = validate_tool_schema(name, parameters).expect_err("the schema must be refused");
    assert_eq!(error.code, ErrorCode::ToolSchemaInvalid, "{name:?}");
    assert_eq!(
        error.facts.get(&ErrorFact::Name),
        Some(&Value::from(name)),
        "{name:?}"
    );
    assert_eq!(
        error.facts.get(&ErrorFact::Reason),
        Some(&Value::from(reason)),
        "{name:?}"
    );
    assert_eq!(
        error.prose,
        ErrorCode::ToolSchemaInvalid.prose(),
        "{name:?}"
    );
    assert!(error.message.contains(&format!("{name:?}")), "{error:?}");
}

#[test]
fn each_model_code_has_its_tag_fixed_phrase_and_phrased_failure() {
    for &(code, tag, text) in MODEL_CODES {
        assert_eq!(code.tag(), tag, "tag of {code:?}");
        assert_eq!(phrase(code), text, "phrase of {code:?}");
        let error = Error::phrased(code);
        assert_eq!(error.code, code);
        assert_eq!(error.message, text);
        assert_eq!(error.prose, text);
        assert_eq!(error.to_string(), text);
        assert_eq!(error.at, None);
        assert!(error.facts.is_empty());
    }
    for code in [
        ErrorCode::NotFound,
        ErrorCode::ContextExhausted,
        ErrorCode::LuaRuntime,
    ] {
        assert_eq!(phrase(code), code.prose(), "phrase of {code:?}");
    }
}

#[test]
fn completion_error_builders_set_phrases_specifics_causes_and_facts() {
    for (tokens, limit) in [
        (Some(10), Some(8)),
        (Some(10), None),
        (None, Some(8)),
        (None, None),
    ] {
        let err = make_context_overflow_error(tokens, limit, "too big");
        assert_eq!(err.code, ErrorCode::ContextOverflow);
        assert_eq!(
            (err.message.as_str(), err.prose.as_str()),
            ("too big", "too big")
        );
        assert_eq!(
            err.facts.get(&ErrorFact::Count),
            tokens.map(Value::from).as_ref()
        );
        assert_eq!(
            err.facts.get(&ErrorFact::Limit),
            limit.map(Value::from).as_ref()
        );
    }

    for (code, cause_text) in [
        (ErrorCode::Timeout, "deadline"),
        (ErrorCode::Transport, "connection refused"),
    ] {
        let base = phrase(code);
        let err = Error::from_text(code, base).with_cause(&std::io::Error::other(cause_text));
        assert_eq!(err.code, code);
        assert_eq!(err.message, format!("{base}: {cause_text}"));
        assert_eq!(err.prose, base);
    }

    let invalid = make_invalid_parts_error("tool call id was blank");
    assert_eq!(invalid.code, ErrorCode::InvalidParts);
    assert_eq!(
        invalid.prose,
        "the completion was built from invalid parts: tool call id was blank"
    );

    let plain = Error::empty_reply(false);
    assert_eq!(plain.code, ErrorCode::EmptyReply);
    assert_eq!(plain.to_string(), phrase(ErrorCode::EmptyReply));
    assert_eq!(plain.prose, phrase(ErrorCode::EmptyReply));
    assert!(plain.facts.is_empty());

    let reasoned = Error::empty_reply(true);
    let expected = format!(
        "{}: reasoning content was present but ignored",
        phrase(ErrorCode::EmptyReply)
    );
    assert_eq!(reasoned.code, ErrorCode::EmptyReply);
    assert_eq!(
        (reasoned.message.as_str(), reasoned.prose.as_str()),
        (expected.as_str(), expected.as_str())
    );
    assert!(reasoned.facts.is_empty());
}

#[test]
fn a_model_set_compares_as_a_total_equivalence() {
    fn assert_eq_impl<T: Eq>() {}
    assert_eq_impl::<Temperature>();
    assert_eq_impl::<ModelInvocation>();
    assert_eq_impl::<ModelBinding>();
    assert_eq_impl::<ModelSet>();
}

#[test]
fn render_info_returns_the_catalog_info_a_binding_holds_through_with_invocation() {
    let info = ModelInfo::new(
        ModelId::gateway("catalog-model").expect("a fixture model id"),
        "The catalog's description",
        window(65_536),
        ThinkingMode::Switchable,
    )
    .with_provider("acme");
    let binding = ModelBinding::new(
        "writer",
        "The role's description",
        info.id().clone(),
        ModelInvocation::new(),
        window(4096),
    )
    .with_catalog_info(info.clone());
    assert_eq!(binding.render_info(), info);
    let used = binding.with_invocation(ModelInvocation::new().with_thinking(Some(true)));
    assert_eq!(
        used.render_info(),
        info,
        "new request settings keep the catalog info"
    );
}

#[test]
fn a_binding_built_with_new_leaves_thinking_unknown() {
    let id = ModelId::gateway("raw-model").expect("a fixture model id");
    let bare = ModelBinding::new(
        "raw-model",
        "raw-model",
        id.clone(),
        ModelInvocation::new(),
        window(8192),
    );
    let expected = ModelInfo::new(id, "raw-model", window(8192), None);
    assert_eq!(bare.render_info(), expected);
    assert_eq!(
        bare.with_provider("acme").render_info(),
        expected.with_provider("acme"),
        "the fallback names the binding's provider"
    );
}

#[test]
fn provider_prefers_the_catalog_and_falls_back_to_the_field() {
    let info = ModelInfo::new(
        ModelId::gateway("catalog-model").expect("a fixture model id"),
        "The catalog's description",
        window(65_536),
        ThinkingMode::Switchable,
    )
    .with_provider("acme");
    let from_catalog = ModelBinding::new(
        "writer",
        "The role's description",
        info.id().clone(),
        ModelInvocation::new(),
        window(4096),
    )
    .with_catalog_info(info.clone());
    assert_eq!(
        from_catalog.provider(),
        Some("acme"),
        "a held catalog's provider answers even when with_provider was never called"
    );
    let from_field = ModelBinding::new(
        "writer",
        "The role's description",
        ModelId::gateway("field-model").expect("a fixture model id"),
        ModelInvocation::new(),
        window(4096),
    )
    .with_provider("acme");
    assert_eq!(
        from_field.provider(),
        Some("acme"),
        "a catalog-less binding still reports the provider its setter stored"
    );
    let both = ModelBinding::new(
        "writer",
        "The role's description",
        ModelId::gateway("both-model").expect("a fixture model id"),
        ModelInvocation::new(),
        window(4096),
    )
    .with_provider("field-provider")
    .with_catalog_info(info);
    assert_eq!(
        both.provider(),
        Some("acme"),
        "the catalog outranks the field when a binding holds both, the order the accessor's docs state"
    );
}

#[test]
fn inference_options_and_invocation_builders_read_back_every_field() {
    let bare = ModelInvocation::new();
    assert_eq!(bare, ModelInvocation::default());
    assert_eq!(
        (bare.temperature, bare.max_tokens, bare.thinking),
        (None, None, None)
    );
    assert_eq!(InferenceOptions::from(&bare), InferenceOptions::default());
    let cap = NonZeroU32::new(256).expect("256 is non-zero");
    let expected_inv = ModelInvocation::new()
        .with_temperature(Some(Temperature::new(0.2).expect("0.2 is valid")))
        .with_max_tokens(Some(cap))
        .with_thinking(Some(true));
    let bound = binding("analyst")
        .with_invocation(expected_inv.clone())
        .with_catalog_info(ModelInfo::new(
            gateway_id("analyst"),
            "",
            ctx(8192),
            ThinkingMode::Switchable,
        ));
    let set =
        InferenceRequest::from_binding(&bound, vec![Message::user("hello")], &[]).expect("binding");
    assert_eq!(set.model(), bound.id());
    assert_eq!(set.options().temperature, expected_inv.temperature);
    assert_eq!(set.options().max_tokens, expected_inv.max_tokens);
    assert_eq!(set.options().thinking, Some(Thinking::Enabled));
    let error = set.clone().with_model(gateway_id("picked")).unwrap_err();
    assert_eq!(error.facts[&ErrorFact::Reason], "requirement_conflict");
    let requested = set.requested_options().clone();
    let picked = set
        .with_options(requested)
        .with_model(gateway_id("picked"))
        .unwrap();
    assert_eq!(picked.model().name(), "picked");
    assert_eq!(
        picked.options().temperature.map(Temperature::get),
        Some(0.2)
    );
    assert_eq!(picked.options().max_tokens, Some(cap));
    assert_eq!(
        InferenceOptions::from(&expected_inv.with_thinking(Some(false))).thinking,
        Some(Thinking::Disabled)
    );
}

#[test]
fn with_temperature_rejects_non_finite_and_out_of_range() {
    for (bad, reason) in [
        (f64::NAN, "not_finite"),
        (f64::INFINITY, "not_finite"),
        (f64::NEG_INFINITY, "not_finite"),
        (-0.1, "out_of_range"),
        (2.5, "out_of_range"),
    ] {
        let error = Temperature::new(bad).expect_err("the temperature must be rejected");
        assert_eq!(error.code, ErrorCode::InvalidValue);
        assert_eq!(
            error.facts.get(&ErrorFact::Name),
            Some(&Value::from("temperature"))
        );
        assert_eq!(
            error.facts.get(&ErrorFact::Reason),
            Some(&Value::from(reason))
        );
        assert!(!error.prose.contains(&error.message), "{error:?}");
    }
    assert_eq!(
        Temperature::new(2.5)
            .expect_err("2.5 is out of range")
            .message,
        "temperature 2.5 is outside the supported range [0.0, 2.0]"
    );
    for valid in [0.0, 0.7, TEMPERATURE_MAX] {
        assert_eq!(Temperature::new(valid).map(Temperature::get), Ok(valid));
    }
}

#[test]
fn same_weights_different_invocation_compare_unequal_and_binding_keeps_context() {
    let id = gateway_id("analyst");
    let a = ModelBinding::new(
        "cool",
        "careful analysis",
        id.clone(),
        ModelInvocation::new()
            .with_temperature(Some(Temperature::new(0.0).expect("0.0 is valid")))
            .with_thinking(Some(false)),
        ctx(131_072),
    );
    let b = ModelBinding::new(
        "warm",
        "careful analysis",
        id,
        ModelInvocation::new()
            .with_temperature(Some(Temperature::new(0.7).expect("0.7 is valid")))
            .with_thinking(Some(false)),
        ctx(131_072),
    );
    assert_eq!(a.id(), b.id());
    assert_ne!(a.invocation(), b.invocation());

    let remote = ModelBinding::new(
        "remote",
        "a remote model",
        gateway_id("remote"),
        ModelInvocation::new(),
        ctx(64_000),
    );
    assert_eq!(remote.id().name(), "remote");
    assert_eq!(remote.context().map(NonZeroU32::get), Some(64_000));
}

#[test]
fn a_model_set_grows_by_push_and_finds_a_binding_by_alias() {
    let mut set = ModelSet::default();
    assert!(set.bindings().is_empty());
    assert_eq!(set.binding("default"), None);
    set.push(binding("default"));
    set.push(binding("strong"));
    assert_eq!(
        set.bindings()
            .iter()
            .map(ModelBinding::alias)
            .collect::<Vec<_>>(),
        ["default", "strong"],
        "push keeps the order bindings were added"
    );
    assert_eq!(
        set.binding("strong").map(ModelBinding::alias),
        Some("strong")
    );
    assert_eq!(set.binding("fast"), None);
    let mut expected = ModelSet::default();
    expected.push(binding("default"));
    expected.push(binding("strong"));
    assert_eq!(set, expected);
}

#[test]
fn only_the_public_selector_crosses_the_wire() {
    let local = ModelId::new("private-deployment", "analyst").expect("model");
    let prompt = InferenceRequest::prompt(local.clone(), "hi");
    assert_json(
        &prompt,
        &json!({"model":"analyst","messages":[{"role":"user","blocks":[{"type":"text","text":"hi"}]}]}),
    );
    let request = prompt.with_options(InferenceOptions {
        temperature: Some(Temperature::new(0.2).expect("valid sampling")),
        max_tokens: NonZeroU32::new(128),
        thinking: Some(Thinking::Adaptive),
        ..InferenceOptions::default()
    });
    let wire = serde_json::to_value(&request).expect("encode");
    assert_eq!(
        wire["options"],
        json!({"temperature":0.2,"max_tokens":128,"thinking":{"type":"adaptive"}})
    );
    let decoded: InferenceRequest = serde_json::from_value(wire).expect("decode");
    assert_eq!(decoded.model(), &gateway_id("analyst"));
    assert_eq!(decoded.with_model(local).unwrap(), request);
}

#[test]
fn wire_requests_reject_invalid_selectors_settings_tools_and_messages() {
    let tool = json!({"name":"echo","input_schema":{}});
    for fields in [
        json!({"model":""}),
        json!({"model":" \u{2003} "}),
        json!({"model":{"server":"private","name":"m"}}),
        json!({"options":{"temperature":2.01}}),
        json!({"options":{"max_tokens":0}}),
        json!({"options":{"thinking_budget":0}}),
        json!({"options":{"thinking_budget":-1}}),
        json!({"options":{"effort":42}}),
        json!({"options":{"model":"override"}}),
        json!({"tools":[tool,tool]}),
        json!({"tools":[{"name":"echo","input_schema":true}]}),
        json!({"tools":[{"name":"bad.name","input_schema":{}}]}),
        json!({"messages":["hi"]}),
        json!({"messages":[{"blocks":[]}]}),
        json!({"messages":[{"role":"user","blocks":[]}]}),
        json!({"messages":[{"role":"user","content":"old"}]}),
    ] {
        let mut body = json!({"model":"m","messages":[Message::user("hi")]});
        body.as_object_mut()
            .expect("body")
            .extend(fields.as_object().expect("patch").clone());
        assert!(
            serde_json::from_value::<InferenceRequest>(body.clone()).is_err(),
            "{body}"
        );
    }
}

#[test]
fn history_requires_exact_local_results_but_allows_reused_ids_in_later_turns() {
    use crate::{Block, ToolCall};
    let call = ToolCall::from_parts("a", "echo", json!({})).expect("valid call");
    let assistant = Message::new(Role::Assistant, vec![Block::tool_call(call.clone())]);
    let answer = Message::tool("a", "42");
    let build = |messages| {
        InferenceRequest::new(
            gateway_id("m"),
            messages,
            vec![],
            InferenceOptions::default(),
        )
    };
    let provider = Message::new(
        Role::Assistant,
        vec![Block::tool_call(call.with_executor(Executor::Provider))],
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
        vec![Message::text(Role::Tool, "missing call id")],
        vec![Message::new(Role::User, assistant.blocks.clone())],
    ] {
        let wire = json!({"model":"m","messages":messages});
        assert!(build(messages).is_err(), "{wire}");
        assert!(serde_json::from_value::<InferenceRequest>(wire).is_err());
    }
    let history = vec![assistant.clone(), answer.clone(), assistant, answer];
    let request = build(history.clone()).expect("ids are scoped to one exchange");
    assert_eq!(request.messages(), history);
    let decoded: InferenceRequest = serde_json::from_value(json!(request)).expect("paired history");
    assert_eq!(decoded, request);
}

#[test]
fn model_binding_forwards_max_output_and_prefers_held_catalog() {
    let direct_limit = window(4_096);
    let catalog_limit = window(16_384);
    let standalone = binding("fast")
        .with_max_output(direct_limit)
        .with_provider("local");
    assert_eq!(standalone.max_output(), Some(direct_limit));
    assert_eq!(standalone.render_info().max_output(), Some(direct_limit));
    assert_eq!(standalone.render_info().provider(), Some("local"));

    let catalog_info = ModelInfo::new(
        gateway_id("fast"),
        "catalog model",
        window(32_768),
        ThinkingMode::Switchable,
    )
    .with_max_output(catalog_limit)
    .with_provider("cloud");
    let with_catalog = standalone.with_catalog_info(catalog_info.clone());
    assert_eq!(
        with_catalog.max_output(),
        Some(catalog_limit),
        "held catalog max_output takes precedence over standalone field"
    );
    assert_eq!(with_catalog.render_info(), catalog_info);
}
