//! Tool scoping in a section VM: the section's `tools.offer` over canonical
//! ids and tool objects, frozen tool objects, and sections over an empty
//! catalog.

use super::*;
use crate::test_vm::scoped;

#[test]
fn tool_objects_read_their_fields_without_globals_and_refuse_mutation() {
    let vm = TestVm::new()
        .tools(fixture_set(&[("search", "search the web")]))
        .build();
    vm.assert_values(&[
        ("tools.get('fixtures/search').id", r#""fixtures/search""#),
        (
            "tools.get('fixtures/search').description",
            r#""search the web""#,
        ),
        ("fixtures_search", "nil"),
        ("_G.search", "nil"),
    ]);
    vm.assert_raises(&[(
        "tools.get('fixtures/search').description = 'x'",
        "Tool objects are frozen: cannot assign field \"description\"",
    )]);
    vm.teardown();
}

#[test]
fn section_scope_accepts_ids_objects_and_arrays_and_keeps_first_offer_order() {
    let bindings = fixture_set(&[("fetch", "fetch a page"), ("search", "search the web")]);
    let vm = TestVm::new().tools(bindings.clone()).build();
    vm.exec(
        "tools.offer('fixtures/search')\n\
         tools.offer({'fixtures/fetch', 'fixtures/search'})",
    );
    assert_eq!(scoped(&vm), ["fixtures_search", "fixtures_fetch"]);

    let vm = TestVm::new().tools(bindings).build();
    vm.exec(
        "local search, fetch = tools.get('fixtures/search'), tools.get('fixtures/fetch')\n\
         tools.offer(search)\n\
         tools.offer({fetch})\n\
         tools.offer({'fixtures/fetch', search})",
    );
    assert_eq!(scoped(&vm), ["fixtures_search", "fixtures_fetch"]);
    vm.teardown();
}

#[test]
fn empty_offer_is_a_no_op_and_refused_offers_record_nothing() {
    let bindings = fixture_set(&[("fetch", "fetch a page"), ("search", "search the web")]);
    let vm = TestVm::new().tools(bindings).build();
    vm.exec("tools.offer()");
    assert!(scoped(&vm).is_empty());
    let extra = "tools.offer takes one tool or Pack, or an array of them, got extra string";
    vm.assert_raises(&[
        (
            "tools.offer({'fixtures/search', 'fixtures/missing'})",
            "tools.offer: \"fixtures/missing\" is not a tool in this run",
        ),
        (
            "tools.offer('fixtures/missing')",
            "tools.offer: \"fixtures/missing\" is not a tool in this run",
        ),
        ("tools.offer('fixtures/search', 'a description')", extra),
        ("tools.offer({'fixtures/search'}, 'a description')", extra),
    ]);
    assert!(
        scoped(&vm).is_empty(),
        "refused offers record no partial entries"
    );
    vm.exec("tools.offer('fixtures/fetch')");
    assert_eq!(scoped(&vm), ["fixtures_fetch"]);
    vm.teardown();

    let empty = TestVm::new().shims().build();
    assert!(scoped(&empty).is_empty());
    empty.assert_raises(&[(
        "tools.offer('web/search')",
        "tools.offer: \"web/search\" is not a tool in this run",
    )]);
    empty.assert_block_raises(&[(
        "tools.offer('web/search')",
        ErrorCode::LuaRuntime,
        "tools.offer: \"web/search\" is not a tool in this run",
    )]);
    empty.teardown();
}

#[test]
fn tool_objects_install_without_payload_reports() {
    let recorder = Recorder::default();
    let vm = TestVm::new()
        .tools(fixture_set(&[("search", "private capability")]))
        .emitter(recorder.emitter())
        .build();
    vm.teardown();
    assert_eq!(
        recorder.kinds(),
        [
            boundary::LUA_TEARDOWN_STARTED,
            boundary::LUA_TEARDOWN_SUCCEEDED
        ]
    );
    assert_identity_only(&recorder);
}
