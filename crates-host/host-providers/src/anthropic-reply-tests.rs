use crate::test_support::body;
use crate::{Dialect::Anthropic, decode_reply};
use runvil_types::{
    BlockContent, ErrorCode, ErrorFact, InferenceStopReason, TokenUsage, ToolExecutor,
};
use serde_json::json;

#[test]
fn server_work_and_redacted_thinking_replay_in_place_without_dispatch() {
    let content = json!([
        {"type":"thinking","thinking":"plan","signature":"sig"},
        {"type":"redacted_thinking","data":"secret"},
        {"type":"server_tool_use","id":"srv","name":"web_search","input":{"q":"abc"}},
        {"type":"web_search_tool_result","tool_use_id":"srv","content":[]},
        {"type":"text","text":"answer"}
    ]);
    let result = decode_reply(Anthropic,"m",&json!({"content":content,"stop_reason":"end_turn",
        "usage":{"input_tokens":18,"cache_creation_input_tokens":120,"cache_read_input_tokens":2400,"output_tokens":32}})).unwrap();
    assert_eq!(result.visible_text(), "answer");
    assert_eq!(result.reasoning_content().as_deref(), Some("plan"));
    assert!(matches!(
        result.output()[0].blocks[1].kind,
        BlockContent::Opaque(_)
    ));
    assert_eq!(
        result.output()[0].tool_calls().next().unwrap().executor,
        ToolExecutor::Provider
    );
    assert!(result.pending_calls().is_empty());
    let mut usage = TokenUsage::new(2538, 32, 2570);
    usage.cached_tokens = Some(2400);
    assert_eq!(result.usage(), Some(&usage));
    assert_eq!(
        body(Anthropic, result.exchange(vec![]).unwrap())["messages"][0]["content"],
        content
    );
}

#[test]
fn buffered_stops_are_explicit_and_malformed_batches_never_escape() {
    let text = json!([{"type":"text","text":"ok"}]);
    for (reason, expected) in [
        ("end_turn", InferenceStopReason::Stop),
        ("stop_sequence", InferenceStopReason::Stop),
        ("max_tokens", InferenceStopReason::Length),
        ("refusal", InferenceStopReason::ContentFilter),
        ("other", InferenceStopReason::Unknown("other".into())),
    ] {
        let result = decode_reply(
            Anthropic,
            "m",
            &json!({"content":text,"stop_reason":reason,"usage":{"output_tokens":3}}),
        )
        .unwrap();
        assert_eq!(result.stop_reason(), &expected);
        assert_eq!(result.usage(), Some(&TokenUsage::new(0, 3, 3)));
    }
    let call = json!({"type":"tool_use","id":"id","name":"f","input":{}});
    for (stop_reason, expected) in [("max_tokens", "length"), ("refusal", "content_filter")] {
        let err = decode_reply(
            Anthropic,
            "m",
            &json!({"content":[call],"stop_reason":stop_reason}),
        )
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::MalformedResponse, "{stop_reason}");
        assert_eq!(err.facts[&ErrorFact::FinishReason], expected);
    }
    for invalid in [
        json!({"content":text}),
        json!({"content":text,"stop_reason":"tool_use"}),
        json!({"content":[call,call],"stop_reason":"tool_use"}),
        json!({"content":[{"type":"tool_use","id":"id","name":"f","input":[]}],"stop_reason":"tool_use"}),
        json!({"content":[{"type":"thinking","thinking":""}],"stop_reason":"end_turn"}),
        json!({"content":[{"type":"future"}],"stop_reason":"end_turn"}),
    ] {
        let err = decode_reply(Anthropic, "m", &invalid).unwrap_err();
        assert_eq!(err.facts.get(&ErrorFact::FinishReason), None, "{invalid}");
    }
}
