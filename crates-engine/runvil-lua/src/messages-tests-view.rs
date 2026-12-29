//! Context exposes append methods only.
use crate::test_vm::TestVm;

#[test]
fn authors_cannot_inspect_or_edit_history() {
    let vm = TestVm::new().build();
    vm.exec(
        "assert(messages == nil and type(context) == 'userdata')
 context:user('private')
 assert(context[1] == nil and context.tool == nil and context.append == nil)
 assert(context.clear == nil and context.prune == nil and context.replace == nil)
 assert(not pcall(function() return #context end))
 assert(not pcall(function() context[1] = {} end))
 assert(not pcall(function() var.list = context end))",
    );
    assert_eq!(
        vm.messages().to_records(),
        vec![crate::tests::user("private")]
    );
}
