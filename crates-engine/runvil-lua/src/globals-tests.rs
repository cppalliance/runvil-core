//! Tests for the `_G` guard: `args`, `item`, `prose`, and `context` stay
//! guarded whatever author code does to `_G`'s metatable, the author's
//! metatable composes behind the
//! guard, and `setmetatable` and `getmetatable` behave as the base
//! functions for every other value. Also the reserved-name list's own
//! shape: each name once, and each keyword a word the compiler refuses as
//! a name. The list against a set-up VM's globals is the Engine's test,
//! over its real section setup.

use mlua::{Lua, LuaOptions, StdLib};
use serde_json::json;

use super::{GLOBALS_CHUNK_NAME, GLOBALS_SOURCE, RESERVED_NAMES, Reserved, reserved_name};
use crate::test_vm::{BuiltVm, TestVm};
use crate::tests::{assert_chunk_name_resolves, refusal_line};

/// The refusal line of an assignment to the `args` global.
const ARGS_REFUSAL: &str = "args is read-only: assign to `var` or a section global instead";

/// The refusal line of an assignment to the `item` global.
const ITEM_REFUSAL: &str = "item is read-only: assign to `var` or a section global instead";

/// The refusal line of an assignment to `prose`.
const PROSE_REFUSAL: &str = "prose is read-only: assign to `var` or a section global instead";

/// The refusal line of an assignment to `context`.
const CONTEXT_REFUSAL: &str = "context belongs to this section and cannot be reassigned";

/// The text every test VM's `prose` renders.
const PROSE: &str = "the block's prose";

/// Builds a section VM the way section setup does up to the Pack
/// preludes: `args`, `item`, the Engine globals, the control globals, and
/// the coroutine shims, with a block's lazy `prose` installed and one
/// `kept` user record in `context`.
#[track_caller]
fn guarded_vm() -> BuiltVm {
    let args = json!({ "query": "papers" });
    let item = json!({ "topic": "member" });
    let vm = TestVm::new().args(&args).item(&item).shims().build();
    vm.install_lazy_prose(|_| Ok(PROSE.to_owned()))
        .expect("the prose guard installs");
    vm.exec("context:user('kept')");
    vm
}

/// The caught refusals of assigning `args`, `item`, `prose`, and
/// `context`, each reduced to its first line.
#[track_caller]
fn assignment_refusals(vm: &BuiltVm) -> [String; 4] {
    let refusals: [String; 4] = vm
        .eval::<(String, String, String, String)>(
            "local _, args_err = pcall(function() args = 'hijacked' end)\n\
             local _, item_err = pcall(function() item = 'hijacked' end)\n\
             local _, prose_err = pcall(function() prose = 'overwritten' end)\n\
             local _, context_err = pcall(function() context = {} end)\n\
             return tostring(args_err), tostring(item_err), tostring(prose_err), tostring(context_err)",
        )
        .into();
    refusals.map(|refusal| refusal_line(&refusal).unwrap_or(&refusal).to_owned())
}

/// Asserts `args`, `item`, `prose`, and `context` still read as the Engine
/// set them and still refuse assignment with their unchanged refusals.
#[track_caller]
fn assert_guards_hold(vm: &BuiltVm, after: &str) {
    let (query, topic, prose, kind): (String, String, String, String) =
        vm.eval("return args.query, item.topic, prose, type(context)");
    assert_eq!(
        (
            query.as_str(),
            topic.as_str(),
            prose.as_str(),
            kind.as_str()
        ),
        ("papers", "member", PROSE, "userdata"),
        "args, item, prose, and context read as the Engine set them after {after}"
    );
    let [args_refusal, item_refusal, prose_refusal, context_refusal] = assignment_refusals(vm);
    assert_eq!(
        args_refusal, ARGS_REFUSAL,
        "args stays read-only after {after}"
    );
    assert_eq!(
        item_refusal, ITEM_REFUSAL,
        "item stays read-only after {after}"
    );
    assert_eq!(
        prose_refusal, PROSE_REFUSAL,
        "prose stays read-only after {after}"
    );
    assert_eq!(
        context_refusal, CONTEXT_REFUSAL,
        "context stays the section's list after {after}"
    );
    assert_eq!(vm.messages().to_records(), vec![crate::tests::user("kept")]);
}

/// Runs `source` on a stock Lua VM with the section VM's standard libraries
/// under the same chunk name, the base functions untouched.
fn stock_eval(source: &str) -> String {
    let lua = Lua::new_with(
        StdLib::STRING | StdLib::TABLE | StdLib::MATH | StdLib::UTF8,
        LuaOptions::default(),
    )
    .expect("a stock VM builds");
    lua.load(source)
        .set_name("probe")
        .eval()
        .expect("the stock chunk runs")
}

#[test]
fn the_globals_chunk_name_resolves_to_the_guard_file() {
    assert_chunk_name_resolves("GLOBALS_CHUNK_NAME", GLOBALS_CHUNK_NAME, GLOBALS_SOURCE);
}

#[test]
fn no_setmetatable_call_on_g_frees_args_prose_or_context() {
    for attempt in [
        "setmetatable(_G, nil)",
        "setmetatable(_G, {})",
        "captured = {}\n\
         setmetatable(_G, { __newindex = function(t, k, v) captured[k] = v end })",
        "setmetatable(_G, { __index = function() return 'author' end, \
         __newindex = function() end })",
    ] {
        let vm = guarded_vm();
        vm.eval::<()>(attempt);
        assert_guards_hold(&vm, attempt);
        let captured: bool = vm.eval(
            "return captured == nil or (captured.args == nil and captured.item == nil \
             and captured.prose == nil and captured.context == nil)",
        );
        assert!(
            captured,
            "the author's __newindex never sees args, item, prose, or context after {attempt}"
        );
    }

    let unseeded = TestVm::new().shims().build();
    let (item_is_nil, err): (bool, String) = unseeded.eval(
        "setmetatable(_G, { __index = function() return 'forged' end })\n\
         local _, err = pcall(function() item = 'forged' end)\n\
         return item == nil, tostring(err)",
    );
    assert!(
        item_is_nil,
        "an author __index on _G cannot forge item when none is seeded"
    );
    assert_eq!(
        refusal_line(&err),
        Some(ITEM_REFUSAL),
        "item stays read-only even when unset"
    );
}

#[test]
fn editing_the_table_getmetatable_returns_cannot_free_args_prose_or_context() {
    let vm = guarded_vm();
    let before: bool = vm.eval("return getmetatable(_G) == nil");
    assert!(before, "with no author metatable, getmetatable(_G) is nil");
    vm.eval::<()>(
        "setmetatable(_G, {})\n\
         local mt = getmetatable(_G)\n\
         mt.__index = function() return 'author' end\n\
         mt.__newindex = function() end\n\
         mt.__metatable = nil",
    );
    assert_guards_hold(&vm, "editing the author metatable");
}

#[test]
fn no_sandbox_route_reaches_the_guard_or_a_raw_global() {
    let vm = guarded_vm();
    let reachable: String = vm.eval(
        "local found = {}\n\
         for _, name in ipairs({ 'rawget', 'rawset', 'rawequal', 'rawlen', 'debug', 'load', \
         'loadstring', 'dofile', 'loadfile', 'require', 'package', 'getfenv', 'setfenv', \
         'collectgarbage', 'coroutine', 'io', 'os' }) do\n\
           if _G[name] ~= nil then found[#found + 1] = name end\n\
         end\n\
         return table.concat(found, ',')",
    );
    assert_eq!(
        reachable, "",
        "no raw access, debug, or code-loading global"
    );
}

#[test]
fn getmetatable_on_g_returns_the_author_metatable_and_edits_take_effect_live() {
    let vm = guarded_vm();
    let (same, untouched, returned): (bool, bool, bool) = vm.eval(
        "author = {}\n\
         local returned = setmetatable(_G, author) == _G\n\
         return getmetatable(_G) == author, next(author) == nil, returned",
    );
    assert!(same, "getmetatable(_G) is the author's own table");
    assert!(
        untouched,
        "setting the author's table writes nothing into it"
    );
    assert!(returned, "setmetatable(_G, mt) returns _G");

    let live: String = vm.eval(
        "getmetatable(_G).__index = function(_, key) return 'default ' .. key end\n\
         return missing_one",
    );
    assert_eq!(
        live, "default missing_one",
        "a later __index edit applies at once"
    );
    let (hooked, raw): (String, bool) = vm.eval(
        "local seen = {}\n\
         author.__newindex = function(_, key, value) seen[key] = value end\n\
         hooked_global = 'x'\n\
         author.__index = nil\n\
         return seen.hooked_global, hooked_global == nil",
    );
    assert_eq!(hooked, "x", "a later __newindex edit applies at once");
    assert!(raw, "the hooked write never landed in _G");
    assert_guards_hold(&vm, "live edits to the author metatable");

    let cleared: (bool, String) = vm.eval(
        "setmetatable(_G, nil)\n\
         plain_global = 'raw'\n\
         return getmetatable(_G) == nil, plain_global",
    );
    assert_eq!(
        cleared,
        (true, "raw".to_owned()),
        "setmetatable(_G, nil) clears the author metatable"
    );
    assert_guards_hold(&vm, "clearing the author metatable");
}

#[test]
fn an_author_metatable_with_a_metatable_field_protects_g_as_lua_would() {
    let vm = guarded_vm();
    let (label, tone, replace, clear): (String, String, String, String) = vm.eval(
        "setmetatable(_G, { __metatable = 'locked', __index = { tone = 'friendly' } })\n\
         local _, replace = pcall(function() setmetatable(_G, {}) end)\n\
         local _, clear = pcall(function() setmetatable(_G, nil) end)\n\
         return getmetatable(_G), tone, tostring(replace), tostring(clear)",
    );
    assert_eq!(
        label, "locked",
        "getmetatable(_G) returns the author's __metatable"
    );
    assert_eq!(tone, "friendly", "the protected metatable keeps working");
    assert_eq!(
        (replace.as_str(), clear.as_str()),
        (
            "[string \"probe\"]:2: cannot change a protected metatable",
            "[string \"probe\"]:3: cannot change a protected metatable",
        ),
        "a later setmetatable(_G) raises Lua's own refusal at the caller's line"
    );
    assert_guards_hold(&vm, "a protected author metatable");
}

#[test]
fn setmetatable_on_g_rejects_what_the_base_function_rejects() {
    let vm = guarded_vm();
    let (number, missing, boolean): (String, String, String) = vm.eval(
        "local _, number = pcall(setmetatable, _G, 5)\n\
         local _, missing = pcall(setmetatable, _G)\n\
         local _, boolean = pcall(function() setmetatable(_G, false) end)\n\
         return tostring(number), tostring(missing), tostring(boolean)",
    );
    assert_eq!(
        number,
        "bad argument #2 to 'setmetatable' (nil or table expected, got number)"
    );
    assert_eq!(
        missing,
        "bad argument #2 to 'setmetatable' (nil or table expected, got no value)"
    );
    assert_eq!(
        boolean,
        "[string \"probe\"]:3: bad argument #2 to 'setmetatable' (nil or table expected, got boolean)"
    );
    let untouched: bool = vm.eval("return getmetatable(_G) == nil");
    assert!(untouched, "a rejected call records nothing");
}

#[test]
fn the_other_fields_of_the_author_metatable_apply_to_g_from_each_setmetatable() {
    let vm = guarded_vm();
    let (called, shown): (String, String) = vm.eval(
        "author = {\n\
           __call = function(_, name) return 'called ' .. name end,\n\
           __tostring = function() return 'globals' end,\n\
         }\n\
         setmetatable(_G, author)\n\
         return _G('twice'), tostring(_G)",
    );
    assert_eq!(called, "called twice");
    assert_eq!(shown, "globals");
    let (before, after): (String, String) = vm.eval(
        "author.__tostring = function() return 'edited' end\n\
         local before = tostring(_G)\n\
         setmetatable(_G, author)\n\
         return before, tostring(_G)",
    );
    assert_eq!(
        (before.as_str(), after.as_str()),
        ("globals", "edited"),
        "other fields are copied when setmetatable(_G, mt) runs"
    );
    let (plain, callable): (bool, bool) = vm.eval(
        "setmetatable(_G, nil)\n\
         return tostring(_G) == 'table', (pcall(_G))",
    );
    assert!(plain, "clearing drops the copied __tostring");
    assert!(!callable, "clearing drops the copied __call");
    assert_guards_hold(&vm, "forwarded metamethods");
}

#[test]
fn prose_refuses_a_global_whose_read_looks_into_a_weak_table() {
    // The guard reads a global that `_G` lacks from the `__index` of the
    // author's metatable. A global that `_G` holds, and one of the guard's
    // own, are read from no table of the author's.
    let args = json!({ "query": "papers" });
    let vm = TestVm::new().args(&args).shims().build();
    let reads = |setup: &str| {
        vm.install_lazy_prose(|state| {
            let reads = ["given", "set", "args"].map(|name| match (state.globals)(&[name]) {
                Ok(crate::GlobalLookup::Found(value)) => format!("{name}={value}"),
                Ok(crate::GlobalLookup::MissingGlobal | crate::GlobalLookup::MissingKey) => {
                    format!("{name} is not set")
                }
                Err(error) => error.message,
            });
            Ok(reads.join("|"))
        })
        .expect("the prose guard installs");
        vm.exec(setup);
        vm.eval::<String>("return prose")
    };
    let held = "set=2|args={\"query\":\"papers\"}";
    assert_eq!(
        reads("set = 2 setmetatable(_G, { __index = { given = 1 } })"),
        format!("given=1|{held}")
    );
    assert_eq!(
        reads("setmetatable(_G, { __index = function(_, name) return name .. '!' end })"),
        format!("given=\"given!\"|{held}")
    );
}

#[test]
fn setmetatable_and_getmetatable_on_other_values_match_stock_lua() {
    let probe = "\
local out = {}
local function case(f)
  local results = table.pack(pcall(f))
  for i = 1, results.n do results[i] = tostring(results[i]) end
  out[#out + 1] = table.concat(results, ' ', 1, results.n)
end
case(function()
  local t, mt = {}, {}
  return setmetatable(t, mt) == t, getmetatable(t) == mt
end)
case(function() return getmetatable(setmetatable({}, { __metatable = 'sealed' })) end)
case(function() return getmetatable(setmetatable({}, { __metatable = false })) end)
case(function()
  local t = setmetatable({}, { __metatable = 'sealed' })
  setmetatable(t, {})
end)
case(function()
  local t = setmetatable({}, { __metatable = 'sealed' })
  setmetatable(t, nil)
end)
case(function() setmetatable(1, {}) end)
case(function() setmetatable({}, 5) end)
case(function() setmetatable({}) end)
case(function() setmetatable() end)
case(function() getmetatable() end)
case(function() return getmetatable('').__index == string end)
case(function() return getmetatable(1) end)
case(function() return select('#', setmetatable({}, nil)), select('#', getmetatable({})) end)
case(function() return setmetatable({}, { __index = function(_, k) return k .. '!' end }).x end)
case(function()
  local mt = {}
  local _t = setmetatable({}, mt)
  mt[nil] = 1
end)
case(function()
  local mt = {}
  local _t = setmetatable({}, mt)
  mt[0/0] = 1
end)
out[#out + 1] = tostring(select(2, pcall(setmetatable, 1, {})))
out[#out + 1] = tostring(select(2, pcall(setmetatable, setmetatable({}, { __metatable = 1 }), {})))
out[#out + 1] = tostring(select(2, pcall(getmetatable)))
return table.concat(out, '\\n')";
    let vm = guarded_vm();
    let guarded: String = vm.eval(probe);
    assert_eq!(guarded, stock_eval(probe));
}

#[test]
fn sealed_engine_values_keep_their_metatable_protection() {
    let vm = guarded_vm();
    let (sys_label, args_label, item_label, sys_refusal, var_refusal): (
        String,
        String,
        String,
        String,
        String,
    ) = vm.eval(
        "local _, sys_err = pcall(function() setmetatable(sys, {}) end)\n\
         local _, var_err = pcall(function() setmetatable(var, {}) end)\n\
         return getmetatable(sys), getmetatable(args), getmetatable(item), \
                tostring(sys_err), tostring(var_err)",
    );
    assert_eq!(sys_label, "sys is sealed");
    assert_eq!(args_label, "args is read-only");
    assert_eq!(item_label, "item is read-only");
    assert_eq!(
        sys_refusal,
        "[string \"probe\"]:1: cannot change a protected metatable"
    );
    assert_eq!(
        var_refusal,
        "[string \"probe\"]:2: cannot change a protected metatable"
    );
}

#[test]
fn setmetatable_refuses_weak_tables_on_any_table() {
    let vm = guarded_vm();
    let (keys_err, values_err, both_err, globals_err): (String, String, String, String) = vm.eval(
        "local _, k_err = pcall(function() setmetatable({}, { __mode = 'k' }) end)\n\
         local _, v_err = pcall(function() setmetatable({}, { __mode = 'v' }) end)\n\
         local _, kv_err = pcall(function() setmetatable({}, { __mode = 'kv' }) end)\n\
         local _, g_err = pcall(function() setmetatable(_G, { __mode = 'k' }) end)\n\
         return tostring(k_err), tostring(v_err), tostring(kv_err), tostring(g_err)",
    );
    let expected = "setmetatable: weak tables (__mode) are not available in the sandbox";
    assert_eq!(keys_err, format!("[string \"probe\"]:1: {expected}"));
    assert_eq!(values_err, format!("[string \"probe\"]:2: {expected}"));
    assert_eq!(both_err, format!("[string \"probe\"]:3: {expected}"));
    assert_eq!(globals_err, format!("[string \"probe\"]:4: {expected}"));
}

#[test]
fn rawset_and_nested_metatable_guards_refuse_late_weak_mode_and_finalizers() {
    let lua = Lua::new_with(
        StdLib::STRING | StdLib::TABLE | StdLib::MATH | StdLib::UTF8,
        LuaOptions::default(),
    )
    .expect("Lua VM builds");
    super::install(&lua).expect("globals guard installs");
    let before: String = lua
        .load(
            "held_mt = {}\n\
             held = setmetatable({ {} }, held_mt)\n\
             local ok_mode, err_mode = pcall(rawset, held_mt, '__mode', 'v')\n\
             local ok_gc, err_gc = pcall(rawset, held_mt, '__gc', function() end)\n\
             local unattached = rawset({}, '__mode', 'v')\n\
             local m2 = { __metatable = 'locked', __index = { k = 9 } }\n\
             local m1 = setmetatable({}, m2)\n\
             local child = setmetatable({}, m1)\n\
             local ok_m1_set = pcall(setmetatable, m1, {})\n\
             local ok_m1_mode = pcall(function() m1.__mode = 'v' end)\n\
             local ok_m1_raw = pcall(rawset, m1, '__mode', 'v')\n\
             setmetatable(child, nil)\n\
             return table.concat({\n\
               tostring(ok_mode),\n\
               tostring(err_mode),\n\
               tostring(ok_gc),\n\
               tostring(err_gc),\n\
               unattached.__mode,\n\
               getmetatable(m1),\n\
               tostring(m1.k),\n\
               tostring(ok_m1_set),\n\
               tostring(ok_m1_mode),\n\
               tostring(ok_m1_raw),\n\
               getmetatable(m1),\n\
             }, '|')",
        )
        .set_name("probe")
        .eval()
        .expect("probe evaluates");
    lua.gc_collect().expect("full GC runs");
    let kept: String = lua
        .load("return type(held[1])")
        .eval()
        .expect("check entry");
    assert_eq!(kept, "table", "rawset did not weaken held");
    let parts: Vec<&str> = before.split('|').collect();
    assert_eq!(parts[0], "false");
    assert!(parts[1].ends_with("weak tables (__mode) are not available in the sandbox"));
    assert_eq!(parts[2], "false");
    assert!(parts[3].ends_with("finalizers (__gc) are not available in the sandbox"));
    assert_eq!(
        &parts[4..],
        &["v", "locked", "9", "false", "false", "false", "locked"]
    );

    let vm = TestVm::new().build();
    vm.exec(
        "local mt = {}\n\
         for i = 1, 50000 do mt['k' .. i] = i end\n\
         setmetatable(_G, mt)",
    );
    let used = vm.lua().used_memory();
    vm.lua()
        .set_memory_limit(used + 256 * 1024)
        .expect("tight limit sets");
    let cleared: bool = vm.eval("setmetatable(_G, nil) return getmetatable(_G) == nil");
    assert!(cleared);
}

#[test]
fn each_reserved_name_is_listed_once() {
    let mut names: Vec<&str> = RESERVED_NAMES.iter().map(|(name, _)| *name).collect();
    names.sort_unstable();
    names.dedup();
    assert_eq!(names.len(), RESERVED_NAMES.len(), "a name is listed twice");
}

#[test]
fn the_compiler_refuses_each_reserved_keyword_as_a_name_and_takes_every_other_entry() {
    let lua = Lua::new();
    let compiles = |source: &str| lua.load(source).into_function().is_ok();
    for (name, kind) in RESERVED_NAMES {
        let as_local = compiles(&format!("local {name} = 1"));
        match kind {
            Reserved::LuaKeyword if name == "global" => {
                assert!(
                    as_local,
                    "`global` is contextual in the vendored compat build"
                );
                assert!(compiles("global declared"), "`global` opens a declaration");
            }
            Reserved::LuaKeyword => assert!(!as_local, "`{name}` is a keyword"),
            Reserved::EngineGlobal | Reserved::LuaGlobal => {
                assert!(as_local, "`{name}` is an ordinary Lua name");
            }
        }
    }
}

#[test]
fn reserved_name_classifies_whole_case_sensitive_names_only() {
    assert_eq!(reserved_name("store"), Some(Reserved::EngineGlobal));
    assert_eq!(reserved_name("pairs"), Some(Reserved::LuaGlobal));
    assert_eq!(reserved_name("utf8"), Some(Reserved::LuaGlobal));
    assert_eq!(reserved_name("end"), Some(Reserved::LuaKeyword));
    for name in ["Store", "stores", "input", "search", ""] {
        assert_eq!(reserved_name(name), None, "{name:?} is not reserved");
    }
}
