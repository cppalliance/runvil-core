//! Validation, replay, and wire tests for a finished model turn.

use serde_json::{Value, json};

use super::*;
use crate::error::{ErrorCode, ErrorFact};
use crate::{ClientTimings, ImageSource, ProviderReplayData, ToolReplyPart};

const EMPTY_REPLY_PHRASE: &str = "the model replied with no text and no tool calls";

fn pong(model: &str) -> InferenceResponse {
    InferenceResponse::text(model, "pong").expect("a text response builds")
}

#[test]
fn responses_refuse_empty_batches_and_duplicate_ids_and_accept_text() {
    let empty = InferenceResponse::tool_calls("m", vec![]).expect_err("an empty batch is refused");
    assert_eq!(empty.code, ErrorCode::EmptyReply);
    assert_eq!(empty.to_string(), EMPTY_REPLY_PHRASE);
    assert_eq!(empty.facts.get(&ErrorFact::FinishReason), None);
    let call = call("call_1");
    let duplicate = InferenceResponse::tool_calls("m", vec![call.clone(), call.clone()])
        .expect_err("a duplicate id is refused");
    assert_eq!(duplicate.code, ErrorCode::InvalidParts);
    assert_eq!(
        duplicate.to_string(),
        format!(
            "{}: duplicate tool call id at call 2 (matches call 1) within one turn",
            crate::phrase(ErrorCode::InvalidParts)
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
    assert_eq!(completion.reported_model, None);
    assert_eq!(completion.metrics(), None);
    assert_eq!(completion.raw(), None);
    assert_eq!(completion.stop_reason(), &InferenceStopReason::Stop);
    assert_eq!(completion.reasoning_content(), None);
    assert!(completion.metadata_diagnostics().is_empty());
    assert_eq!(
        completion.exchange(vec![]).expect("plain turn"),
        completion.output()
    );
}

#[test]
fn only_usage_crosses_the_wire_and_journal_fields_restore_exactly() {
    let usage = TokenUsage::new(7, 3, 10);
    let metrics = InferenceMetrics::new()
        .with_usage(Some(usage.clone()))
        .with_client(Some(ClientTimings::new(2.5)));
    let request = json!({ "model": "m", "messages": [] });
    let response = json!({ "choices": [] });
    let completion = pong("m")
        .with_metrics(metrics.clone())
        .with_raw(RawProviderExchange::new(request.clone(), response.clone()))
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
        Some(&InferenceMetrics::new().with_usage(Some(usage)))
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
fn relabeling_preserves_the_provider_name_locally() {
    let mut completion = pong("requested");
    completion.reported_model = Some("reported".into());
    let completion = completion.with_model("routed").expect("model name");
    assert_eq!(completion.model(), "routed");
    assert_eq!(completion.reported_model.as_deref(), Some("reported"));
    assert_eq!(completion.stop_reason(), &InferenceStopReason::Stop);
    assert_eq!(completion.visible_text(), "pong");
    let wire = json!(completion);
    assert_eq!(wire, json!(pong("routed")));
    let decoded: InferenceResponse = serde_json::from_value(wire).expect("wire reply");
    assert_eq!(decoded.reported_model, None);
    assert!(completion.with_model(" ").is_err());
}

#[test]
fn signed_turn_becomes_the_next_request_without_losing_the_empty_reasoning() {
    let fixture = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/signed-turn.json"
    ));
    let turn: InferenceResponse = serde_json::from_str(fixture).expect("mixed reply");
    let wire: Value = serde_json::from_str(fixture).expect("fixture");
    assert_eq!(json!(turn), wire);
    assert_eq!(turn.reasoning_content().as_deref(), Some(""));
    assert_eq!(turn.visible_text(), "I'll check VERSION.");
    let calls = turn.pending_calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].arguments["path"], "VERSION");
    let result = ToolReply::text(calls[0], "1.4.0");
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
            "role":"tool","blocks":[{"type":"tool_reply","call_id":"toolu_7","is_error":false,
                "content":[{"type":"text","text":"1.4.0"}]}]
        })
    );
    let decoded: Vec<Message> = serde_json::from_value(json!(next.messages())).unwrap();
    assert_eq!(decoded, next.messages());
}

#[test]
fn failed_tool_answer_and_stream_use_the_same_block_tag() {
    let call = ToolCall::from_parts("call_1", "fetch", json!({})).unwrap();
    let message = Message::tool_reply(ToolReply::error(&call, "denied"));
    let expected = json!({
        "role": "tool",
        "blocks": [{
            "type": "tool_reply", "call_id": "call_1", "is_error": true,
            "content": [{"type": "text", "text": "denied"}]
        }]
    });
    assert_eq!(json!(message), expected);
    assert_eq!(
        json!(crate::StreamBlockKind::ToolReply),
        expected["blocks"][0]["type"]
    );
    assert_eq!(
        serde_json::from_value::<Message>(expected).unwrap(),
        message
    );
}

#[test]
fn media_block_tags_describe_the_content() {
    for kind in ["image", "document"] {
        let wire = json!({"type":kind, "url":"https://example.com/file"});
        let block = serde_json::from_value::<MessageBlock>(wire.clone()).unwrap();
        assert_eq!(json!(block), wire);
    }
}

#[test]
fn a_gemini_signature_stays_on_the_call_block() {
    let plain = ToolCall::from_parts("call_1", "search", json!({"q": "rust"})).expect("whole");
    assert_eq!(
        json!(plain),
        json!({"id":"call_1","name":"search","arguments":{"q":"rust"},"executor":"client"})
    );
    let data = ProviderReplayData {
        provider: "gemini".into(),
        format: "thought_signature.v1".into(),
        payload: json!({"signature":"c2lnXzE="}),
    };
    let signed = MessageBlock::tool_call(plain).with_replay(data.clone());
    let message = Message::new(
        MessageRole::Assistant,
        vec![MessageBlock::text("Checking"), signed],
    );
    let reply = InferenceResponse::new("gemini", vec![message], InferenceStopReason::Stop)
        .expect("normal stop with complete calls");
    let decoded: InferenceResponse = serde_json::from_value(json!(reply)).expect("decoded turn");
    assert_eq!(decoded, reply);
    let result = ToolReply::text(decoded.pending_calls()[0], "found");
    let history = decoded.exchange(vec![result]).expect("paired");
    assert_eq!(history[0].blocks[0].replay, None);
    assert_eq!(history[0].blocks[1].replay, Some(data));
}

fn call(id: &str) -> ToolCall {
    ToolCall::from_parts(id, "echo", json!({})).expect("valid call")
}

#[test]
fn parallel_results_follow_client_call_order_across_output_items() {
    let data = ProviderReplayData {
        provider: "mock".into(),
        format: "item.v1".into(),
        payload: json!({"id":"opaque"}),
    };
    let provider = call("remote").with_executor(ToolExecutor::Provider);
    let first = Message {
        role: MessageRole::Assistant,
        blocks: vec![
            MessageBlock::new(BlockContent::Reasoning {
                text: Some("one".into()),
            }),
            MessageBlock::text("before "),
            MessageBlock::tool_call(call("a")),
            MessageBlock::new(BlockContent::Opaque(data.clone())),
            MessageBlock::tool_call(provider.clone()),
        ],
        replay: Some(data),
    };
    let second = Message::new(
        MessageRole::Assistant,
        vec![
            MessageBlock::tool_call(call("b")),
            MessageBlock::new(BlockContent::Reasoning {
                text: Some("two".into()),
            }),
            MessageBlock::text("after"),
        ],
    );
    let output = vec![first, second];
    let reply = InferenceResponse::new("m", output.clone(), InferenceStopReason::ToolCalls)
        .expect("mixed turn");
    assert_eq!(
        serde_json::from_value::<InferenceResponse>(json!(reply)).expect("decode"),
        reply
    );
    assert_eq!(reply.visible_text(), "before after");
    assert_eq!(reply.reasoning_content().as_deref(), Some("onetwo"));
    let calls = reply.pending_calls();
    assert_eq!(calls.iter().map(|c| c.id()).collect::<Vec<_>>(), ["a", "b"]);
    let mut pending = reply.iter_pending_calls();
    assert!(std::ptr::eq(pending.next().expect("first call"), calls[0]));
    assert!(std::ptr::eq(pending.next().expect("second call"), calls[1]));
    assert!(pending.next().is_none());
    let a = ToolReply::error(calls[0], "denied");
    let mut b = ToolReply::text(calls[1], "diagram");
    b.content.push(ToolReplyPart::Image(ImageSource {
        url: "data:image/png;base64,AA".into(),
    }));
    let exchange = reply
        .exchange(vec![b.clone(), a.clone()])
        .expect("out of order");
    assert_eq!(&exchange[..2], output);
    assert_eq!(exchange[2], Message::tool_reply(a.clone()));
    assert_eq!(exchange[3], Message::tool_reply(b.clone()));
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
        vec![a.clone(), b.clone(), ToolReply::text(&provider, "again")],
        vec![a.clone(), ToolReply::text(&call("unexpected"), "other")],
    ] {
        assert!(reply.exchange(invalid).is_err());
    }
    let handled = InferenceResponse::tool_calls("m", vec![provider]).expect("remote work");
    assert!(handled.pending_calls().is_empty());
    assert!(handled.iter_pending_calls().next().is_none());
    assert_eq!(
        handled.exchange(vec![]).expect("already handled"),
        handled.output()
    );
}

#[test]
fn malformed_or_interrupted_output_is_rejected_on_both_paths() {
    let item = Message::new(
        MessageRole::Assistant,
        vec![MessageBlock::tool_call(call("a"))],
    );
    let mut invalid = call("b");
    invalid.name.clear();
    let bad_data = ProviderReplayData {
        provider: " ".into(),
        format: "v1".into(),
        payload: json!({}),
    };
    for (output, reason) in [
        (vec![], InferenceStopReason::Stop),
        (
            vec![Message::new(MessageRole::Assistant, vec![])],
            InferenceStopReason::Stop,
        ),
        (
            vec![Message::user("wrong speaker")],
            InferenceStopReason::Stop,
        ),
        (
            vec![Message::assistant("text")],
            InferenceStopReason::ToolCalls,
        ),
        (vec![item.clone(), item.clone()], InferenceStopReason::Stop),
        (vec![item.clone()], InferenceStopReason::Length),
        (vec![item.clone()], InferenceStopReason::ContentFilter),
        (vec![item], InferenceStopReason::Unknown("other".into())),
        (
            vec![Message::new(
                MessageRole::Assistant,
                vec![MessageBlock::tool_call(invalid)],
            )],
            InferenceStopReason::Stop,
        ),
        (
            vec![Message::new(
                MessageRole::Assistant,
                vec![MessageBlock::text("x").with_replay(bad_data.clone())],
            )],
            InferenceStopReason::Stop,
        ),
        (
            vec![Message::new(
                MessageRole::Assistant,
                vec![MessageBlock::new(BlockContent::Opaque(bad_data))],
            )],
            InferenceStopReason::Stop,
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
        InferenceStopReason::Unknown("other".into()),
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
    for field in ["raw", "metadata_diagnostics", "metrics", "reported_model"] {
        let mut wire = json!(reply);
        wire[field] = json!({});
        assert!(serde_json::from_value::<InferenceResponse>(wire).is_err());
    }
    for result in [
        json!({"call_id":"a","is_error":false,"content":[]}),
        json!({"call_id":"a","is_error":false,"content":[{"type":"tool_call"}]}),
        json!({"call_id":" ","is_error":false,"content":[{"type":"text","text":""}]}),
    ] {
        assert!(serde_json::from_value::<ToolReply>(result).is_err());
    }
}
