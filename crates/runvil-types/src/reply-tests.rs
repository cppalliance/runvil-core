//! Validation, replay, and wire tests for a finished model turn.

use serde_json::{Value, json};

use super::*;
use crate::error::{ErrorCode, ErrorFact};
use crate::{ClientTiming, Image, InferenceRequest, ModelId, ProviderData, ResultPart};

const EMPTY_REPLY_PHRASE: &str = "the model replied with no text and no tool calls";
const INVALID_PARTS_PHRASE: &str = "the completion was built from invalid parts";

fn pong(model: &str) -> InferenceResponse {
    InferenceResponse::text(model, "pong").expect("a text response builds")
}

fn json_object() -> Value {
    json!({"type": "object", "properties": {}})
}

#[test]
fn tool_arguments_view_exposes_no_raw_value() {
    let call = ToolCall::from_parts("call_1", "search", json!({"query": "rust", "limit": 5}))
        .expect("a whole call");
    let args = call.arguments();
    assert!(!args.is_empty());
    assert!(args.contains("query"));
    assert!(!args.contains("absent"));
    let iter: ArgumentNames<'_> = args.names();
    let mut names: Vec<_> = iter.collect();
    names.sort_unstable();
    assert_eq!(names, ["limit", "query"]);
    assert_eq!(
        args.names().size_hint(),
        (2, Some(2)),
        "the key iterator's hint matches the map it reads"
    );
    let json = args.to_json_string();
    assert!(json.contains("\"query\":\"rust\""), "got {json}");
}

#[test]
fn an_arguments_view_of_an_empty_object_serializes_as_an_empty_object() {
    let call = ToolCall::from_parts("call_1", "noop", json!({})).expect("a whole call");
    let args = call.arguments();
    assert_eq!(
        args.to_json_string(),
        "{}",
        "empty arguments are still a JSON object, never a blank string"
    );
    assert!(args.is_empty(), "an object with no keys is empty");
    assert!(!args.contains("anything"));
    assert_eq!(args.names().count(), 0);
    assert_eq!(
        args.names().size_hint(),
        (0, Some(0)),
        "the key iterator's hint matches the map it reads"
    );
}

#[test]
fn tool_call_exposes_its_parsed_arguments_map() {
    let call =
        ToolCall::from_parts("call_1", "search", json!({"query": "rust"})).expect("a whole call");
    assert_eq!(Value::Object(call.arguments), json!({ "query": "rust" }));
}

#[test]
fn from_parts_refuses_a_blank_id_a_blank_name_and_non_object_arguments() {
    let object = || json!({ "url": "x" });
    for (id, name, arguments, label, expected) in [
        (
            " ",
            "fetch",
            object(),
            "blank id",
            format!("{INVALID_PARTS_PHRASE}: tool call id was blank"),
        ),
        (
            "call_1",
            "\t",
            object(),
            "blank name",
            format!("{INVALID_PARTS_PHRASE}: tool call name was blank"),
        ),
        (
            "call_1",
            "fetch",
            Value::Null,
            "null arguments",
            format!("{INVALID_PARTS_PHRASE}: tool call arguments were not a JSON object"),
        ),
        (
            "call_1",
            "fetch",
            json!("{}"),
            "string arguments",
            format!("{INVALID_PARTS_PHRASE}: tool call arguments were not a JSON object"),
        ),
        (
            "call_1",
            "fetch",
            json!([1]),
            "array arguments",
            format!("{INVALID_PARTS_PHRASE}: tool call arguments were not a JSON object"),
        ),
    ] {
        let error = ToolCall::from_parts(id, name, arguments).expect_err(label);
        assert_eq!(
            error.code,
            ErrorCode::InvalidParts,
            "{label} must be refused"
        );
        assert_eq!(error.to_string(), expected);
    }
    let call = ToolCall::from_parts("call_1", "fetch", object()).expect("a whole call is accepted");
    assert_eq!((call.id(), call.name()), ("call_1", "fetch"));
}

#[test]
fn responses_refuse_empty_batches_and_duplicate_ids_and_accept_text() {
    let empty = InferenceResponse::tool_calls("m", vec![]).expect_err("an empty batch is refused");
    assert_eq!(empty.code, ErrorCode::EmptyReply);
    assert_eq!(empty.to_string(), EMPTY_REPLY_PHRASE);
    assert_eq!(empty.facts.get(&ErrorFact::FinishReason), None);
    let call = ToolCall::from_parts("call_1", "fetch", json_object()).expect("a whole call");
    let duplicate = InferenceResponse::tool_calls("m", vec![call.clone(), call.clone()])
        .expect_err("a duplicate id is refused");
    assert_eq!(duplicate.code, ErrorCode::InvalidParts);
    assert_eq!(
        duplicate.to_string(),
        format!(
            "{INVALID_PARTS_PHRASE}: duplicate tool call id at call 2 (matches call 1) within one turn"
        )
    );
    assert!(
        !duplicate.prose.contains("call_1"),
        "the provider id stays out of prose: {duplicate}"
    );
    assert_eq!(pong("m").model(), "m");
    InferenceResponse::tool_calls("m", vec![call]).expect("a batch of distinct calls is accepted");
}

#[test]
fn text_has_a_normal_stop_and_default_local_metadata() {
    let completion = pong("m");
    assert_eq!(completion.metrics(), None);
    assert_eq!(completion.raw(), None);
    assert_eq!(completion.stop_reason(), &StopReason::Stop);
    assert_eq!(completion.reasoning_content(), None);
    assert!(completion.metadata_diagnostics().is_empty());
    assert_eq!(
        completion.exchange(vec![]).expect("plain turn"),
        completion.output()
    );
}

#[test]
fn only_usage_crosses_the_wire_and_journal_fields_restore_exactly() {
    let usage = Usage::new(7, 3, 10);
    let metrics = CallMetrics::new()
        .with_usage(Some(usage.clone()))
        .with_client(Some(ClientTiming::new(2.5)));
    let request = json!({ "model": "m", "messages": [] });
    let response = json!({ "choices": [] });
    let completion = pong("m")
        .with_metrics(metrics.clone())
        .with_raw(RawExchange::new(request.clone(), response.clone()))
        .with_metadata_diagnostics(vec!["old".into()])
        .with_metadata_diagnostics(vec!["local".into()]);
    assert_eq!(completion.metrics(), Some(&metrics));
    let raw = completion.raw().expect("the raw exchange was attached");
    assert_eq!(raw.request(), &request);
    assert_eq!(raw.response(), &response);
    assert_eq!(completion.metadata_diagnostics(), ["local"]);
    let wire = json!(completion);
    assert_eq!(
        wire,
        json!({
            "model":"m","output":[Message::assistant("pong")],"stop_reason":"stop","usage":usage
        })
    );
    let decoded: InferenceResponse = serde_json::from_value(wire).expect("wire reply");
    assert_eq!(decoded.usage(), Some(&usage));
    assert_eq!(
        decoded.metrics(),
        Some(&CallMetrics::new().with_usage(Some(usage)))
    );
    assert_eq!(decoded.raw(), None);
    assert!(decoded.metadata_diagnostics().is_empty());
    let restored = InferenceResponse::new(
        decoded.model(),
        decoded.output().to_vec(),
        decoded.stop_reason().clone(),
    )
    .expect("restore")
    .with_metrics(metrics)
    .with_raw(raw.clone())
    .with_metadata_diagnostics(completion.metadata_diagnostics().to_vec());
    assert_eq!(restored, completion);
}

#[test]
fn with_model_replaces_the_served_model_name_and_keeps_the_rest() {
    let completion = pong("reported").with_model("routed").expect("model name");
    assert_eq!(completion.model(), "routed");
    assert_eq!(completion.stop_reason(), &StopReason::Stop);
    assert_eq!(completion.visible_text(), "pong");
    assert!(completion.with_model(" ").is_err());
}

#[test]
fn signed_turn_becomes_the_next_request_without_losing_the_empty_reasoning() {
    let fixture = include_str!("../tests/fixtures/signed-turn.json");
    let turn: InferenceResponse = serde_json::from_str(fixture).expect("mixed reply");
    let wire: Value = serde_json::from_str(fixture).expect("fixture");
    assert_eq!(json!(turn), wire);
    assert_eq!(turn.reasoning_content().as_deref(), Some(""));
    assert_eq!(turn.visible_text(), "I'll check VERSION.");
    let calls = turn.pending_calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].arguments["path"], "VERSION");
    let result = ToolResult::text(calls[0], "1.4.0");
    let mut history = vec![Message::user("Which version do we ship?")];
    history.extend(turn.exchange(vec![result]).expect("complete"));
    let next = InferenceRequest::new(
        ModelId::new("test", "claude").expect("id"),
        history,
        vec![],
        crate::InferenceOptions::default(),
    )
    .expect("next turn");
    assert_eq!(json!(next.messages())[1], wire["output"][0]);
    assert_eq!(
        json!(next.messages())[2],
        json!({
            "role":"tool","blocks":[{"type":"tool_result","call_id":"toolu_7","is_error":false,
                "content":[{"type":"text","text":"1.4.0"}]}]
        })
    );
    let decoded: Vec<Message> = serde_json::from_value(json!(next.messages())).unwrap();
    assert_eq!(decoded, next.messages());
}

#[test]
fn a_gemini_signature_stays_on_the_call_block() {
    let plain = ToolCall::from_parts("call_1", "search", json!({"q": "rust"})).expect("whole");
    assert_eq!(
        json!(plain),
        json!({"id":"call_1","name":"search","arguments":{"q":"rust"},"executor":"client"})
    );
    let data = ProviderData {
        provider: "gemini".into(),
        format: "thought_signature.v1".into(),
        payload: json!({"signature":"c2lnXzE="}),
    };
    let signed = Block::tool_call(plain).with_replay(data.clone());
    let message = Message::new(Role::Assistant, vec![Block::text("Checking"), signed]);
    let reply = InferenceResponse::new("gemini", vec![message], StopReason::Stop)
        .expect("normal stop with complete calls");
    let decoded: InferenceResponse = serde_json::from_value(json!(reply)).expect("decoded turn");
    assert_eq!(decoded, reply);
    let result = ToolResult::text(decoded.pending_calls()[0], "found");
    let history = decoded.exchange(vec![result]).expect("paired");
    assert_eq!(history[0].blocks[0].replay, None);
    assert_eq!(history[0].blocks[1].replay, Some(data));
}

fn call(id: &str) -> ToolCall {
    ToolCall::from_parts(id, "echo", json!({})).expect("valid call")
}

#[test]
fn parallel_results_follow_client_call_order_across_output_items() {
    let data = ProviderData {
        provider: "mock".into(),
        format: "item.v1".into(),
        payload: json!({"id":"opaque"}),
    };
    let provider = call("remote").with_executor(Executor::Provider);
    let first = Message {
        role: Role::Assistant,
        blocks: vec![
            Block::new(BlockKind::Reasoning {
                text: Some("one".into()),
            }),
            Block::text("before "),
            Block::tool_call(call("a")),
            Block::new(BlockKind::Opaque(data.clone())),
            Block::tool_call(provider.clone()),
        ],
        replay: Some(data),
    };
    let second = Message::new(
        Role::Assistant,
        vec![
            Block::tool_call(call("b")),
            Block::new(BlockKind::Reasoning {
                text: Some("two".into()),
            }),
            Block::text("after"),
        ],
    );
    let output = vec![first, second];
    let reply =
        InferenceResponse::new("m", output.clone(), StopReason::ToolCalls).expect("mixed turn");
    assert_eq!(
        serde_json::from_value::<InferenceResponse>(json!(reply)).expect("decode"),
        reply
    );
    assert_eq!(reply.visible_text(), "before after");
    assert_eq!(reply.reasoning_content().as_deref(), Some("onetwo"));
    let calls = reply.pending_calls();
    assert_eq!(calls.iter().map(|c| c.id()).collect::<Vec<_>>(), ["a", "b"]);
    let a = ToolResult::error(calls[0], "denied");
    let mut b = ToolResult::text(calls[1], "diagram");
    b.content.push(ResultPart::Image(Image {
        url: "data:image/png;base64,AA".into(),
    }));
    let exchange = reply
        .exchange(vec![b.clone(), a.clone()])
        .expect("out of order");
    assert_eq!(&exchange[..2], output);
    assert_eq!(exchange[2], Message::tool_result(a.clone()));
    assert_eq!(exchange[3], Message::tool_result(b.clone()));
    assert_eq!(
        serde_json::from_value::<Vec<Message>>(json!(exchange)).expect("replay"),
        exchange
    );
    let mut malformed = b.clone();
    malformed.content.clear();
    for invalid in [
        vec![a.clone()],
        vec![a.clone(), a.clone()],
        vec![a.clone(), malformed],
        vec![a.clone(), b.clone(), ToolResult::text(&provider, "again")],
        vec![a.clone(), ToolResult::text(&call("unexpected"), "other")],
    ] {
        assert!(reply.exchange(invalid).is_err());
    }
    let handled = InferenceResponse::tool_calls("m", vec![provider]).expect("remote work");
    assert!(handled.pending_calls().is_empty());
    assert_eq!(
        handled.exchange(vec![]).expect("already handled"),
        handled.output()
    );
}

#[test]
fn malformed_or_interrupted_output_is_rejected_on_both_paths() {
    let item = Message::new(Role::Assistant, vec![Block::tool_call(call("a"))]);
    let mut invalid = call("b");
    invalid.name.clear();
    let bad_data = ProviderData {
        provider: " ".into(),
        format: "v1".into(),
        payload: json!({}),
    };
    for (output, reason) in [
        (vec![], StopReason::Stop),
        (
            vec![Message::new(Role::Assistant, vec![])],
            StopReason::Stop,
        ),
        (vec![Message::user("wrong speaker")], StopReason::Stop),
        (vec![Message::assistant("text")], StopReason::ToolCalls),
        (vec![item.clone(), item.clone()], StopReason::Stop),
        (vec![item.clone()], StopReason::Length),
        (vec![item.clone()], StopReason::ContentFilter),
        (vec![item], StopReason::Unknown("other".into())),
        (
            vec![Message::new(
                Role::Assistant,
                vec![Block::tool_call(invalid)],
            )],
            StopReason::Stop,
        ),
        (
            vec![Message::new(
                Role::Assistant,
                vec![Block::text("x").with_replay(bad_data.clone())],
            )],
            StopReason::Stop,
        ),
        (
            vec![Message::new(
                Role::Assistant,
                vec![Block::new(BlockKind::Opaque(bad_data))],
            )],
            StopReason::Stop,
        ),
    ] {
        let wire = json!({"model":"m","output":output,"stop_reason":reason});
        assert!(
            InferenceResponse::new("m", output, reason).is_err(),
            "{wire}"
        );
        assert!(
            serde_json::from_value::<InferenceResponse>(wire.clone()).is_err(),
            "{wire}"
        );
    }
    let unknown = InferenceResponse::new(
        "m",
        vec![Message::assistant("ok")],
        StopReason::Unknown("other".into()),
    )
    .expect("unknown label on text");
    assert_eq!(
        serde_json::from_value::<InferenceResponse>(json!(unknown)).expect("unknown preserved"),
        unknown
    );
}

#[test]
fn decoding_requires_complete_typed_data_and_disallows_local_metadata() {
    let reply = InferenceResponse::tool_calls("m", vec![call("a")]).expect("valid turn");
    for (key, value) in [
        ("name", json!(" ")),
        ("id", json!("")),
        ("arguments", json!("{}")),
        ("arguments", json!([])),
        ("executor", json!("other")),
        ("thought_signature", json!("old")),
    ] {
        let mut wire = json!(reply);
        wire["output"][0]["blocks"][0][key] = value;
        assert!(
            serde_json::from_value::<InferenceResponse>(wire).is_err(),
            "{key}"
        );
    }
    for field in ["raw", "metadata_diagnostics", "metrics"] {
        let mut wire = json!(reply);
        wire[field] = json!({});
        assert!(serde_json::from_value::<InferenceResponse>(wire).is_err());
    }
    for result in [
        json!({"call_id":"a","is_error":false,"content":[]}),
        json!({"call_id":"a","is_error":false,"content":[{"type":"tool_call"}]}),
        json!({"call_id":" ","is_error":false,"content":[{"type":"text","text":""}]}),
    ] {
        assert!(serde_json::from_value::<ToolResult>(result).is_err());
    }
}
