//! Lua fixture conversion keeps unrelated fields out of inference.
use crate::protocol::{Request, YieldParse};
use mlua::{Lua, Value};
use serde_json::json;

/// Builds a list from a Lua-authored record array and
/// parses it through the chat protocol boundary, as a `models.loop`
/// round's yield would, so the projection sees the same records dispatch
/// sees.
fn lua_parse(lua: &Lua, messages: &str) -> runvil_context::Projection {
    let list = crate::protocol::fixture_list(lua, messages);
    let request: mlua::Table = lua
        .load("return { op = 'chat', messages = ... }")
        .call(list)
        .expect("the chat request table builds around the list");
    match Request::from_yield(lua, &Value::Table(request)) {
        YieldParse::Request(Request::Chat { list, .. }) => list.project().unwrap(),
        other => panic!("expected a chat request, got {other:?}"),
    }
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
    assert_eq!(
        serde_json::to_value(&records).unwrap(),
        json!([
            { "role": "user", "blocks": [{ "type": "text", "text": "hi" }] },
            { "role": "assistant", "blocks": [{ "type": "text", "text": "hello" }] },
        ]),
        "only the authored content enters shared messages"
    );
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
    let rendered = serde_json::to_value(&records).unwrap().to_string();
    assert!(
        !rendered.contains("super-secret-token"),
        "the projection must strip every field outside the contract: {rendered}"
    );
    assert_eq!(
        serde_json::to_value(&records).unwrap(),
        json!([
            { "role": "system", "blocks": [{ "type": "text", "text": "be terse" }] },
            { "role": "user", "blocks": [{ "type": "text", "text": "hi" }] },
        ])
    );
}
