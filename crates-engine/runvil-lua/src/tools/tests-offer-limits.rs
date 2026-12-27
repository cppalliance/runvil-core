//! Tests for the offer verbs' array length bound: an array longer than
//! the held key limit is refused before any entry is read.

use crate::test_vm::{lua_over, offer_set, offers};

#[test]
fn offer_verbs_accept_arrays_at_the_limit_and_refuse_arrays_past_it() {
    let vm = lua_over(offer_set());
    vm.assert_raises(&[
        (
            "tools.offer(setmetatable({}, { __len = function() return math.maxinteger end }))",
            "tools.offer takes an array of at most 100000 entries, got 9223372036854775807",
        ),
        (
            "tools.offer(setmetatable({}, { __len = function() return 1 << 40 end }))",
            "tools.offer takes an array of at most 100000 entries, got 1099511627776",
        ),
        (
            "local t = {} for i = 1, 1200000 do t[i] = 'web' end tools.offer(t)",
            "tools.offer takes an array of at most 100000 entries, got 1200000",
        ),
        (
            "local t = {} for i = 1, 100001 do t[i] = 'web' end tools.offer_dynamic(t)",
            "tools.offer_dynamic takes an array of at most 100000 entries, got 100001",
        ),
    ]);
    assert!(offers(&vm).is_empty(), "a refusal records nothing");
    vm.exec("local t = {} for i = 1, 100000 do t[i] = 'web' end tools.offer(t)");
    assert_eq!(
        offers(&vm),
        ["static:web"],
        "an array at the bound is read whole and the verb still works after refusals"
    );
}

#[test]
fn tools_offer_near_the_memory_limit_fails_with_not_enough_memory_without_panicking() {
    let vm = lua_over(offer_set());
    vm.exec("t = {} for i = 1, 50000 do t[i] = 'web' end");
    let lua = vm.lua();
    lua.set_memory_limit(lua.used_memory() + 64 * 1024)
        .expect("the limit is set");
    let err = lua
        .load("tools.offer(t)")
        .exec()
        .expect_err("offering past the memory limit fails");
    lua.set_memory_limit(0).expect("the limit resets");
    assert!(
        err.to_string().contains("not enough memory"),
        "expected not enough memory, got: {err}"
    );
}
