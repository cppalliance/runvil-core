//! Tests for the Rust-backed [`MessageList`]: its builders, `replace`, the
//! leading-system rule, and the send record `commit` keeps.

use runvil_types::{Message, MessageRole};
use serde_json::json;

use crate::messages::{MessageList, make_late_system_error};
use crate::project_messages;
use crate::protocol::{MessageContent, MessageRecord, ToolCallRecord};
use crate::test_vm::{BuiltVm, TestVm};
use crate::tests::{assistant, system, tool_result, user};

#[path = "messages-tests-list-commit.rs"]
mod commit;

/// The list's records by role and text, for compact assertions.
fn texts(list: &MessageList) -> Vec<(MessageRole, String)> {
    list.to_records()
        .into_iter()
        .map(|record| match record.content {
            MessageContent::Text(content) => (record.role, content),
            MessageContent::Parts(_) => panic!("these tests build text records only"),
        })
        .collect()
}

/// The roles and texts `entries` names.
fn expect(entries: &[(MessageRole, &str)]) -> Vec<(MessageRole, String)> {
    entries
        .iter()
        .map(|(role, content)| (*role, (*content).to_owned()))
        .collect()
}

/// The wire request a round would send for the list right now.
fn request(list: &MessageList) -> Vec<Message> {
    project_messages(&list.to_records()).expect("the test list projects")
}

#[test]
fn each_builder_chains_and_appends_its_record() {
    let vm = TestVm::new().build();
    let same: bool = vm.eval(
        "return messages\
         :system('be terse')\
         :user('hi')\
         :assistant('working', { { id = 'call_1', name = 'echo', arguments = { value = 'hi' } } })\
         :tool('echoed', 'call_1')\
         :assistant('done')\
         :append({ role = 'user', content = 'thanks' }) == messages",
    );
    assert!(same, "every builder must return the list it was called on");
    assert_eq!(
        vm.messages().to_records(),
        vec![
            system("be terse"),
            user("hi"),
            MessageRecord {
                tool_calls: vec![ToolCallRecord::new(
                    "call_1",
                    "echo",
                    json!({ "value": "hi" }),
                )],
                ..assistant("working")
            },
            tool_result("call_1", "echoed"),
            assistant("done"),
            user("thanks"),
        ]
    );
}

#[test]
fn push_refuses_a_late_system_record_as_a_typed_edit_error_naming_its_position() {
    let list = MessageList::default();
    list.push(system("lead")).expect("a leading system record");
    list.push(user("hi")).expect("a user record after it");
    let refusal = list
        .push(system("late"))
        .expect_err("a system record behind a user record");
    assert_eq!(refusal, make_late_system_error(3));
    assert!(
        refusal
            .to_string()
            .starts_with("messages[3] is a system message"),
        "the refusal names the position: {refusal}"
    );
    assert_eq!(list.to_records(), vec![system("lead"), user("hi")]);
}

/// Fills the list with `u1 a1 u2 a2`.
#[track_caller]
fn four(vm: &BuiltVm) {
    vm.exec("messages:user('u1'):assistant('a1'):user('u2'):assistant('a2')");
}

#[test]
fn replace_prune_and_clear_raise_while_a_loop_runs_before_reading_arguments() {
    let vm = TestVm::new().build();
    let list = vm.messages();
    four(&vm);
    let before = list.to_records();
    let running = "cannot edit messages while a loop or compaction is running in this section";
    list.set_loop_running(true);
    vm.assert_raises(&[
        ("messages:replace(2, 3)", running),
        (
            "messages:replace(1, 0, { role = 'user', content = 'u0' })",
            running,
        ),
        ("messages:replace(0, 9)", running),
        ("messages:replace(1.5, 'x', 'not a record')", running),
        ("messages:prune()", running),
        ("messages:clear()", running),
    ]);
    assert_eq!(
        list.to_records(),
        before,
        "a refused edit leaves the list unchanged"
    );
    list.set_loop_running(false);
    vm.exec("messages:replace(2, 3)");
    list.set_loop_running(true);
    vm.assert_raises(&[("messages:replace(1, 1)", running)]);
    list.set_loop_running(false);
    assert_eq!(list.to_records(), vec![user("u1"), assistant("a2")]);
}

#[test]
fn replace_deletes_inserts_and_swaps_ranges() {
    use MessageRole::{Assistant, System, User};

    let vm = TestVm::new().build();
    four(&vm);
    vm.exec("messages:replace(2, 3)");
    assert_eq!(
        texts(vm.messages()),
        expect(&[(User, "u1"), (Assistant, "a2")])
    );

    let vm = TestVm::new().build();
    four(&vm);
    vm.exec(
        "messages:replace(3, 2, { role = 'user', content = 'mid' })\n\
         messages:replace(1, 0, { role = 'system', content = 'front' })\n\
         messages:replace(#messages + 1, #messages, { role = 'user', content = 'end' })",
    );
    assert_eq!(
        texts(vm.messages()),
        expect(&[
            (System, "front"),
            (User, "u1"),
            (Assistant, "a1"),
            (User, "mid"),
            (User, "u2"),
            (Assistant, "a2"),
            (User, "end"),
        ])
    );

    let vm = TestVm::new().build();
    four(&vm);
    vm.exec(
        "messages:replace(1, #messages, { role = 'system', content = 's' }, \
         { role = 'user', content = 'summary' })",
    );
    assert_eq!(
        texts(vm.messages()),
        expect(&[(System, "s"), (User, "summary")])
    );
}

#[test]
fn replace_takes_integral_floats_and_refuses_invalid_or_out_of_bounds_ranges() {
    let vm = TestVm::new().build();
    let list = vm.messages();
    four(&vm);
    let before = list.to_records();
    for (call, range) in [
        ("messages:replace(0, 0)", "replace(0, 0)"),
        ("messages:replace(3, 1)", "replace(3, 1)"),
        ("messages:replace(2, 5)", "replace(2, 5)"),
        ("messages:replace(6, 5)", "replace(6, 5)"),
        ("messages:replace(-1, 2)", "replace(-1, 2)"),
        // The bounds are checked before any record is read.
        ("messages:replace(2, 5, 'not a record')", "replace(2, 5)"),
    ] {
        vm.assert_raises(&[(
            call,
            &format!(
                "{range} is out of bounds on a list of 4 records: it needs \
                 1 <= first <= last + 1 <= 5"
            ),
        )]);
    }
    vm.assert_raises(&[
        (
            "messages:replace(1.5, 2)",
            "replace first must be an integer, got 1.5",
        ),
        (
            "messages:replace(1, '2')",
            "replace last must be an integer, got string",
        ),
        (
            "messages:replace(1)",
            "replace last must be an integer, got nil",
        ),
    ]);
    assert_eq!(
        list.to_records(),
        before,
        "a refused replace leaves the list unchanged"
    );
    vm.exec("messages:replace(2.0, 4.0)");
    assert_eq!(list.to_records(), vec![user("u1")]);
}

#[test]
fn a_system_record_after_a_non_system_record_is_refused_by_every_edit() {
    let vm = TestVm::new().build();
    let list = vm.messages();
    vm.exec("messages:system('s1'):system('s2'):user('u')");
    let before = list.to_records();
    let late = |index: usize| {
        format!(
            "messages[{index}] is a system message after a non-system message; \
             system messages lead the list, and only replace can change the leading block"
        )
    };
    let late4 = late(4);
    let late2 = late(2);
    vm.assert_raises(&[
        ("messages:system('late')", &late4),
        (
            "messages:append({ role = 'system', content = 'late' })",
            &late4,
        ),
        (
            "messages:replace(4, 3, { role = 'system', content = 'late' })",
            &late4,
        ),
        // Replacing the first system record with a user record leaves the
        // second one behind a non-system record.
        (
            "messages:replace(1, 1, { role = 'user', content = 'u0' })",
            &late2,
        ),
    ]);
    assert_eq!(
        list.to_records(),
        before,
        "a refused edit leaves the list unchanged"
    );
    vm.exec(
        "messages:replace(1, 2, { role = 'system', content = 'one' }, \
         { role = 'system', content = 'two' }, { role = 'system', content = 'three' })",
    );
    assert_eq!(
        list.to_records(),
        vec![system("one"), system("two"), system("three"), user("u")],
        "edits inside the leading block are allowed"
    );
}

#[test]
fn a_record_that_breaks_a_per_record_rule_is_refused_at_its_position() {
    let vm = TestVm::new().build();
    let list = vm.messages();
    vm.assert_raises(&[(
        "messages:user()",
        "messages[1] content must be a string or a non-empty array of content parts",
    )]);
    vm.exec("messages:user('u')");
    let before = list.to_records();
    vm.assert_raises(&[
        (
            "messages:tool('result')",
            "messages[2] is a tool message and must set a string tool_call_id",
        ),
        (
            "messages:assistant('a', { { name = 'echo' } })",
            "messages[2] tool_calls[1] must set a string id",
        ),
        (
            "messages:append({ role = 'robot', content = 'beep' })",
            "messages[2] role \"robot\" is unknown; known roles: system, user, assistant, tool",
        ),
        (
            "messages:append('hello')",
            "messages[2] must be a message table",
        ),
        (
            "messages:replace(1, 1, { role = 'user', content = 'ok' }, { role = 'user' })",
            "messages[2] content must be a string or a non-empty array of content parts",
        ),
    ]);
    assert_eq!(
        list.to_records(),
        before,
        "a refused record leaves the list unchanged"
    );
}

#[test]
fn a_value_that_cannot_convert_to_json_is_refused_naming_where_it_was_given() {
    let vm = TestVm::new().build();
    let list = vm.messages();
    vm.exec("messages:user('u')");
    let before = list.to_records();
    let unsupported = "unsupported value type `function`";
    for (call, subject) in [
        ("messages:system(tostring)", "messages[2] content"),
        ("messages:user({ tostring })", "messages[2] content"),
        (
            "messages:assistant('a', { { id = 'call_1', name = 'echo', arguments = tostring } })",
            "messages[2] tool_calls",
        ),
        (
            "messages:tool('result', tostring)",
            "messages[2] tool_call_id",
        ),
    ] {
        vm.assert_raises(&[(
            call,
            &format!("{subject} must be JSON-representable: {unsupported}"),
        )]);
    }
    for (call, index) in [
        ("messages:append(tostring)", 2),
        ("messages:append({ role = 'user', content = tostring })", 2),
        (
            "messages:replace(1, 1, { role = 'user', content = 'ok' }, tostring)",
            2,
        ),
    ] {
        vm.assert_raises(&[(
            call,
            &format!("messages[{index}] must be a JSON-representable message table: {unsupported}"),
        )]);
    }
    assert_eq!(
        list.to_records(),
        before,
        "a refused value leaves the list unchanged"
    );
}

#[test]
fn append_strips_extra_fields_and_reads_through_views() {
    let saved = json!({ "saved": { "role": "user", "content": "kept" } });
    let vm = TestVm::new().var(&saved).build();
    vm.exec(
        "messages:append({ role = 'user', content = 'raw', extra = 1, secret = 'key' })\n\
         messages:append(var.saved)",
    );
    assert_eq!(vm.messages().to_records(), vec![user("raw"), user("kept")]);
}

#[test]
fn prune_and_clear_chain_and_prune_drops_discard_records_and_batches() {
    use MessageRole::{Assistant, Tool, User};

    let vm = TestVm::new().build();
    let same: bool = vm.eval(
        "messages:system('s', { compact = 'discard' })\n\
         messages:user('keep_u', { compact = 'pin' })\n\
         messages:user('drop_u', { compact = 'discard' })\n\
         messages:assistant('drop_batch', \
           { { id = 'c1', name = 'echo', arguments = {} } }, \
           { compact = 'discard' })\n\
         messages:tool('r1', 'c1')\n\
         messages:assistant('keep_batch', \
           { { id = 'c2', name = 'echo', arguments = {} } })\n\
         messages:tool('r2', 'c2')\n\
         messages:assistant('drop_by_tool', \
           { { id = 'c3', name = 'echo', arguments = {} } })\n\
         messages:tool('r3', 'c3', { compact = 'discard' })\n\
         messages:assistant('pin_wins_over_discard', \
           { { id = 'c4', name = 'echo', arguments = {} } }, \
           { compact = 'pin' })\n\
         messages:tool('r4', 'c4', { compact = 'discard' })\n\
         messages:assistant('pin_tool_wins_over_discard', \
           { { id = 'c5', name = 'echo', arguments = {} } }, \
           { compact = 'discard' })\n\
         messages:tool('r5', 'c5', { compact = 'pin' })\n\
         return messages:prune() == messages",
    );
    assert!(same, "prune returns messages for chaining");
    assert_eq!(
        texts(vm.messages()),
        expect(&[
            (User, "keep_u"),
            (Assistant, "keep_batch"),
            (Tool, "r2"),
            (Assistant, "pin_wins_over_discard"),
            (Tool, "r4"),
            (Assistant, "pin_tool_wins_over_discard"),
            (Tool, "r5"),
        ])
    );
    let cleared: bool = vm.eval("return messages:clear() == messages and #messages == 0");
    assert!(cleared, "clear empties messages and returns it");
}

#[test]
fn index_assignment_is_refused_and_len_counts_the_records() {
    let vm = TestVm::new().build();
    assert_eq!(vm.eval::<usize>("return #messages"), 0);
    vm.exec("messages:user('u'):assistant('a')");
    assert_eq!(vm.eval::<usize>("return #messages"), 2);
    let refused = "messages cannot be assigned to by index; add records with append(record), \
                   or rewrite history with replace, prune, or clear";
    vm.assert_raises(&[
        ("messages[1] = { role = 'user', content = 'x' }", refused),
        ("messages[3] = { role = 'user', content = 'x' }", refused),
        ("messages.extra = 1", refused),
    ]);
    assert_eq!(vm.messages().to_records(), vec![user("u"), assistant("a")]);
}
