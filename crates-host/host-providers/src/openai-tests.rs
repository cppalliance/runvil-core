use crate::test_support::{assistant, body, call, request};
use crate::{Dialect::OpenAi, encode_request};
use runvil_context::{InferenceRequest, SharedItem};
use runvil_types::{
    BlockContent, ErrorCode, ErrorFact, ImageSource, InferenceOptions, MessageBlock, MessageRole,
    ModelId, ProviderReplayData, SamplingTemperature, ThinkingRequest, ToolCall, ToolDescriptor,
    ToolExecutor, ToolOffer, ToolReply,
};
use serde_json::{Value, json};
use std::num::NonZeroU32;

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
fn the_openai_check_names_each_way_a_replayed_call_breaks_the_schema() {
    let replayed = replayed();
    assert_eq!(check_openai_tool_calls(&replayed), Ok(()));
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
fn stock_prompt_always_streams_asks_for_usage_and_omits_unset_options_and_tools() {
    let req = InferenceRequest::prompt(ModelId::new("local", "analyst").unwrap(), "hi");
    assert_eq!(
        encode_request(OpenAi, &req).unwrap(),
        json!({
            "model":"analyst","messages":[{"role":"user","content":"hi"}],
            "stream":true,"stream_options":{"include_usage":true}
        })
    );
}

#[test]
fn adjacent_user_and_assistant_fragments_use_different_separators() {
    let encoded = body(
        OpenAi,
        vec![
            SharedItem::system("rule"),
            SharedItem::system("two"),
            SharedItem::user("draft"),
            SharedItem::user(""),
            SharedItem::user("text"),
            SharedItem::assistant("do"),
            SharedItem::assistant("ne"),
            SharedItem::user("next"),
        ],
    );
    assert_eq!(
        encoded["messages"],
        json!([
            {"role":"system","content":"rule\n\ntwo"},
            {"role":"user","content":"draft\n\ntext"},
            {"role":"assistant","content":"done"},
            {"role":"user","content":"next"}
        ])
    );
}

#[test]
fn mistral_replays_ordered_assistant_chunks_only_on_its_own_route() {
    let thought = |text: &str| {
        MessageBlock::new(BlockContent::Reasoning {
            text: Some(text.into()),
        })
    };
    let history = request(vec![
        SharedItem::user("calculate"),
        assistant(vec![
            thought("first"),
            MessageBlock::text("one"),
            thought("second"),
            MessageBlock::text("two"),
        ]),
        SharedItem::user("continue"),
    ]);
    let body = crate::encode_for_provider("mistral", OpenAi, &history).unwrap();
    assert_eq!(
        body["messages"],
        json!([
            {"role":"user","content":"calculate"},
            {"role":"assistant","content":[
                {"type":"thinking","thinking":[{"type":"text","text":"first"}]},
                {"type":"text","text":"one"},
                {"type":"thinking","thinking":[{"type":"text","text":"second"}]},
                {"type":"text","text":"two"}
            ]},
            {"role":"user","content":"continue"}
        ])
    );
    for provider in ["", "openai", "openrouter"] {
        assert!(crate::encode_for_provider(provider, OpenAi, &history).is_err());
    }
    let misplaced = request(vec![
        assistant(vec![call("id", "f"), thought("too late")]),
        SharedItem::tool("id", "ok"),
    ]);
    assert!(crate::encode_for_provider("mistral", OpenAi, &misplaced).is_err());
}

#[test]
fn mistral_signature_and_closed_flag_belong_on_the_thinking_chunk() {
    let thought = MessageBlock::new(BlockContent::Reasoning {
        text: Some("trace".into()),
    })
    .with_replay(ProviderReplayData {
        provider: "openai".into(),
        format: "mistral_thinking.v1".into(),
        payload: json!({"signature":"sig","closed":true}),
    });
    let mut turn = vec![assistant(vec![thought, MessageBlock::text("answer")])];
    let encode = |provider: &str, messages: &[SharedItem]| {
        crate::encode_for_provider(provider, OpenAi, &request(messages.to_vec()))
    };
    assert_eq!(
        encode("mistral", &turn).unwrap()["messages"][0],
        json!({"role":"assistant","content":[
            {"type":"thinking","thinking":[{"type":"text","text":"trace"}],"signature":"sig","closed":true},
            {"type":"text","text":"answer"}
        ]})
    );
    assert!(encode("openai", &turn).is_err());
    for invalid in [
        json!({}),
        json!({"signature":""}),
        json!({"closed":"false"}),
        json!({"closed":true,"other":"extra"}),
    ] {
        let mut blocks: Vec<_> = turn[0].blocks.iter().map(|b| (**b).clone()).collect();
        blocks[0].replay.as_mut().unwrap().payload = invalid;
        turn[0] = assistant(blocks);
        assert!(encode("mistral", &turn).is_err());
    }
}

#[test]
fn typed_multimodal_parts_use_openai_content_arrays() {
    let url = "data:image/png;base64,AAAA";
    let encoded = body(
        OpenAi,
        vec![
            SharedItem::new(
                MessageRole::User,
                vec![
                    MessageBlock::text("look"),
                    MessageBlock::new(BlockContent::Image(ImageSource { url: url.into() })),
                ],
            ),
            SharedItem::user("now"),
        ],
    );
    assert_eq!(
        encoded["messages"],
        json!([{"role":"user","content":[
            {"type":"text","text":"look"},{"type":"image_url","image_url":{"url":url}},
            {"type":"text","text":"\n\n"},{"type":"text","text":"now"}
        ]}])
    );
}

#[test]
fn effort_only_routes_require_a_level_unless_the_default_is_known_active() {
    let encode = |provider, model| {
        let req = InferenceRequest::prompt(ModelId::new("test", model).unwrap(), "hi")
            .with_options(InferenceOptions::default().with_thinking(ThinkingRequest::Enabled));
        crate::encode_for_provider(provider, OpenAi, &req)
    };
    for provider in [
        "openai", "xai", "cohere", "groq", "stepfun", "moonshot", "mistral",
    ] {
        let error = encode(provider, "unlisted").unwrap_err();
        assert_eq!(error.facts[&ErrorFact::Reason], "unknown_capability");
    }
    let error = encode("openai", "gpt-5.4-mini").unwrap_err();
    assert_eq!(error.facts[&ErrorFact::Reason], "unknown_capability");
    for (provider, model) in [("xai", "grok-4.3"), ("moonshot", "kimi-k3")] {
        let body = encode(provider, model).unwrap();
        assert!(body.get("reasoning_effort").is_none());
    }
}

#[test]
fn options_and_ordered_tool_definitions_use_effective_names() {
    let schema = json!({"type":"object","properties":{"q":{"type":"string"}}});
    let fetch = ToolDescriptor::new("fetch", "Fetch.", schema.clone())
        .with_pack("web")
        .with_wire_name("WebFetch");
    let echo =
        ToolDescriptor::new("echo", "Echo.", json!({"type":"object"})).with_pack("example/test");
    let req = InferenceRequest::new(
        ModelId::new("test", "m").unwrap(),
        vec![SharedItem::user("go")],
        vec![ToolOffer::from(&fetch), ToolOffer::from(&echo)],
        InferenceOptions {
            temperature: Some(SamplingTemperature::new(0.0).unwrap()),
            max_tokens: NonZeroU32::new(128),
            ..InferenceOptions::default()
        },
    )
    .unwrap();
    let encoded = encode_request(OpenAi, &req).unwrap();
    assert_eq!(encoded["max_tokens"], 128);
    assert_eq!(encoded["temperature"], 0.0);
    assert!(encoded.get("chat_template_kwargs").is_none());
    assert_eq!(encoded["tool_choice"], "auto");
    assert_eq!(
        encoded["tools"],
        json!([
            {"type":"function","function":{"name":"WebFetch","description":"Fetch.","parameters":schema}},
            {"type":"function","function":{"name":"example_test_echo","description":"Echo.","parameters":{"type":"object"}}}
        ])
    );
    for mode in [
        ThinkingRequest::Enabled,
        ThinkingRequest::Disabled,
        ThinkingRequest::Adaptive,
    ] {
        let req = req.clone().with_options(InferenceOptions {
            thinking: Some(mode),
            ..InferenceOptions::default()
        });
        assert!(encode_request(OpenAi, &req).is_err());
    }
}

#[test]
fn invalid_wire_names_schemas_and_collisions_fail_at_request_construction() {
    let schema = json!({"type":"object"});
    let packed = ToolDescriptor::new("fetch", "Fetch.", schema.clone()).with_pack("web");
    let direct = ToolDescriptor::new("web_fetch", "Fetch.", schema.clone());
    let build = |tools: Vec<ToolDescriptor>| {
        InferenceRequest::new(
            ModelId::new("test", "m").unwrap(),
            vec![SharedItem::user("go")],
            tools.iter().map(ToolOffer::from).collect(),
            InferenceOptions::default(),
        )
    };
    for (tools, reason) in [
        (
            vec![ToolDescriptor::new("1search", "d", schema)],
            "invalid_name",
        ),
        (
            vec![ToolDescriptor::new("search", "d", json!("scalar"))],
            "non_object_schema",
        ),
        (vec![packed.clone(), direct.clone()], "duplicate_name"),
    ] {
        let error = build(tools).unwrap_err();
        assert_eq!(error.code, ErrorCode::ToolSchemaInvalid);
        assert_eq!(error.facts[&ErrorFact::Reason], reason);
    }
    let req = build(vec![packed, direct.with_wire_name("DirectWebFetch")]).unwrap();
    let encoded = encode_request(OpenAi, &req).unwrap();
    assert_eq!(encoded["tools"][0]["function"]["name"], "web_fetch");
    assert_eq!(encoded["tools"][1]["function"]["name"], "DirectWebFetch");
}

fn replayed() -> Value {
    let first =
        ToolCall::from_parts("call_1", "example_test_echo", json!({"value":"one"})).unwrap();
    let second = ToolCall::from_parts("call_2", "find", json!({})).unwrap();
    let failed = ToolReply::error(&second, "unavailable");
    body(
        OpenAi,
        vec![
            SharedItem::user("go"),
            SharedItem::assistant("checking"),
            assistant(vec![
                MessageBlock::tool_call(first),
                MessageBlock::tool_call(second),
            ]),
            SharedItem::tool("call_1", "echoed: one"),
            SharedItem::tool_reply(failed),
        ],
    )
}

#[test]
fn a_replayed_turn_preserves_function_shape_json_strings_and_separate_results() {
    let encoded = replayed();
    assert_eq!(
        encoded["messages"],
        json!([
            {"role":"user","content":"go"},
            {"role":"assistant","content":"checking","tool_calls":[
                {"id":"call_1","type":"function","function":{"name":"example_test_echo","arguments":"{\"value\":\"one\"}"}},
                {"id":"call_2","type":"function","function":{"name":"find","arguments":"{}"}}
            ]},
            {"role":"tool","tool_call_id":"call_1","content":"echoed: one"},
            {"role":"tool","tool_call_id":"call_2","content":"{\"error\":\"unavailable\"}"}
        ])
    );
}

#[test]
fn compatibility_signatures_require_the_exact_format_position_and_payload_size() {
    let signed = |payload| ProviderReplayData {
        provider: "openai".into(),
        format: "google_thought_signature.v1".into(),
        payload,
    };
    let encode = |data| {
        let history = vec![
            assistant(vec![call("id", "f").with_replay(data)]),
            SharedItem::tool("id", "ok"),
        ];
        encode_request(OpenAi, &request(history))
    };
    let limit = crate::replay::MAX_REPLAY_BYTES - json!({"signature":""}).to_string().len();
    let sig = "a".repeat(limit);
    let body = encode(signed(json!({"signature":sig}))).unwrap();
    assert_eq!(
        body["messages"][0]["tool_calls"][0]["extra_content"]["google"]["thought_signature"],
        sig
    );
    for data in [
        signed(json!({"signature":format!("{sig}a")})),
        signed(json!({"signature":"s","extra":true})),
        signed(json!({"signature":" "})),
        ProviderReplayData {
            format: "unknown.v1".into(),
            ..signed(json!({"signature":"s"}))
        },
    ] {
        assert_eq!(encode(data).unwrap_err().code, ErrorCode::InvalidValue);
    }
    let misplaced = MessageBlock::text("x").with_replay(signed(json!({"signature":"s"})));
    assert!(encode_request(OpenAi, &request(vec![assistant(vec![misplaced])])).is_err());
}

#[test]
fn unrepresentable_calls_and_untyped_messages_are_rejected() {
    let provider = ToolCall::from_parts("id", "f", json!({}))
        .unwrap()
        .with_executor(ToolExecutor::Provider);
    for history in [
        vec![assistant(vec![MessageBlock::tool_call(provider)])],
        vec![assistant(vec![
            MessageBlock::new(BlockContent::Refusal { text: "no".into() }),
            MessageBlock::text("after"),
        ])],
        vec![
            assistant(vec![call("id", "f"), MessageBlock::text("after")]),
            SharedItem::tool("id", "done"),
        ],
    ] {
        assert!(encode_request(OpenAi, &request(history)).is_err());
    }
    for malformed in [json!("hello"), json!({"content":"hi"})] {
        assert!(serde_json::from_value::<SharedItem>(malformed).is_err());
    }
}
