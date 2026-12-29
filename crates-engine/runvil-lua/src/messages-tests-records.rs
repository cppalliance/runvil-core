//! Author validation at the context boundary.
use crate::test_vm::TestVm;
use runvil_context::InferenceRef;

#[test]
fn invalid_calls_leave_context_unchanged() {
    let vm = TestVm::new().build();
    vm.exec(
        "for _, append in ipairs({context.system, context.user, context.assistant}) do
 assert(not pcall(append, context))
 assert(not pcall(append, context, 'ok', nil))
 assert(not pcall(append, context, 'ok', {}))
 assert(not pcall(append, context, function() end))
 assert(not pcall(append, context, {{type='unknown'}}))
 end",
    );
    assert!(vm.messages().is_empty());
    vm.exec("context:user({{type='text', text='look'}, {type='text', text='again'}})");
    assert!(matches!(
        vm.messages().to_records()[0].inference(),
        InferenceRef::Authored(view) if view.is_multipart()
    ));
}

#[test]
fn running_loop_blocks_authors_but_allows_engine_appends() {
    let vm = TestVm::new().build();
    let list = vm.messages();
    list.set_loop_running(true);
    vm.exec(
        "for _, append in ipairs({context.system, context.user, context.assistant}) do
 assert(not pcall(append, context, 'blocked')) end",
    );
    assert!(list.is_empty());
    list.push(crate::tests::user("arrival")).unwrap();
    list.set_loop_running(false);
    vm.exec("context:user('next')");
    assert_eq!(list.to_records().len(), 2);
}
