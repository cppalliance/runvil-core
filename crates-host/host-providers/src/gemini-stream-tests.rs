use crate::Dialect::Gemini;
use crate::test_support::{frames, stream};
use runvil_types::{
    ErrorCode, StreamBlockKind, StreamBlockPosition, StreamDelta, StreamEvent, TokenUsage,
};
use serde_json::json;

#[test]
fn indexed_previews_preserve_part_boundaries_and_late_signatures() {
    let wire = frames(&[
        json!({"candidates":[],"usageMetadata":{"promptTokenCount":1}}),
        json!({"candidates":[{"content":{"parts":[{"text":"plan","thought":true},{"text":"a"}]}}]}),
        json!({"candidates":[{"content":{"parts":[{"thoughtSignature":"late"},{"text":"b"},
            {"functionCall":{"name":"find","args":{}},"thoughtSignature":"call"}]}}]}),
        json!({"candidates":[{"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":2,"candidatesTokenCount":4}}),
    ]);
    let mut decoder = stream(Gemini);
    let events = decoder.push(wire.as_bytes()).unwrap();
    assert!(decoder.finished());
    assert!(events.contains(&StreamEvent::BlockStart {
        at: StreamBlockPosition {
            message: 0,
            block: 3
        },
        kind: StreamBlockKind::ToolCall
    }));
    assert_eq!(
        events.last(),
        Some(&StreamEvent::Usage(TokenUsage::new(2, 4, 6)))
    );
    assert_eq!(
        events
            .into_iter()
            .filter_map(StreamEvent::into_delta)
            .collect::<Vec<_>>(),
        [
            StreamDelta::Reasoning("plan".into()),
            StreamDelta::Text("a".into()),
            StreamDelta::Text("b".into())
        ]
    );
    let response = decoder.finish().unwrap();
    assert_eq!(response.usage(), Some(&TokenUsage::new(2, 4, 6)));
    let blocks = &response.output()[0].blocks;
    assert_eq!(
        blocks[1].replay.as_ref().unwrap().payload["signature"],
        "late"
    );
    assert!(blocks[2].replay.is_none());
    assert_eq!(
        blocks[3].replay.as_ref().unwrap().payload["signature"],
        "call"
    );
}

#[test]
fn incomplete_and_aborted_streams_fail_after_visible_text() {
    for reason in [
        "MALFORMED_FUNCTION_CALL",
        "UNEXPECTED_TOOL_CALL",
        "FINISH_REASON_UNSPECIFIED",
        "",
    ] {
        let mut decoder = stream(Gemini);
        let first = frames(&[json!({"candidates":[{"content":{"parts":[{"text":"a"}]}}]})]);
        assert!(!decoder.push(first.as_bytes()).unwrap().is_empty());
        let end = frames(&[json!({"candidates":[{"finishReason":reason}]})]);
        assert_eq!(
            decoder.push(end.as_bytes()).unwrap_err().code,
            ErrorCode::MalformedResponse
        );
        assert!(decoder.finish().is_err());
    }
    let mut decoder = stream(Gemini);
    decoder.push(frames(&[json!({"candidates":[{"content":{"parts":[{"functionCall":{"name":"f","args":{}}}]}}]})]).as_bytes()).unwrap();
    assert!(!decoder.finished());
    assert!(decoder.finish().is_err());
}

#[test]
fn invalid_parts_and_malformed_calls_are_never_skipped() {
    for part in [
        json!({"functionCall":{"name":"f","args":[]}}),
        json!({"functionCall":{"name":"f","args":{},"willContinue":true}}),
        json!({"functionCall":{"name":"f","args":{},"id":" "}}),
        json!({"functionCall":{"args":{}}}),
        json!({"functionCall":{"name":"f"}}),
        json!({"functionCall":{"name":"f","args":{}},"text":"ambiguous"}),
        json!({"text":"ok","thoughtSignature":false}),
        json!({"unsupported":{}}),
    ] {
        let mut decoder = stream(Gemini);
        let wire = frames(&[
            json!({"candidates":[{"content":{"parts":[{"text":"a"},part]},"finishReason":"STOP"}]}),
        ]);
        assert!(decoder.push(wire.as_bytes()).is_err(), "{part}");
    }
}
