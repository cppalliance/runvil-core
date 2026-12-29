//! Context ordering and private send state.
use crate::messages::MessageList;
use crate::test_vm::TestVm;
use crate::tests::{assistant, system, user};
use runvil_context::Projection;

#[path = "messages-tests-list-commit.rs"]
mod commit;

/// The wire request a round would send for the list right now.
fn request(list: &MessageList) -> Projection {
    list.project().expect("the test list projects")
}

#[test]
fn context_appends_in_order_without_return_values() {
    let vm = TestVm::new().build();
    vm.exec(
        "assert(select('#', context:system('s')) == 0)
 assert(select('#', context:user('u')) == 0)
 assert(select('#', context:assistant('a')) == 0)
 assert(not pcall(function() context:system('late') end))",
    );
    assert_eq!(
        vm.messages().to_records(),
        vec![system("s"), user("u"), assistant("a")]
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
    assert_eq!(refusal.code, runvil_types::ErrorCode::LuaRuntime);
    assert!(
        refusal
            .to_string()
            .starts_with("messages[3] is a system message"),
        "the refusal names the position: {refusal}"
    );
    assert_eq!(list.to_records(), vec![system("lead"), user("hi")]);
}
