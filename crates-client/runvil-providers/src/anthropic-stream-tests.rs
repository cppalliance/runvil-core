use crate::Dialect::Anthropic;
use crate::test_support::{frames, signed_turn, stream};
use runvil_types::{
    ErrorCode, MessageRole, StreamBlockKind, StreamBlockPosition, StreamDelta, StreamEvent,
    TokenUsage,
};
use serde_json::{Value, json};

fn start(index: u32, content: Value) -> Value {
    let mut event = json!({"type":"content_block_start","index":index});
    event["content_block"] = content;
    event
}

fn delta(index: u32, content: Value) -> Value {
    let mut event = json!({"type":"content_block_delta","index":index});
    event["delta"] = content;
    event
}

fn stop(index: u32) -> Value {
    json!({"type":"content_block_stop","index":index})
}

fn tool(id: &str) -> Value {
    json!({"type":"tool_use","id":id,"name":"read_file","input":{}})
}

fn message_delta() -> Value {
    json!({"type":"message_delta","delta":{"stop_reason":"tool_use"}})
}

#[test]
fn indexed_late_signature_and_fragmented_call_match_shared_turn() {
    let wire = frames(&[
        json!({"type":"message_start","message":{"content":[]}}),
        start(0, json!({"type":"thinking","thinking":""})),
        delta(0, json!({"type":"thinking_delta","thinking":""})),
        stop(0),
        start(1, json!({"type":"text","text":""})),
        delta(1, json!({"type":"text_delta","text":""})),
        delta(1, json!({"type":"text_delta","text":"I'll check VERSION."})),
        delta(0, json!({"type":"signature_delta","signature":"sig-A"})),
        stop(1),
        start(2, tool("toolu_7")),
        delta(2, json!({"type":"input_json_delta","partial_json":""})),
        delta(
            2,
            json!({"type":"input_json_delta","partial_json":"{\"path\":"}),
        ),
        delta(
            2,
            json!({"type":"input_json_delta","partial_json":"\"VERSION\"}"}),
        ),
        stop(2),
        message_delta(),
        json!({"type":"message_stop"}),
    ]);
    let mut decoder = stream(Anthropic);
    let events = decoder.push(wire.as_bytes()).unwrap();
    let at = |block| StreamBlockPosition { message: 0, block };
    assert_eq!(
        events,
        [
            StreamEvent::MessageStart {
                index: 0,
                role: MessageRole::Assistant
            },
            StreamEvent::BlockStart {
                at: at(0),
                kind: StreamBlockKind::Reasoning
            },
            StreamEvent::BlockEnd { at: at(0) },
            StreamEvent::BlockStart {
                at: at(1),
                kind: StreamBlockKind::Text
            },
            StreamEvent::BlockDelta {
                at: at(1),
                piece: StreamDelta::Text("I'll check VERSION.".into())
            },
            StreamEvent::BlockEnd { at: at(1) },
            StreamEvent::BlockStart {
                at: at(2),
                kind: StreamBlockKind::ToolCall
            },
            StreamEvent::ArgumentDelta {
                at: at(2),
                fragment: "{\"path\":".into()
            },
            StreamEvent::ArgumentDelta {
                at: at(2),
                fragment: "\"VERSION\"}".into()
            },
            StreamEvent::BlockEnd { at: at(2) },
            StreamEvent::MessageEnd { index: 0 }
        ]
    );
    assert!(decoder.finished());
    assert_eq!(decoder.finish().unwrap(), signed_turn());
}

#[test]
fn interleaved_arguments_and_usage_snapshots_are_independent() {
    let wire = frames(&[
        json!({"type":"message_start","message":{"usage":{"input_tokens":4,"cache_read_input_tokens":5,"cache_creation_input_tokens":1}}}),
        start(0, json!({"type":"thinking","thinking":""})),
        delta(0, json!({"type":"thinking_delta","thinking":"plan"})),
        delta(0, json!({"type":"signature_delta","signature":"sig"})),
        stop(0),
        start(1, tool("a")),
        delta(1, json!({"type":"input_json_delta","partial_json":"{"})),
        start(2, tool("b")),
        delta(2, json!({"type":"input_json_delta","partial_json":"{}"})),
        stop(2),
        delta(
            1,
            json!({"type":"input_json_delta","partial_json":"\"a\":1}"}),
        ),
        stop(1),
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"input_tokens":5,"output_tokens":8}}),
        json!({"type":"message_stop"}),
    ]);
    let mut decoder = stream(Anthropic);
    let events = decoder.push(wire.as_bytes()).unwrap();
    let mut expected = TokenUsage::new(11, 8, 19);
    expected.cached_tokens = Some(5);
    assert!(events.contains(&StreamEvent::Usage(expected.clone())));
    assert_eq!(
        events
            .iter()
            .filter_map(|event| match event {
                StreamEvent::ArgumentDelta { at, fragment } => Some((at.block, fragment.as_str())),
                _ => None,
            })
            .collect::<Vec<_>>(),
        [(1, "{"), (2, "{}"), (1, "\"a\":1}")]
    );
    assert_eq!(
        events
            .into_iter()
            .filter_map(StreamEvent::into_delta)
            .collect::<Vec<_>>(),
        [StreamDelta::Reasoning("plan".into())]
    );
    let reply = decoder.finish().unwrap();
    assert_eq!(reply.usage(), Some(&expected));
    assert_eq!(reply.pending_calls()[0].arguments["a"], 1);
    assert_eq!(reply.pending_calls()[1].id, "b");
}

#[test]
fn incomplete_or_misdirected_deltas_poison_the_stream_even_after_a_preview() {
    for suffix in [
        vec![message_delta()],
        vec![delta(
            1,
            json!({"type":"input_json_delta","partial_json":"{}"}),
        )],
        vec![delta(0, json!({"type":"text_delta","text":"wrong block"}))],
        vec![
            delta(0, json!({"type":"input_json_delta","partial_json":""})),
            stop(0),
        ],
        vec![
            delta(0, json!({"type":"input_json_delta","partial_json":"{"})),
            stop(0),
        ],
        vec![
            delta(0, json!({"type":"input_json_delta","partial_json":"[]"})),
            stop(0),
        ],
        vec![stop(0), stop(0)],
        vec![stop(0), json!({"type":"message_stop"})],
    ] {
        let mut decoder = stream(Anthropic);
        let preview = frames(&[
            json!({"type":"message_start","message":{}}),
            start(0, tool("a")),
        ]);
        assert!(!decoder.push(preview.as_bytes()).unwrap().is_empty());
        let err = decoder.push(frames(&suffix).as_bytes()).unwrap_err();
        assert_eq!(err.code, ErrorCode::MalformedResponse);
        assert_eq!(decoder.finish().unwrap_err(), err);
    }
}

#[test]
fn a_complete_call_and_reason_still_require_message_stop() {
    let mut decoder = stream(Anthropic);
    let wire = frames(&[
        json!({"type":"message_start","message":{}}),
        start(0, tool("a")),
        stop(0),
        message_delta(),
    ]);
    decoder.push(wire.as_bytes()).unwrap();
    assert!(!decoder.finished());
    assert_eq!(
        decoder.finish().unwrap_err().code,
        ErrorCode::MalformedResponse
    );
}
