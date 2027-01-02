//! Conversation projection fixtures captured before the extraction.
use super::project_records;
use crate::{Authored, ContentPart, MessageContent, Record, SharedItem};
use runvil_types::{ErrorCode, MessageBlock, MessageRole, ToolCall};
use serde_json::json;

fn user(text: &str) -> Record {
    Record::authored(Authored::User(MessageContent::Text(text.to_owned()))).unwrap()
}
fn system(text: &str) -> Record {
    Record::authored(Authored::System(MessageContent::Text(text.to_owned()))).unwrap()
}
fn assistant(text: &str) -> Record {
    Record::authored(Authored::Assistant(MessageContent::Text(text.to_owned()))).unwrap()
}
fn tool(id: &str, text: &str) -> Record {
    Record::exact(SharedItem::tool(id, text)).unwrap()
}
fn call(id: &str, name: &str) -> ToolCall {
    ToolCall::from_parts(id, name, json!({})).unwrap()
}
fn assistant_calls(text: &str, calls: Vec<ToolCall>) -> Record {
    let mut blocks = Vec::new();
    if !text.is_empty() {
        blocks.push(MessageBlock::text(text));
    }
    blocks.extend(calls.into_iter().map(MessageBlock::tool_call));
    Record::exact(SharedItem::new(MessageRole::Assistant, blocks)).unwrap()
}
fn wire(records: &[Record]) -> serde_json::Value {
    serde_json::to_value(project_records(records, None).unwrap()).unwrap()
}
fn projection_error(records: &[Record]) -> String {
    let error = project_records(records, None).unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidValue);
    error.message
}

#[test]
fn a_well_formed_conversation_projects_unchanged() {
    let records = vec![
        system("be terse"),
        user("hi"),
        assistant("hello"),
        user("thanks"),
    ];
    assert_eq!(
        wire(&records),
        json!([
            { "role": "system", "blocks": [{ "type": "text", "text": "be terse" }] },
            { "role": "user", "blocks": [{ "type": "text", "text": "hi" }] },
            { "role": "assistant", "blocks": [{ "type": "text", "text": "hello" }] },
            { "role": "user", "blocks": [{ "type": "text", "text": "thanks" }] },
        ])
    );
}

#[test]
fn multiple_leading_system_messages_compose_into_one_without_mutating_the_source() {
    let records = vec![system("be terse"), system("answer in English"), user("hi")];
    assert_eq!(
        wire(&records),
        json!([
            { "role": "system", "blocks": [{ "type": "text", "text": "be terse\n\nanswer in English" }] },
            { "role": "user", "blocks": [{ "type": "text", "text": "hi" }] },
        ]),
        "the provider's single-system-message shape is composed, not rejected"
    );
    assert_eq!(
        records[0].items()[0].content(),
        "be terse",
        "the source array is the author's continuity state: projection never mutates it"
    );
    assert_eq!(records.len(), 3);
}

#[test]
fn a_single_leading_system_message_passes_through_verbatim() {
    let parts = Record::authored(Authored::System(MessageContent::Parts(vec![
        ContentPart::Text("look".to_owned()),
        ContentPart::ImageUrl("data:image/png;base64,AA".to_owned()),
    ])))
    .unwrap();
    let records = vec![parts, user("hi")];
    assert_eq!(
        wire(&records),
        json!([
            { "role": "system", "blocks": [
                { "type": "text", "text": "look" },
                { "type": "image", "url": "data:image/png;base64,AA" },
            ] },
            { "role": "user", "blocks": [{ "type": "text", "text": "hi" }] },
        ]),
        "no composition means no flattening: one system message keeps its parts"
    );
}

#[test]
fn consecutive_same_role_user_messages_normalize_into_one() {
    let records = vec![user("one"), user("two"), assistant("a"), user("three")];
    assert_eq!(
        wire(&records),
        json!([
            { "role": "user", "blocks": [{ "type": "text", "text": "one\n\ntwo" }] },
            { "role": "assistant", "blocks": [{ "type": "text", "text": "a" }] },
            { "role": "user", "blocks": [{ "type": "text", "text": "three" }] },
        ]),
        "two user utterances join with a blank line; alternation holds by construction"
    );
}

#[test]
fn mixed_turn_moves_the_text_prefix_and_keeps_parts_boundaries() {
    let image = Record::authored(Authored::User(MessageContent::Parts(vec![
        ContentPart::ImageUrl("img".into()),
        ContentPart::Text("caption".into()),
    ])))
    .unwrap();
    let records = [
        user("before"),
        user(""),
        user("after"),
        image,
        user(""),
        user("last"),
    ];
    let original = records.clone();
    let projected = project_records(&records, None).expect("mixed user turn");
    assert_eq!(records, original);
    assert_eq!(projected.len(), 1);
    let blocks = &projected[0].blocks;
    assert_eq!(*blocks[0], MessageBlock::text("before\n\nafter"));
    assert_eq!(*blocks[1], MessageBlock::text("\n\n"));
    assert!(std::sync::Arc::ptr_eq(
        &blocks[2],
        &records[3].items()[0].blocks[0]
    ));
    assert_eq!(&blocks[2..4], records[3].items()[0].blocks.as_slice());
    assert_eq!(
        &blocks[4..],
        ["\n\n", "\n\n", "last"].map(|s| std::sync::Arc::new(MessageBlock::text(s)))
    );
}

#[test]
fn streaming_fragments_coalesce_into_one_assistant_result() {
    let records = vec![
        user("hi"),
        assistant("Hello, "),
        assistant("world"),
        assistant("!"),
        user("next"),
    ];
    assert_eq!(
        wire(&records),
        json!([
            { "role": "user", "blocks": [{ "type": "text", "text": "hi" }] },
            { "role": "assistant", "blocks": [{ "type": "text", "text": "Hello, world!" }] },
            { "role": "user", "blocks": [{ "type": "text", "text": "next" }] },
        ]),
        "fragments of one reply reassemble with no separator"
    );
    // Parts and text fragments interleave into one parts array.
    let mixed = vec![
        assistant(""),
        Record::authored(Authored::Assistant(MessageContent::Parts(vec![
            ContentPart::Text("a".into()),
        ])))
        .unwrap(),
        assistant("b"),
    ];
    assert_eq!(
        wire(&mixed),
        json!([{ "role": "assistant", "blocks": [
            { "type": "text", "text": "a" },
            { "type": "text", "text": "b" },
        ] }]),
        "an empty fragment is absorbed and parts concatenate in arrival order"
    );
}

#[test]
fn result_order_is_free_but_missing_calls_use_declaration_order() {
    let mut records = vec![
        assistant_calls(
            "",
            vec![call("z", "read"), call("a", "read"), call("m", "read")],
        ),
        tool("m", "third"),
    ];
    assert_eq!(
        projection_error(&records),
        r#"messages[1] tool call "z" has no tool result"#
    );
    records.push(tool("a", "second"));
    records.push(tool("z", "first"));
    records.push(user("next"));
    assert!(project_records(&records, None).is_ok());
    records.push(tool("z", "late"));
    assert!(projection_error(&records).contains("messages[6] is an orphan"));
    records.pop();
    records.push(assistant_calls("", vec![call("a", "again")]));
    assert!(projection_error(&records).contains(r#"messages[6] tool call id "a" duplicates"#));
}

#[test]
fn a_complete_tool_exchange_projects_verbatim() {
    let records = vec![
        user("call the tools"),
        assistant_calls(
            "working",
            vec![call("call_1", "echo"), call("call_2", "search")],
        ),
        tool("call_2", "found"),
        tool("call_1", "echoed"),
        assistant("done"),
    ];
    assert_eq!(
        wire(&records),
        json!([
            { "role": "user", "blocks": [{ "type": "text", "text": "call the tools" }] },
            { "role": "assistant", "blocks": [{"type":"text", "text":"working"},
                { "id": "call_1", "type": "tool_call", "executor":"client", "name": "echo", "arguments": {} },
                { "id": "call_2", "type": "tool_call", "executor":"client", "name": "search", "arguments": {} },
            ] },
            { "role": "tool", "blocks": [{"type":"tool_reply", "content":[{"type":"text", "text":"found"}], "call_id":"call_2", "is_error":false}] },
            { "role": "tool", "blocks": [{"type":"tool_reply", "content":[{"type":"text", "text":"echoed"}], "call_id":"call_1", "is_error":false}] },
            { "role": "assistant", "blocks": [{ "type": "text", "text": "done" }] },
        ]),
        "results may answer in any order within the atomic block; nothing coalesces across it"
    );
}

#[test]
fn a_two_call_assistant_turn_retains_parsed_arguments_and_order() {
    let records = vec![
        user("reproduce the bug"),
        assistant_calls(
            "checking",
            vec![
                ToolCall::from_parts(
                    "call_a",
                    "read_file",
                    json!({ "path": "notes.txt", "limit": 3 }),
                )
                .unwrap(),
                ToolCall::from_parts(
                    "call_b",
                    "search",
                    json!({ "query": "tool_calls", "recursive": true }),
                )
                .unwrap(),
            ],
        ),
        tool("call_a", "notes"),
        tool("call_b", "found"),
        assistant("done"),
    ];
    let wire = wire(&records);
    let blocks = wire[1]["blocks"].as_array().expect("assistant blocks");
    assert_eq!(blocks[0], json!({"type":"text", "text":"checking"}));
    let calls = &blocks[1..];
    assert_eq!(calls.len(), 2, "both calls replay in one turn");
    let expected = [
        (
            "call_a",
            "read_file",
            json!({ "path": "notes.txt", "limit": 3 }),
        ),
        (
            "call_b",
            "search",
            json!({ "query": "tool_calls", "recursive": true }),
        ),
    ];
    for (call, (id, name, arguments)) in calls.iter().zip(expected) {
        assert_eq!(
            call,
            &json!({"type":"tool_call", "id":id, "name":name, "executor":"client", "arguments":arguments})
        );
    }
}

#[test]
fn abnormal_edges_heal_into_a_clean_alternation() {
    let records = vec![
        system("s1"),
        system("s2"),
        user(""),
        user("hi"),
        assistant(""),
        assistant("answer"),
        assistant(""),
        user("next"),
    ];
    assert_eq!(
        wire(&records),
        json!([
            { "role": "system", "blocks": [{ "type": "text", "text": "s1\n\ns2" }] },
            { "role": "user", "blocks": [{ "type": "text", "text": "hi" }] },
            { "role": "assistant", "blocks": [{ "type": "text", "text": "answer" }] },
            { "role": "user", "blocks": [{ "type": "text", "text": "next" }] },
        ]),
        "empty fragments vanish into their runs instead of poisoning the join"
    );
}

#[test]
fn a_text_fragment_stays_separate_from_an_exact_tool_call_turn() {
    let records = vec![
        user("hi"),
        assistant("let me check"),
        assistant_calls("", vec![call("call_1", "echo")]),
        tool("call_1", "echoed"),
        assistant("done"),
    ];
    assert_eq!(
        wire(&records),
        json!([
            { "role": "user", "blocks": [{ "type": "text", "text": "hi" }] },
            { "role": "assistant", "blocks": [{"type":"text", "text":"let me check"}] },
            { "role": "assistant", "blocks": [
                { "id": "call_1", "type": "tool_call", "executor":"client", "name": "echo", "arguments": {} },
            ] },
            { "role": "tool", "blocks": [{"type":"tool_reply", "content":[{"type":"text", "text":"echoed"}], "call_id":"call_1", "is_error":false}] },
            { "role": "assistant", "blocks": [{ "type": "text", "text": "done" }] },
        ]),
        "only authored fragments compose"
    );
}

#[test]
fn malformed_records_and_broken_tool_call_pairing_fail_at_projection_naming_the_index() {
    let parts_system = Record::authored(Authored::System(MessageContent::Parts(vec![
        ContentPart::Text("look".into()),
    ])))
    .unwrap();
    for (records, expected) in [
        (
            vec![user("hi"), system("late")],
            "messages[2] is a system message outside the leading system block",
        ),
        (
            vec![parts_system, system("be terse"), user("hi")],
            "messages[1] is a system message with content parts; only plain text \
             system messages can be composed",
        ),
        (
            vec![user("hi"), tool("call_9", "loose")],
            "messages[2] is an orphan tool record: no pending assistant tool call \
             with id \"call_9\"",
        ),
        (
            vec![
                assistant_calls("", vec![call("call_1", "echo")]),
                tool("call_2", "wrong"),
            ],
            "messages[2] is an orphan tool record: no pending assistant tool call \
             with id \"call_2\"",
        ),
        (
            vec![
                assistant_calls("", vec![call("call_1", "echo")]),
                tool("call_1", "echoed"),
                tool("call_1", "again"),
            ],
            "messages[3] is an orphan tool record: no pending assistant tool call \
             with id \"call_1\"",
        ),
        (
            vec![assistant_calls(
                "",
                vec![call("call_1", "echo"), call("call_1", "search")],
            )],
            "messages[1] tool call id \"call_1\" duplicates an earlier tool call",
        ),
        (
            vec![
                assistant_calls("", vec![call("call_1", "echo")]),
                tool("call_1", "echoed"),
                assistant_calls("", vec![call("call_1", "search")]),
            ],
            "messages[3] tool call id \"call_1\" duplicates an earlier tool call",
        ),
        (
            vec![
                user("hi"),
                assistant_calls("", vec![call("call_1", "echo")]),
            ],
            "messages[2] tool call \"call_1\" has no tool result",
        ),
        (
            vec![
                assistant_calls("", vec![call("call_1", "echo"), call("call_2", "search")]),
                tool("call_1", "echoed"),
                user("moving on"),
            ],
            "messages[1] tool call \"call_2\" has no tool result",
        ),
    ] {
        assert_eq!(projection_error(&records), expected);
    }
}

#[test]
fn projection_preserves_private_replay_on_the_original_blocks() {
    let original = json!({"role":"assistant", "blocks":[
        {"type":"tool_call","id":"call_1","name":"find","arguments":{"q":"rust"},"executor":"client",
         "replay":{"provider":"gemini", "format":"thought_signature.v1", "payload":"c2lnXzE="}},
        {"type":"tool_call","id":"call_2","name":"bare","arguments":{},"executor":"client"}
    ]});
    let assistant_record =
        Record::exact(serde_json::from_value(original.clone()).unwrap()).unwrap();
    let records = vec![
        user("go"),
        assistant_record,
        tool("call_1", "found"),
        tool("call_2", "ok"),
    ];
    assert_eq!(wire(&records)[1], original);
}
