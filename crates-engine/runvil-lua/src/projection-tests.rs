//! Tests for projecting Lua message records onto the wire conversation shape.

use mlua::{Lua, Value};
use runvil_types::{ErrorCode, MessageRole};
use serde_json::json;

use super::project_messages;
use crate::protocol::{
    ContentPart, MessageContent, MessageRecord, NonEmpty, Request, ToolCallRecord, YieldParse,
};
use crate::tests::{assistant, system, tool_result as tool, user};

fn call(id: &str, name: &str) -> ToolCallRecord {
    ToolCallRecord::new(id, name, json!({}))
}

fn assistant_calls(text: &str, calls: Vec<ToolCallRecord>) -> MessageRecord {
    MessageRecord {
        tool_calls: calls,
        ..assistant(text)
    }
}

/// The shared item format before provider translation.
fn wire(records: &[MessageRecord]) -> serde_json::Value {
    serde_json::to_value(project_messages(records).expect("the list must project"))
        .expect("wire messages serialize")
}

fn projection_error(records: &[MessageRecord]) -> String {
    match project_messages(records) {
        Err(error) if error.code == ErrorCode::LuaRuntime => error.message,
        other => panic!("expected a projection Lua error, got {other:?}"),
    }
}

/// Builds a list from a Lua-authored record array and
/// parses it through the chat protocol boundary, as a `models.loop`
/// round's yield would, so the projection sees the same records dispatch
/// sees.
fn lua_parse(lua: &Lua, messages: &str) -> Vec<MessageRecord> {
    let list = lua.create_userdata(crate::MessageList::default());
    let list = list.expect("userdata creation cannot fail");
    let source = format!("local l = ...\nfor _, r in ipairs({messages}) do l:append(r) end");
    let appended: mlua::Result<()> = lua.load(source).call(list.clone());
    appended.expect("the test records build a list");
    let request: mlua::Table = lua
        .load("return { op = 'chat', messages = ... }")
        .call(list)
        .expect("the chat request table builds around the list");
    match Request::from_yield(lua, &Value::Table(request)) {
        YieldParse::Request(Request::Chat { list, .. }) => list.to_records(),
        other => panic!("expected a chat request, got {other:?}"),
    }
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
        records[0].content,
        MessageContent::Text("be terse".to_owned()),
        "the source array is the author's continuity state: projection never mutates it"
    );
    assert_eq!(records.len(), 3);
}

#[test]
fn a_single_leading_system_message_passes_through_verbatim() {
    let parts = MessageRecord {
        role: MessageRole::System,
        content: MessageContent::Parts(NonEmpty::new(
            ContentPart::Text("look".to_owned()),
            vec![ContentPart::ImageUrl("data:image/png;base64,AA".to_owned())],
        )),
        tool_calls: Vec::new(),
        tool_call_id: None,
        meta: None,
        output: Vec::new(),
        is_error: false,
    };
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
    let image = MessageRecord {
        content: MessageContent::Parts(NonEmpty::new(
            ContentPart::ImageUrl("img".into()),
            vec![ContentPart::Text("caption".into())],
        )),
        ..user("")
    };
    let records = [
        MessageRecord {
            meta: Some(json!({"local": "hidden"})),
            ..user("before")
        },
        user(""),
        user("after"),
        image,
        user(""),
        user("last"),
    ];
    let original = records.clone();
    let projected = project_messages(&records).expect("mixed user turn");
    assert_eq!(records, original);
    assert_eq!(projected.len(), 1);
    let mut fragments = super::Fragments::default();
    fragments.append(&records[0].content, "");
    fragments.append(&records[2].content, "\n\n");
    let prefix = fragments.text.as_ptr();
    fragments.append(&records[3].content, "\n\n");
    assert_eq!(fragments.text.capacity(), 0);
    let runvil_types::BlockContent::Text { text, .. } = &fragments.blocks[0].kind else {
        panic!("expected a plain prefix");
    };
    assert_eq!(
        text.as_ptr(),
        prefix,
        "move the accumulated string into its block"
    );
    assert_eq!(text, "before\n\nafter");
    let blocks = &projected[0].blocks;
    assert_eq!(&blocks[..4], fragments.blocks.as_slice());
    assert_eq!(
        &blocks[4..],
        ["\n\n", "\n\n", "last"].map(runvil_types::MessageBlock::text)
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
        MessageRecord {
            content: MessageContent::Parts(NonEmpty::new(
                ContentPart::Text("a".to_owned()),
                Vec::new(),
            )),
            ..assistant("")
        },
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
    assert!(project_messages(&records).is_ok());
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
                ToolCallRecord::new(
                    "call_a",
                    "read_file",
                    json!({ "path": "notes.txt", "limit": 3 }),
                ),
                ToolCallRecord::new(
                    "call_b",
                    "search",
                    json!({ "query": "tool_calls", "recursive": true }),
                ),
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
fn a_text_fragment_merges_into_a_following_tool_call_turn() {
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
            { "role": "assistant", "blocks": [{"type":"text", "text":"let me check"},
                { "id": "call_1", "type": "tool_call", "executor":"client", "name": "echo", "arguments": {} },
            ] },
            { "role": "tool", "blocks": [{"type":"tool_reply", "content":[{"type":"text", "text":"echoed"}], "call_id":"call_1", "is_error":false}] },
            { "role": "assistant", "blocks": [{ "type": "text", "text": "done" }] },
        ]),
        "visible text merges into the tool-call turn rather than breaking alternation"
    );
}

#[test]
fn metadata_beyond_the_contract_is_stripped_from_the_wire() {
    let lua = Lua::new();
    let records = lua_parse(
        &lua,
        r#"{
            { role = "user", content = "hi", name = "bob", weight = 3, meta = { secret = "x" } },
            { role = "assistant", content = "hello", extra = { nested = true } },
        }"#,
    );
    assert_eq!(records[0].meta, Some(json!({ "secret": "x" })));
    assert_eq!(
        wire(&records),
        json!([
            { "role": "user", "blocks": [{ "type": "text", "text": "hi" }] },
            { "role": "assistant", "blocks": [{ "type": "text", "text": "hello" }] },
        ]),
        "only the authored content enters shared messages"
    );
}

#[test]
fn malformed_records_and_broken_tool_call_pairing_fail_at_projection_naming_the_index() {
    let parts_system = MessageRecord {
        content: MessageContent::Parts(NonEmpty::new(
            ContentPart::Text("look".to_owned()),
            Vec::new(),
        )),
        ..system("")
    };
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
fn secrets_in_stripped_fields_never_reach_the_wire() {
    // Regression: an author record holding a credential in a field outside
    // the contract must not leak it into the provider request.
    let lua = Lua::new();
    let records = lua_parse(
        &lua,
        r#"{
            { role = "system", content = "be terse", api_key = "super-secret-token" },
            { role = "user", content = "hi", authorization = "super-secret-token" },
        }"#,
    );
    let rendered = wire(&records).to_string();
    assert!(
        !rendered.contains("super-secret-token"),
        "the projection must strip every field outside the contract: {rendered}"
    );
    assert_eq!(
        wire(&records),
        json!([
            { "role": "system", "blocks": [{ "type": "text", "text": "be terse" }] },
            { "role": "user", "blocks": [{ "type": "text", "text": "hi" }] },
        ])
    );
}

#[test]
fn projection_preserves_thought_signature_on_wire_and_hides_it_from_record_json() {
    let signed = ToolCallRecord::new("call_1", "find", json!({ "q": "rust" }));
    let unsigned = ToolCallRecord::new("call_2", "bare", json!({}));
    let mut assistant_record = assistant_calls("", vec![signed, unsigned]);
    let original = json!({"role":"assistant", "blocks":[
        {"type":"tool_call","id":"call_1","name":"find","arguments":{"q":"rust"},"executor":"client",
         "replay":{"provider":"gemini", "format":"thought_signature.v1", "payload":"c2lnXzE="}},
        {"type":"tool_call","id":"call_2","name":"bare","arguments":{},"executor":"client"}
    ]});
    assistant_record.output = vec![serde_json::from_value(original.clone()).expect("valid calls")];
    assert_eq!(
        assistant_record.to_json()["tool_calls"],
        json!([
            { "id": "call_1", "name": "find", "arguments": { "q": "rust" } },
            { "id": "call_2", "name": "bare", "arguments": {} },
        ]),
        "Lua record views keep the neutral {{id, name, arguments}} shape"
    );

    let records = vec![
        user("go"),
        assistant_record,
        tool("call_1", "found"),
        tool("call_2", "ok"),
    ];
    assert_eq!(wire(&records)[1], original);
}
