use crate::test_support::body;
use crate::{Dialect::Gemini, decode_reply};
use runvil_context::SharedItem;
use runvil_types::{
    ErrorCode, ErrorFact, InferenceStopReason, TokenUsage, ToolExecutor, ToolReply,
};
use serde_json::json;

#[test]
fn signed_parts_replay_and_only_provider_ids_go_on_the_wire() {
    let parts = json!([
        {"thought":true,"text":"plan","thoughtSignature":"one"},
        {"text":"look","thoughtSignature":"two"},
        {"functionCall":{"name":"find","args":{"q":"x"}},"thoughtSignature":"three"},
        {"functionCall":{"name":"bare","args":{}}},
        {"functionCall":{"name":"last","id":"real","args":{}},"thoughtSignature":"four"}
    ]);
    let reply = decode_reply(Gemini,"m",&json!({
        "candidates":[{"content":{"parts":parts},"finishReason":"STOP"}],
        "usageMetadata":{"promptTokenCount":100,"candidatesTokenCount":15,"thoughtsTokenCount":25,"cachedContentTokenCount":64}
    })).unwrap();
    assert_eq!(reply.visible_text(), "look");
    assert_eq!(reply.reasoning_content().as_deref(), Some("plan"));
    assert_eq!(reply.stop_reason(), &InferenceStopReason::Stop);
    let mut usage = TokenUsage::new(100, 40, 140);
    usage.cached_tokens = Some(64);
    usage.reasoning_tokens = Some(25);
    assert_eq!(reply.usage(), Some(&usage));
    let calls = reply.pending_calls();
    assert_eq!(
        [calls[0].id(), calls[1].id(), calls[2].id()],
        ["call_0", "call_1", "real"]
    );
    let mut history = vec![SharedItem::user("go")];
    history.extend(
        reply
            .exchange(
                calls
                    .into_iter()
                    .map(|call| ToolReply::text(call, "done"))
                    .collect(),
            )
            .unwrap(),
    );
    let encoded = body(Gemini, history);
    assert_eq!(encoded["contents"][1]["parts"], parts);
    assert_eq!(
        encoded["contents"][2]["parts"][2]["functionResponse"]["id"],
        "real"
    );
    assert!(
        encoded["contents"][2]["parts"][0]["functionResponse"]
            .get("id")
            .is_none()
    );
}

#[test]
fn executable_code_is_provider_work_and_the_result_stays_in_position() {
    let parts = json!([
        {"executableCode":{"language":"PYTHON","code":"print(1)"}},
        {"codeExecutionResult":{"outcome":"OUTCOME_OK","output":"1"}},
        {"text":"one"}
    ]);
    let reply = decode_reply(
        Gemini,
        "m",
        &json!({"candidates":[{"content":{"parts":parts},"finishReason":"STOP"}]}),
    )
    .unwrap();
    assert!(reply.pending_calls().is_empty());
    assert_eq!(
        reply.output()[0].tool_calls().next().unwrap().executor,
        ToolExecutor::Provider
    );
    assert_eq!(
        body(Gemini, reply.exchange(vec![]).unwrap())["contents"][0]["parts"],
        parts
    );
}

#[test]
fn interrupted_calls_fail_even_when_the_arguments_parse() {
    for reason in [
        "MAX_TOKENS",
        "SAFETY",
        "RECITATION",
        "BLOCKLIST",
        "PROHIBITED_CONTENT",
        "SPII",
        "OTHER",
    ] {
        let mut data = json!({"candidates":[{"content":{"parts":[{"text":"partial"}]},"finishReason":reason}],
            "usageMetadata":{"promptTokenCount":5}});
        let response = decode_reply(Gemini, "m", &data).unwrap();
        let expected = match reason {
            "MAX_TOKENS" => InferenceStopReason::Length,
            "OTHER" => InferenceStopReason::Unknown(reason.into()),
            _ => InferenceStopReason::ContentFilter,
        };
        assert_eq!(response.stop_reason(), &expected);
        assert_eq!(response.usage(), Some(&TokenUsage::new(5, 0, 5)));
        data["candidates"][0]["content"]["parts"] =
            json!([{"functionCall":{"name":"find","args":{}}}]);
        let err = decode_reply(Gemini, "m", &data).unwrap_err();
        assert_eq!(err.code, ErrorCode::MalformedResponse, "{reason}");
        let expected_fact = match expected {
            InferenceStopReason::Length => Some(json!("length")),
            InferenceStopReason::ContentFilter => Some(json!("content_filter")),
            _ => None,
        };
        assert_eq!(
            err.facts.get(&ErrorFact::FinishReason),
            expected_fact.as_ref(),
            "{reason}"
        );
    }
}
