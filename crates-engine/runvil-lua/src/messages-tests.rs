//! Tests for the section's `context` list and its parse through the
//! protocol.

use std::sync::Arc;

use mlua::{Lua, Value};
use runvil_types::ToolId;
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

/// Parses `context` through the chat protocol boundary, as a
/// `models.loop` round's yield would.
fn chat_parse(lua: &Lua, context: Value) -> YieldParse {
    let request: mlua::Table = lua
        .load("return { op = 'chat', messages = ... }")
        .call(context)
        .expect("the chat request table builds around any messages value");
    Request::from_yield(lua, &Value::Table(request))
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
    let mut builder = runvil_tools::ToolSet::builder();
    for name in static_names {
        builder.offer((**adhoc(name).info()).clone(), OfferMode::Static);
    }
    for name in dynamic_names {
        builder.offer((**adhoc(name).info()).clone(), OfferMode::Dynamic);
    }
    RenderedTools::new(
        builder.build().expect("fixture rendered tools"),
        std::collections::BTreeSet::new(),
    )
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
    vm.exec("context:user('u')");
    for source in [
        "return { { role = 'system', content = 'be terse' }, { role = 'user', content = 'hi' } }",
        "return {}",
        "return 'messages'",
        "return nil",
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
    let built = vm.eval("context:system('be terse'); context:user('hi') return context");
    let list = match chat_parse(lua, built) {
        YieldParse::Request(Request::Chat { list, binding }) => {
            assert!(binding.is_none(), "a round without a handle has no binding");
            list
        }
        other => panic!("expected a chat request, got {other:?}"),
    };
    assert_eq!(list.to_records(), vm.messages().to_records());
    assert_eq!(list.to_records(), vec![system("be terse"), user("hi")]);
    vm.exec("context:user('more')");
    assert_eq!(
        list.to_records().len(),
        3,
        "the request holds the section's list, not a copy"
    );
}

#[test]
fn memory_error_during_messages_append_is_not_wrapped_as_json_validation() {
    let vm = TestVm::new().shims().build();
    // Pre-compile the call over a `var` view so `data_of` must allocate Lua
    // tables to materialize the view, hitting `MemoryError` inside `data_of`.
    let append: mlua::Function = vm
        .lua()
        .load(
            "local big = {}\n\
             for i = 1, 50 do big[i] = { type = 'text', text = 'val' } end\n\
             var.big = big\n\
             local view = var.big\n\
             local fn = context.user\n\
             return function() fn(context, view) end",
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
                if text.contains("content must be JSON-representable") {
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
        "tight heap headroom should trigger a MemoryError during context:user"
    );
    vm.teardown();
}
