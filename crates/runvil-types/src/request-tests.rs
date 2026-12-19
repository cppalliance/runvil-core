//! Tests for messages, tool validation, model bindings, and request-body
//! construction.

use std::num::NonZeroU32;

use serde::Serialize;
use serde_json::{Value, json};

use super::*;
use crate::error::{
    make_completion_error, make_context_overflow_error, make_empty_reply_error,
    make_invalid_parts_error, phrase,
};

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
fn from_parts_serializes_role_and_content_verbatim() {
    let parts = json!([
        { "type": "text", "text": "look at this" },
        { "type": "image_url", "image_url": { "url": "data:image/png;base64,AAAA" } },
    ]);
    let multimodal = Message::from_parts(Role::User, parts.clone(), None, None);
    assert_json(&multimodal, &json!({ "role": "user", "content": parts }));
    assert_eq!(
        multimodal.content(),
        "",
        "parts content has no text form; the accessor reports empty"
    );
    let system = Message::from_parts(
        Role::System,
        Value::String("be terse".to_owned()),
        None,
        None,
    );
    assert_json(&system, &json!({ "role": "system", "content": "be terse" }));
    assert_eq!(system.content(), "be terse");
    let plain = Message::user("hello");
    assert_json(&plain, &json!({ "role": "user", "content": "hello" }));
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
fn build_request_body_uses_effective_wire_name_and_validates_tool_schemas() {
    let custom = Arc::new(
        ToolInfo::new("fetch", "Fetch a URL.", json_object())
            .with_pack("web")
            .with_wire_name("WebFetch"),
    );
    let body = build_request_body(
        &[Message::user("hi")],
        Some(&[custom]),
        &CompletionOptions::new("m"),
    )
    .expect("valid explicit wire name builds");
    assert_eq!(body["tools"][0]["function"]["name"], "WebFetch");

    let bad_name = Arc::new(ToolInfo::new("1search", "d", json_object()));
    let error = build_request_body(
        &[Message::user("hi")],
        Some(&[bad_name]),
        &CompletionOptions::new("m"),
    )
    .expect_err("invalid effective wire name must fail");
    assert_eq!(error.code, ErrorCode::ToolSchemaInvalid);
    assert_eq!(
        error.facts.get(&ErrorFact::Reason),
        Some(&Value::from("invalid_name"))
    );

    let bad_schema = Arc::new(ToolInfo::new("search", "d", json!("scalar")));
    let error = build_request_body(
        &[Message::user("hi")],
        Some(&[bad_schema]),
        &CompletionOptions::new("m"),
    )
    .expect_err("non-object input_schema must fail");
    assert_eq!(error.code, ErrorCode::ToolSchemaInvalid);
    assert_eq!(
        error.facts.get(&ErrorFact::Reason),
        Some(&Value::from("non_object_schema"))
    );

    let packed = Arc::new(ToolInfo::new("fetch", "Fetch.", json_object()).with_pack("web"));
    let colliding = Arc::new(ToolInfo::new("web_fetch", "Other.", json_object()));
    let error = build_request_body(
        &[Message::user("hi")],
        Some(&[Arc::clone(&packed), colliding]),
        &CompletionOptions::new("m"),
    )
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
    let body = build_request_body(
        &[Message::user("hi")],
        Some(&[packed, disambiguated]),
        &CompletionOptions::new("m"),
    )
    .expect("distinct explicit wire_name resolves collision");
    assert_eq!(body["tools"][0]["function"]["name"], "web_fetch");
    assert_eq!(body["tools"][1]["function"]["name"], "DirectWebFetch");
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
        let error = make_completion_error(code, phrase(code));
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
        let err = make_completion_error(code, base).with_cause(&std::io::Error::other(cause_text));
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

    let plain = make_empty_reply_error(false);
    assert_eq!(plain.code, ErrorCode::EmptyReply);
    assert_eq!(plain.to_string(), phrase(ErrorCode::EmptyReply));
    assert_eq!(plain.prose, phrase(ErrorCode::EmptyReply));
    assert!(plain.facts.is_empty());

    let reasoned = make_empty_reply_error(true);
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
fn a_binding_built_with_new_renders_a_never_thinking_info_from_its_own_parts() {
    let id = ModelId::gateway("raw-model").expect("a fixture model id");
    let bare = ModelBinding::new(
        "raw-model",
        "raw-model",
        id.clone(),
        ModelInvocation::new(),
        window(8192),
    );
    let expected = ModelInfo::new(id, "raw-model", window(8192), ThinkingMode::Never);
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
fn completion_options_and_invocation_builders_read_back_every_field() {
    let bare = ModelInvocation::new();
    assert_eq!(bare, ModelInvocation::default());
    assert_eq!(
        (bare.temperature, bare.max_tokens, bare.thinking),
        (None, None, None)
    );
    let bare_opts = CompletionOptions::new("analyst");
    assert_eq!(bare_opts.model(), "analyst");
    assert_eq!(bare_opts.invocation(), &bare);

    let cap = NonZeroU32::new(256).expect("256 is non-zero");
    let set = CompletionOptions::new("analyst")
        .with_temperature(0.2)
        .expect("0.2 is valid")
        .with_max_tokens(cap)
        .with_thinking(true);
    let expected_inv = ModelInvocation::new()
        .with_temperature(Some(Temperature::new(0.2).expect("0.2 is valid")))
        .with_max_tokens(Some(cap))
        .with_thinking(Some(true));
    assert_eq!(set.invocation(), &expected_inv);
    assert_eq!(set.temperature(), expected_inv.temperature);
    assert_eq!(set.max_tokens(), expected_inv.max_tokens);
    assert_eq!(set.thinking(), expected_inv.thinking);

    let picked = set.with_thinking(false).with_model("picked");
    assert_eq!(picked.model(), "picked");
    assert_eq!(picked.temperature().map(Temperature::get), Some(0.2));
    assert_eq!(picked.max_tokens(), Some(cap));
    assert_eq!(picked.thinking(), Some(false));
}

#[test]
fn with_temperature_rejects_non_finite_and_out_of_range() {
    let base = || CompletionOptions::new("m");
    for (bad, reason) in [
        (f64::NAN, "not_finite"),
        (f64::INFINITY, "not_finite"),
        (f64::NEG_INFINITY, "not_finite"),
        (-0.1, "out_of_range"),
        (2.5, "out_of_range"),
    ] {
        let error = base()
            .with_temperature(bad)
            .expect_err("the temperature must be rejected");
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
        base()
            .with_temperature(2.5)
            .expect_err("2.5 is out of range")
            .message,
        "temperature 2.5 is outside the supported range [0.0, 2.0]"
    );
    for valid in [0.0, 0.7, TEMPERATURE_MAX] {
        assert_eq!(
            base()
                .with_temperature(valid)
                .expect("valid temperature")
                .temperature()
                .map(Temperature::get),
            Some(valid)
        );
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
    assert_eq!(remote.completion_options().model(), "remote");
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

/// What a second round sends, after one tool round.
struct RoundFixture {
    messages: Vec<Value>,
    tools: Vec<Arc<ToolInfo>>,
    options: CompletionOptions,
}

/// One tool a round offers: its name, description, and parameters schema.
type Offered = (&'static str, &'static str, Value);

/// Builds the second round of one tool round: the messages that replay the
/// first, the offered tools as the model sees them (`example_test_<name>`),
/// and the options.
fn tool_round(offered: &[Offered]) -> RoundFixture {
    let first_wire_name = format!("example_test_{}", offered[0].0);
    let messages = vec![
        json!({ "role": "user", "content": "echo once" }),
        json!({
            "role": "assistant",
            "content": "",
            "tool_calls": [{
                "id": "call_1",
                "type": "function",
                "function": { "name": first_wire_name, "arguments": "{\"value\":\"one\"}" },
            }],
        }),
        json!({ "role": "tool", "content": "echoed: one", "tool_call_id": "call_1" }),
    ];
    let tools = offered
        .iter()
        .map(|(name, description, schema)| {
            Arc::new(ToolInfo::new(*name, *description, schema.clone()).with_pack("example_test"))
        })
        .collect();
    RoundFixture {
        messages,
        tools,
        options: CompletionOptions::new("m"),
    }
}

/// The `echo` tool with a one-string-field schema.
fn echo() -> Offered {
    (
        "echo",
        "Echo a value.",
        json!({
            "type": "object",
            "properties": { "value": { "type": "string" } },
            "required": ["value"],
        }),
    )
}

/// Checks every `messages[].tool_calls[]` entry against the OpenAI
/// function-call schema a strict endpoint enforces, returning the
/// offending path for the first violation.
fn check_openai_tool_calls(body: &Value) -> Result<(), String> {
    let messages = body
        .get("messages")
        .and_then(Value::as_array)
        .ok_or_else(|| "request body had no messages array".to_owned())?;
    for (message_index, message) in messages.iter().enumerate() {
        let Some(calls) = message.get("tool_calls").filter(|calls| !calls.is_null()) else {
            continue;
        };
        let calls = calls.as_array().ok_or_else(|| {
            format!("messages[{message_index}].tool_calls was present but not an array")
        })?;
        for (call_index, call) in calls.iter().enumerate() {
            let path = format!("messages[{message_index}].tool_calls[{call_index}]");
            if !call.is_object() {
                return Err(format!("{path} was not an object"));
            }
            if call.get("type") != Some(&Value::String("function".to_owned())) {
                return Err(format!("{path}.type must be the string \"function\""));
            }
            let id = call
                .get("id")
                .and_then(Value::as_str)
                .ok_or_else(|| format!("{path} had no string id"))?;
            if id.trim().is_empty() {
                return Err(format!("{path}.id was blank"));
            }
            let function = call
                .get("function")
                .filter(|function| function.is_object())
                .ok_or_else(|| format!("{path}.function was not an object"))?;
            let name = function
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| format!("{path}.function had no string name"))?;
            if name.trim().is_empty() {
                return Err(format!("{path}.function.name was blank"));
            }
            let raw = function
                .get("arguments")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    format!("{path}.function.arguments was not a JSON-encoded string")
                })?;
            // lint-allow(flattened-error): test helper returns diagnostic String
            let decoded = serde_json::from_str::<Value>(raw).map_err(|error| {
                format!("{path}.function.arguments was not valid JSON: {error}")
            })?;
            if !decoded.is_object() {
                return Err(format!(
                    "{path}.function.arguments did not decode to a JSON object"
                ));
            }
        }
    }
    Ok(())
}

#[test]
fn a_text_message_writes_only_role_and_content() {
    let value = serde_json::to_value(Message::text(Role::User, "hi")).expect("serializes");
    assert_eq!(value, json!({ "role": "user", "content": "hi" }));
}

#[test]
fn each_role_writes_its_lowercase_name() {
    for (role, name) in [
        (Role::System, "system"),
        (Role::User, "user"),
        (Role::Assistant, "assistant"),
        (Role::Tool, "tool"),
    ] {
        let value = serde_json::to_value(Message::text(role, "x")).expect("serializes");
        assert_eq!(value["role"], name);
    }
}

#[test]
fn a_tool_message_names_the_call_it_answers() {
    let value = serde_json::to_value(Message::tool("call_1", "42")).expect("serializes");
    assert_eq!(
        value,
        json!({ "role": "tool", "content": "42", "tool_call_id": "call_1" })
    );
}

#[test]
fn a_replayed_tool_call_turn_serializes_in_the_openai_function_shape() {
    let round = tool_round(&[echo()]);
    let body = build_request_body(&round.messages, None, &round.options).expect("the body builds");
    assert_eq!(check_openai_tool_calls(&body), Ok(()), "{body}");
    let call = &body["messages"][1]["tool_calls"][0];
    assert_eq!(call["id"], "call_1");
    assert_eq!(call["type"], "function");
    assert_eq!(call["function"]["name"], "example_test_echo");
    assert_eq!(call["function"]["arguments"], "{\"value\":\"one\"}");
    assert_eq!(body["messages"][2]["role"], "tool");
    assert_eq!(body["messages"][2]["tool_call_id"], "call_1");
    assert_eq!(body["messages"][2]["content"], "echoed: one");
}

#[test]
fn the_openai_check_names_each_way_a_replayed_call_breaks_the_schema() {
    let round = tool_round(&[echo()]);
    let replayed =
        build_request_body(&round.messages, None, &round.options).expect("the body builds");
    let cases = [
        (
            json!({ "id": "call_1", "function": { "name": "echo", "arguments": "{}" } }),
            ".type must be the string \"function\"",
        ),
        (
            json!({ "id": " ", "type": "function", "function": { "name": "echo", "arguments": "{}" } }),
            ".id was blank",
        ),
        (
            json!({ "type": "function", "function": { "name": "echo", "arguments": "{}" } }),
            " had no string id",
        ),
        (
            json!({ "id": "call_1", "type": "function", "name": "echo", "arguments": "{}" }),
            ".function was not an object",
        ),
        (
            json!({ "id": "call_1", "type": "function", "function": { "name": "", "arguments": "{}" } }),
            ".function.name was blank",
        ),
        (
            json!({ "id": "call_1", "type": "function", "function": { "name": "echo", "arguments": { "value": "one" } } }),
            ".function.arguments was not a JSON-encoded string",
        ),
        (
            json!({ "id": "call_1", "type": "function", "function": { "name": "echo", "arguments": "{oops" } }),
            ".function.arguments was not valid JSON",
        ),
        (
            json!({ "id": "call_1", "type": "function", "function": { "name": "echo", "arguments": "[1]" } }),
            ".function.arguments did not decode to a JSON object",
        ),
    ];
    for (call, expected) in cases {
        let mut body = replayed.clone();
        body["messages"][1]["tool_calls"][0] = call;
        let violation = check_openai_tool_calls(&body).expect_err("the call breaks the schema");
        assert!(
            violation.starts_with("messages[1].tool_calls[0]") && violation.contains(expected),
            "expected {expected:?}, got {violation:?}"
        );
    }
}

#[test]
fn messages_go_out_verbatim_in_order() {
    let messages = [
        Message::text(Role::User, "draft text"),
        Message::text(Role::Assistant, "done"),
        Message::tool("call_1", "echoed: one"),
    ];
    let body =
        build_request_body(&messages, None, &CompletionOptions::new("m")).expect("the body builds");
    assert_eq!(
        body["messages"],
        json!([
            { "role": "user", "content": "draft text" },
            { "role": "assistant", "content": "done" },
            { "role": "tool", "content": "echoed: one", "tool_call_id": "call_1" },
        ])
    );
}

#[test]
fn each_tool_is_wrapped_as_a_function_with_its_schema_in_order() {
    let (_, _, schema) = echo();
    let round = tool_round(&[
        echo(),
        ("grab", "Grab a value", json!({ "type": "object" })),
    ]);
    let body = build_request_body(
        &[Message::text(Role::User, "hi")],
        Some(&round.tools),
        &CompletionOptions::new("m"),
    )
    .expect("the body builds");
    assert_eq!(
        body["tools"],
        json!([
            {
                "type": "function",
                "function": {
                    "name": "example_test_echo",
                    "description": "Echo a value.",
                    "parameters": schema,
                },
            },
            {
                "type": "function",
                "function": {
                    "name": "example_test_grab",
                    "description": "Grab a value",
                    "parameters": { "type": "object" },
                },
            },
        ])
    );
}

#[test]
fn unset_options_send_no_option_fields() {
    let body = build_request_body(
        &[Message::text(Role::User, "hi")],
        None,
        &CompletionOptions::new("analyst"),
    )
    .expect("the body builds");
    assert_eq!(body["model"], "analyst");
    for field in ["temperature", "max_tokens", "chat_template_kwargs"] {
        assert!(body.get(field).is_none(), "{field} is absent: {body}");
    }
}

#[test]
fn the_body_always_streams_and_asks_for_usage() {
    let body = build_request_body(
        &[Message::text(Role::User, "hi")],
        None,
        &CompletionOptions::new("analyst"),
    )
    .expect("the body builds");
    assert_eq!(body["model"], "analyst");
    assert_eq!(body["stream"], true);
    assert_eq!(body["stream_options"]["include_usage"], true);
    assert!(body.get("tools").is_none(), "no tools field without tools");
    assert!(body.get("temperature").is_none());
}

#[test]
fn options_and_tools_reach_the_body() {
    let options = CompletionOptions::new("analyst")
        .with_temperature(0.0)
        .expect("0.0 is valid")
        .with_max_tokens(NonZeroU32::new(128).expect("128 is non-zero"))
        .with_thinking(false);
    let round = tool_round(&[("echo", "Echo.", json!({ "type": "object" }))]);
    let body = build_request_body(
        &[Message::text(Role::User, "hi")],
        Some(&round.tools),
        &options,
    )
    .expect("the body builds");
    assert_eq!(body["temperature"], 0.0);
    assert_eq!(body["max_tokens"], 128);
    assert_eq!(body["chat_template_kwargs"]["enable_thinking"], false);
    assert_eq!(body["tool_choice"], "auto");
    assert_eq!(body["tools"][0]["type"], "function");
    assert_eq!(body["tools"][0]["function"]["name"], "example_test_echo");
}

#[test]
fn an_empty_tool_list_sends_no_tools_field() {
    let body = build_request_body(
        &[Message::text(Role::User, "hi")],
        Some(&[]),
        &CompletionOptions::new("m"),
    )
    .expect("the body builds");
    assert!(body.get("tools").is_none());
    assert!(body.get("tool_choice").is_none());
}

#[test]
fn messages_that_do_not_write_as_chat_messages_are_an_invalid_request() {
    let options = CompletionOptions::new("m");
    let not_an_array = build_request_body(&[json!("hello")], None, &options);
    assert_eq!(
        not_an_array.expect_err("a bare string has no role").code,
        ErrorCode::InvalidValue
    );
    let no_role = build_request_body(&[json!({ "content": "hi" })], None, &options);
    let error = no_role.expect_err("a message needs a role");
    assert_eq!(error.code, ErrorCode::InvalidValue);
    assert!(
        error.prose.ends_with("message 0 has no string `role`"),
        "{}",
        error.prose
    );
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
