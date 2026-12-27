//! Tests for the section's `messages` list and its parse through the
//! protocol.

use std::sync::Arc;

use mlua::{Lua, LuaSerdeExt, Value};
use runvil_types::{ErrorCode, ToolId};
use serde_json::json;

use super::MessageList;
use crate::protocol::{Request, YieldParse};
use crate::test_vm::TestVm;
use crate::tests::{system, user};
use crate::{OfferMode, RenderedTools, ToolBinding};

#[path = "messages-tests-list.rs"]
mod list;

#[path = "messages-tests-records.rs"]
mod records;

#[path = "messages-tests-view.rs"]
mod view;

#[test]
fn replay_input_keeps_shared_records_in_order_including_repeats() {
    use runvil_engine_types::model_checks::input_digest;

    let messages = MessageList::new(Arc::default());
    let first = Arc::new(system("system"));
    let repeated = Arc::new(user("hello"));
    let last = Arc::new(user("world"));
    let expected = [
        first.as_ref(),
        repeated.as_ref(),
        last.as_ref(),
        repeated.as_ref(),
    ];
    let original = input_digest(&expected).expect("borrowed records serialize");
    messages.set_records(vec![first, repeated.clone(), last, repeated]);
    assert_eq!(
        messages.input_digest().expect("shared records serialize"),
        original
    );
}

/// Parses `messages` through the chat protocol boundary, as a
/// `models.loop` round's yield would.
fn chat_parse(lua: &Lua, messages: Value) -> YieldParse {
    let request: mlua::Table = lua
        .load("return { op = 'chat', messages = ... }")
        .call(messages)
        .expect("the chat request table builds around any messages value");
    Request::from_yield(lua, &Value::Table(request))
}

#[test]
fn messages_is_the_vms_one_empty_list_and_lua_reaches_no_other() {
    let vm = TestVm::new().build();
    let (kind, len, first_nil, same, new_nil): (String, i64, bool, bool, bool) = vm.eval(
        "local first = messages\n\
         return type(messages), #messages, messages[1] == nil, first == messages,\n\
           messages['new'] == nil",
    );
    assert_eq!((kind.as_str(), len), ("userdata", 0));
    assert!(first_nil && same && new_nil);
    vm.exec("messages:user('u')");
    assert_eq!(vm.messages().to_records(), vec![user("u")]);
}

/// The binding of the adhoc tool named `name`.
fn adhoc(name: &str) -> ToolBinding {
    let id = ToolId::parse(&format!("adhoc/{name}")).expect("a fixture adhoc id is a tool id");
    let info = id
        .clone()
        .into_tool_info("fixture", json!({ "type": "object" }))
        .with_wire_name(name);
    ToolBinding::new(name, id, Arc::new(info))
}

/// Frozen sets holding each of `static_names` as an adhoc tool in the
/// Static Set and each of `dynamic_names` in the Dynamic Set.
fn rendered(static_names: &[&str], dynamic_names: &[&str]) -> RenderedTools {
    RenderedTools {
        static_set: static_names.iter().map(|name| adhoc(name)).collect(),
        dynamic_set: dynamic_names.iter().map(|name| adhoc(name)).collect(),
    }
}

#[test]
fn a_list_is_rendered_only_once_sets_are_attached_and_keeps_the_first() {
    let list = MessageList::default();
    assert!(
        list.rendered_tools().is_none(),
        "a fresh list holds no frozen sets"
    );
    let first = list
        .clone()
        .attach_rendered_tools(rendered(&["first"], &["later"]));
    assert!(
        list.rendered_tools().is_some(),
        "a clone shares the attached sets"
    );
    let second = list.attach_rendered_tools(rendered(&["second"], &[]));
    assert!(
        Arc::ptr_eq(&first, &second),
        "a second attach hands back the sets the first left in place"
    );
    assert_eq!(
        *list.rendered_tools().expect("the list holds frozen sets"),
        rendered(&["first"], &["later"]),
        "the first attached sets stay"
    );
    assert_eq!(
        list.rendered_target("first"),
        Some((adhoc("first"), OfferMode::Static)),
        "a Static Set binding reads by wire name"
    );
    assert_eq!(
        list.rendered_target("later"),
        Some((adhoc("later"), OfferMode::Dynamic)),
        "a Dynamic Set binding reads by wire name, with its set"
    );
    assert_eq!(list.rendered_target("second"), None);
}

#[test]
fn a_chat_request_whose_messages_is_not_a_list_is_a_malformed_yield() {
    let vm = TestVm::new().build();
    vm.exec("messages:user('u')");
    for source in [
        "return { { role = 'system', content = 'be terse' }, { role = 'user', content = 'hi' } }",
        "return {}",
        "return 'messages'",
        "return nil",
        "return messages[1]",
    ] {
        let messages = vm.eval(source);
        assert!(
            matches!(chat_parse(vm.lua(), messages), YieldParse::Malformed(_)),
            "{source}"
        );
    }
}

#[test]
fn a_non_empty_list_parses_to_a_chat_request_holding_that_list() {
    let vm = TestVm::new().build();
    let lua = vm.lua();
    let built = vm.eval("messages:system('be terse'):user('hi') return messages");
    let list = match chat_parse(lua, built) {
        YieldParse::Request(Request::Chat { list, binding }) => {
            assert!(binding.is_none(), "a round without a handle has no binding");
            list
        }
        other => panic!("expected a chat request, got {other:?}"),
    };
    assert_eq!(list.to_records(), vm.messages().to_records());
    assert_eq!(list.to_records(), vec![system("be terse"), user("hi")]);
    vm.exec("messages:user('more')");
    assert_eq!(
        list.to_records().len(),
        3,
        "the request holds the section's list, not a copy"
    );
}

#[test]
fn a_list_or_a_record_view_is_refused_by_the_var_and_prose_guards() {
    let vm = TestVm::new().build();
    vm.install_lazy_prose(|state| {
        let refusals = ["messages", "record"].map(|name| match (state.globals)(&[name]) {
            Err(error) if error.code == ErrorCode::LuaRuntime => error.message,
            other => format!("{name} was not refused: {other:?}"),
        });
        Ok(refusals.join("|"))
    })
    .expect("the prose guard installs");
    let (writes, prose): (String, String) = vm.eval(
        "messages:user('u')\n\
         record = messages[1]\n\
         local out = {}\n\
         for _, write in ipairs({\n\
           function() var.list = messages end,\n\
           function() var.record = record end,\n\
         }) do\n\
           local ok, err = pcall(write)\n\
           out[#out + 1] = ok and 'stored' or tostring(err):match('var%.%a+ must be JSON data, got %a+')\n\
         end\n\
         return table.concat(out, '|'), prose",
    );
    assert_eq!(
        writes,
        "var.list must be JSON data, got userdata|var.record must be JSON data, got userdata"
    );
    assert_eq!(
        prose,
        "global `messages` is a userdata; bare globals in prose must be JSON data|\
         global `record` is a userdata; bare globals in prose must be JSON data"
    );
}

#[test]
fn the_list_runs_under_the_hardened_section_sandbox() {
    let vm = TestVm::new().build();
    let views: Value = vm.eval(
        "messages:system('s'):user('u')\n\
         return { messages[1], messages[2] }",
    );
    let json: serde_json::Value = vm
        .lua()
        .from_value(views)
        .expect("record views convert under the hardened sandbox");
    assert_eq!(
        json,
        json!([{ "role": "system", "content": "s" }, { "role": "user", "content": "u" }])
    );
}

#[test]
fn dot_call_on_messages_with_wrong_userdata_classifies_as_lua_not_internal() {
    let vm = TestVm::new().shims().build();
    let (ok, kind): (bool, String) = vm.eval(
        "messages:user('hi')\n\
         local ok, err = pcall(function() messages.append(messages[1]) end)\n\
         return ok, err.kind",
    );
    assert!(!ok, "dot-call with a record view must fail");
    assert_eq!(
        kind, "lua",
        "UserDataTypeMismatch from dot-vs-colon mistake must classify as lua, not internal"
    );
    vm.teardown();
}

#[test]
fn memory_error_during_messages_append_is_not_wrapped_as_json_validation() {
    let vm = TestVm::new().shims().build();
    // Pre-compile the call over a `var` view so `data_of` must allocate Lua
    // tables to materialize the view, hitting `MemoryError` inside `data_of`.
    let append: mlua::Function = vm
        .lua()
        .load(
            "local big = { role = 'user', content = 'x', meta = {} }\n\
             for i = 1, 50 do big.meta['k' .. i] = { a = i, b = 'val' } end\n\
             var.big = big\n\
             local view = var.big\n\
             local fn = messages.append\n\
             return function() fn(messages, view) end",
        )
        .eval()
        .expect("append closure builds");
    let lua = vm.lua();
    let mut wrapped = false;
    let mut saw_memory = false;
    for headroom in (0..8192).step_by(32) {
        lua.gc_collect().unwrap();
        let limit = lua.used_memory() + headroom;
        lua.set_memory_limit(limit).unwrap();
        let outcome = append.call::<()>(());
        lua.set_memory_limit(0).unwrap();
        match outcome {
            Ok(()) => break,
            Err(err) => {
                let text = err.to_string();
                if text.contains("must be a JSON-representable message table") {
                    wrapped = true;
                    break;
                }
                if text.contains("not enough memory") || text.contains("memory error") {
                    saw_memory = true;
                }
            }
        }
    }
    assert!(
        !wrapped,
        "MemoryError inside data_of must not be wrapped as a JSON validation error"
    );
    assert!(
        saw_memory,
        "tight heap headroom should trigger a MemoryError during messages:append"
    );
    vm.teardown();
}
