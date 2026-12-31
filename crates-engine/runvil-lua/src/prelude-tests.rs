//! Tests for Pack prelude install: the restricted environment, the
//! collision checks, the top-level seal, and load failures.

use std::num::NonZeroU32;

use mlua::{Table, Value};
use runvil_engine_types::packs::Prelude;
use runvil_types::PackId;
use serde_json::json;

use super::{defined_globals, install_preludes};
use crate::test_vm::{BuiltVm, TestVm, for_each_vm_seed};
use crate::tests::refusal_line;
use crate::{CoroStep, LuaProgram, Request, SectionVm, YieldParse};

#[path = "prelude-tests-environment.rs"]
mod environment;

/// Builds a section VM through section setup up to where preludes install:
/// Engine injection with one field in `args`, the Engine globals, the
/// control globals, and every coroutine yield shim, whose install puts
/// `models.loop` on `models` and the `store` table in `_G` too.
#[track_caller]
fn prelude_vm(setup: TestVm<'_>) -> BuiltVm {
    let args = json!({ "mode": "args" });
    setup.args(&args).shims().build()
}

/// [`section_vm`] with the guarded `var` seeded from `var`.
#[track_caller]
fn section_vm_with_var(var: &serde_json::Value) -> BuiltVm {
    prelude_vm(TestVm::new().var(var))
}

#[track_caller]
fn section_vm() -> BuiltVm {
    prelude_vm(TestVm::new())
}

fn prelude(pack: &str, source: &str) -> Prelude {
    Prelude::new(PackId::parse(pack).expect("a valid Pack id"), source)
}

/// Installs `preludes` and returns the failure's message.
fn install_failure(vm: &SectionVm, preludes: &[Prelude]) -> String {
    install_preludes(vm.lua(), preludes)
        .expect_err("the install must fail")
        .to_string()
}

/// Every name bound in the VM's `_G`, sorted.
fn global_names(vm: &SectionVm) -> Vec<String> {
    let mut names: Vec<String> = vm
        .lua()
        .globals()
        .pairs::<Value, Value>()
        .map(|pair| {
            let (key, _) = pair.expect("the globals walk");
            match key {
                Value::String(name) => name.to_string_lossy(),
                other => format!("{other:?}"),
            }
        })
        .collect();
    names.sort();
    names
}

/// The part of a failure message after `stack traceback:`.
fn traceback(message: &str) -> &str {
    message
        .split_once("stack traceback:")
        .map_or("", |(_, traceback)| traceback)
}

#[test]
fn a_table_global_is_sealed_at_its_top_level() {
    let vm = section_vm();
    install_preludes(
        vm.lua(),
        &[prelude(
            "kit",
            "kit = {}\nfunction kit.greet(name) return 'hi ' .. name end",
        )],
    )
    .expect("the prelude installs");

    vm.assert_values(&[
        ("kit.greet('ada')", r#""hi ada""#),
        ("getmetatable(kit)", r#""kit is sealed""#),
        (
            "local names = {}\n\
             for name in pairs(kit) do names[#names + 1] = name end\n\
             return table.concat(names, ',')",
            r#""greet""#,
        ),
    ]);
    vm.assert_raises(&[
        (
            "kit.extra = 1",
            "kit is read-only: Pack `kit` defines it; cannot set 'extra'",
        ),
        (
            "kit[1] = 1",
            "kit is read-only: Pack `kit` defines it; cannot set '1'",
        ),
        (
            "kit[true] = 1",
            "kit is read-only: Pack `kit` defines it; cannot set 'boolean'",
        ),
    ]);
}

#[test]
fn non_table_globals_and_pack_names_install_and_json_is_visible() {
    let vm = section_vm();
    install_preludes(
        vm.lua(),
        &[
            prelude(
                "kit",
                "kit_name = ...\nanswer = 42\nlabel = 'kit'\n\
                 function shout(text) return string.upper(text) end\n\
                 kit = {}\n\
                 function kit.probe() return json.decode('[1]')[1] .. '|' .. json.encode({ b = 1, a = { 1, 2 } }) end",
            ),
            prelude("other-kit", "other_name = ..."),
        ],
    )
    .expect("the preludes install");
    vm.assert_values(&[
        (
            "{ answer, label, type(shout), shout('hey') }",
            r#"[42,"kit","function","HEY"]"#,
        ),
        ("{ kit_name, other_name }", r#"["kit","other-kit"]"#),
        ("kit.probe()", r#""1|{\"a\":[1,2],\"b\":1}""#),
    ]);
}

#[test]
fn prelude_var_view_supports_len_pairs_next_concat_and_json_encode_live_while_staying_read_only() {
    let vm = section_vm_with_var(&json!({
        "mode": "fast",
        "items": ["a", "b"],
        "nested": { "k": 1 },
    }));
    install_preludes(
        vm.lua(),
        &[prelude(
            "kit",
            "\
kit = {}
function kit.inspect()
  local keys = {}
  for k in pairs(var) do keys[#keys + 1] = k end
  local first_k = next(var)
  return #var.items, table.concat(var.items, ','), table.concat(keys, ','), first_k, json.encode(var)
end
function kit.mutate_nested_via_pairs()
  for k, v in pairs(var) do
    if k == 'nested' then v.k = 99 end
  end
end",
        )],
    )
    .expect("the prelude installs");

    let (len, joined, keys, first_k, encoded): (i64, String, String, String, String) =
        vm.eval("return kit.inspect()");
    assert_eq!(len, 2);
    assert_eq!(joined, "a,b");
    assert_eq!(keys, "items,mode,nested");
    assert_eq!(first_k, "items");
    assert_eq!(
        encoded,
        r#"{"items":["a","b"],"mode":"fast","nested":{"k":1}}"#
    );

    // Mutations in section code are visible live through the prelude's var view.
    vm.exec("var.items[#var.items + 1] = 'c'\nvar.nested.k = 2\nvar.extra = json.array()");
    let (len2, joined2, keys2, _, encoded2): (i64, String, String, String, String) =
        vm.eval("return kit.inspect()");
    assert_eq!(len2, 3);
    assert_eq!(joined2, "a,b,c");
    assert_eq!(keys2, "extra,items,mode,nested");
    assert_eq!(
        encoded2,
        r#"{"extra":[],"items":["a","b","c"],"mode":"fast","nested":{"k":2}}"#
    );

    // Nested tables obtained via pairs(var) remain strictly read-only.
    let (ok, err): (bool, String) = vm.eval(
        "local ok, err = pcall(kit.mutate_nested_via_pairs)\n\
         return ok, tostring(err)",
    );
    assert!(!ok, "writing through pairs(var) nested value must fail");
    assert!(
        err.contains("var.nested is read-only inside a Pack prelude; cannot set 'k'"),
        "unexpected refusal: {err}"
    );
    assert_eq!(vm.eval::<i64>("return var.nested.k"), 2);
}

#[test]
fn section_code_encoding_a_sealed_global_gets_the_preludes_hidden_table() {
    let vm = section_vm();
    install_preludes(
        vm.lua(),
        &[prelude("kit", "cfg = { name = 'kit', sizes = { 1, 2 } }")],
    )
    .expect("the prelude installs");
    let (text, seal): (String, String) = vm.eval("return json.encode(cfg), getmetatable(cfg)");
    assert_eq!(text, r#"{"name":"kit","sizes":[1,2]}"#);
    assert_eq!(seal, "cfg is sealed", "the global is the sealed view");
}

#[test]
fn a_prelude_that_assigns_no_global_installs_nothing() {
    let vm = section_vm();
    let before = global_names(&vm);
    install_preludes(
        vm.lua(),
        &[prelude(
            "quiet",
            "local helper = 1\nlocal function unused() return helper end",
        )],
    )
    .expect("the prelude installs");
    assert_eq!(global_names(&vm), before);
}

#[test]
fn reserved_engine_globals_are_refused_and_leave_namespaces_in_place() {
    for name in ["tools", "store", "models"] {
        let vm = section_vm();
        let before: mlua::Table = vm.lua().globals().raw_get(name).expect("a raw read");
        let message = install_failure(&vm, &[prelude("kit", &format!("{name} = {{}}"))]);
        assert!(
            message.contains(&format!(
                "Pack `kit`: its prelude defines the global `{name}`, \
                 which is reserved as an Engine global"
            )),
            "the collision names the Pack, the global, and the reservation: {message}"
        );
        let after: mlua::Table = vm.lua().globals().raw_get(name).expect("a raw read");
        assert_eq!(
            after, before,
            "the refused prelude left `{name}` bound as it was"
        );
    }

    let vm = section_vm();
    vm.install_lazy_prose(|_| Ok("the block's prose".to_owned()))
        .expect("the prose guard installs");
    for name in ["item", "args", "prose", "context"] {
        let message = install_failure(&vm, &[prelude("kit", &format!("{name} = 1"))]);
        assert!(
            message.contains("Pack `kit`")
                && message.contains(&format!("`{name}`"))
                && message.contains("reserved"),
            "the collision names the Pack and the reserved global `{name}`: {message}"
        );
    }

    install_preludes(
        vm.lua(),
        &[prelude("kit", "function ui() return 'mine' end")],
    )
    .expect("`ui` is no Engine global, so the prelude installs");
    assert_eq!(vm.eval::<String>("return ui()"), "mine");
}

#[test]
fn a_prelude_sets_and_reads_metatables_as_the_base_functions_do() {
    let vm = section_vm();
    install_preludes(
        vm.lua(),
        &[prelude(
            "meta",
            "kit = {}\n\
             local shape = { __index = function(_, key) return key .. '!' end }\n\
             function kit.make() return setmetatable({}, shape) end\n\
             function kit.shaped(t) return getmetatable(t) == shape end\n\
             function kit.lock()\n\
               local t = setmetatable({}, { __metatable = 'locked' })\n\
               local ok, err = pcall(setmetatable, t, {})\n\
               return getmetatable(t), ok, tostring(err)\n\
             end",
        )],
    )
    .expect("the prelude installs");
    let (field, shaped): (String, bool) =
        vm.eval("local t = kit.make()\nreturn t.x, kit.shaped(t)");
    assert_eq!((field.as_str(), shaped), ("x!", true));
    let (label, ok, message): (String, bool, String) = vm.eval("return kit.lock()");
    assert_eq!(label, "locked");
    assert!(!ok, "a protected metatable refuses replacement");
    assert_eq!(message, "cannot change a protected metatable");
}

#[test]
fn two_preludes_defining_one_global_fail_naming_both_packs() {
    let vm = section_vm();
    let message = install_failure(
        &vm,
        &[prelude("one", "shared = 1"), prelude("two", "shared = 2")],
    );
    assert!(
        message.contains("Pack `two`")
            && message.contains("`shared`")
            && message.contains("Pack `one`"),
        "the collision names the global and both Packs: {message}"
    );
}

#[test]
fn a_global_whose_name_is_not_a_utf8_string_fails_naming_the_key() {
    for (source, key) in [
        ("_ENV[1] = true", "a key of type integer"),
        (
            "_ENV['\\xff'] = true",
            "a string key that is not valid UTF-8",
        ),
    ] {
        let vm = section_vm();
        let message = install_failure(&vm, &[prelude("kit", source)]);
        assert!(
            message.contains("Pack `kit`")
                && message.contains(key)
                && message.contains("must be a UTF-8 string"),
            "the refusal names the Pack and the key: {message}"
        );
    }
}

#[test]
fn a_prelude_with_several_globals_to_refuse_fails_for_the_same_one_in_every_vm() {
    // Each VM walks the prelude's globals under its own hash seed. The
    // refusal names the first key in the shared order: a boolean comes
    // before a number, and a table after every string.
    for_each_vm_seed(8, |vm| {
        let message = install_failure(
            &vm,
            &[prelude(
                "kit",
                "_ENV[{}] = 1 _ENV['\\xff'] = 1 _ENV[2] = 1 _ENV[true] = 1 _ENV[1.5] = 1",
            )],
        );
        assert_eq!(
            message,
            "Pack `kit`: its prelude defines a global under a key of type boolean; a global's \
             name must be a UTF-8 string",
        );
    });
}

#[test]
fn the_globals_of_a_prelude_are_read_without_a_reference_to_each_value() {
    // `mlua` panics when the stack that holds the Lua values Rust refers to
    // cannot grow, and a reference to each of 50,000 values needs it to.
    // With this little memory left it cannot.
    let lua = mlua::Lua::new();
    let env = lua
        .load("local env = {} for i = 1, 50000 do env['g' .. i] = 'v' end return env")
        .eval::<Table>()
        .expect("the environment builds");
    lua.set_memory_limit(lua.used_memory() + 64 * 1024)
        .expect("the limit is set");
    let pack = PackId::parse("kit").expect("a valid Pack id");
    let defined = defined_globals(&pack, &env).expect("the names are read");
    assert_eq!(defined.len(), 50_000);
}

#[test]
fn a_prelude_that_raises_or_yields_while_loading_fails_naming_its_pack_and_line() {
    for (pack, source, needle, frame) in [
        (
            "boom",
            "local x = 1\nerror('boom')",
            "boom.",
            "pack:boom:2:",
        ),
        ("eager", "tools.call('eager/run')", "yield", "pack:eager:1:"),
        (
            "seeder",
            "local seed = 'seed'\nstore.write('seeded.txt', seed)",
            "yield",
            "pack:seeder:2:",
        ),
    ] {
        let vm = section_vm();
        let message = install_failure(&vm, &[prelude(pack, source)]);
        assert!(
            message.starts_with(&format!("Pack `{pack}`: its prelude failed to load: "))
                && message.contains(needle)
                && message.contains(
                    "A prelude only defines functions; it must not call tools or the store while \
                     loading."
                ),
            "{pack}: {message}"
        );
        assert!(
            traceback(&message).contains(frame),
            "{pack} traceback: {message}"
        );
    }

    // Lua writes `?:?: ` in front of a failure it raises in a function of
    // the Engine's that has no debug info, such as a stack overflow under
    // `tostring`.
    let vm = section_vm();
    let message = install_failure(&vm, &[prelude("boom", "error('?:?: boom', 0)")]);
    assert_eq!(
        message.split("\nstack traceback:").next(),
        Some(
            "Pack `boom`: its prelude failed to load: boom. A prelude only defines functions; it \
             must not call tools or the store while loading."
        )
    );
}

#[test]
fn a_rust_panic_during_install_preludes_returns_an_internal_error() {
    let vm = section_vm();
    let boom = vm
        .lua()
        .create_function(|_, ()| -> mlua::Result<()> {
            panic!("simulated prelude panic");
        })
        .expect("registering test callback succeeds");
    let json: mlua::Table = vm
        .lua()
        .globals()
        .raw_get("json")
        .expect("json table is installed");
    json.raw_set("boom", boom)
        .expect("installing test field succeeds");
    let err = install_preludes(vm.lua(), &[prelude("boom", "json.boom()")])
        .expect_err("panic during install_preludes returns Err instead of unwinding");
    assert_eq!(err.code, runvil_types::ErrorCode::Internal);
    assert!(
        err.message.contains("simulated prelude panic"),
        "panic payload is preserved: {}",
        err.message
    );
}

#[test]
fn a_prelude_global_colliding_with_an_unreserved_engine_global_is_refused() {
    let vm = section_vm();
    assert_eq!(crate::reserved_name("engine_extra"), None);
    vm.lua()
        .globals()
        .raw_set("engine_extra", 1)
        .expect("raw-setting the global succeeds");
    let message = install_failure(&vm, &[prelude("kit", "engine_extra = 2")]);
    assert!(
        message.contains("which is already an Engine global"),
        "unexpected message: {message}"
    );
}

#[test]
fn a_prelude_environment_metatable_refuses_weak_mode_and_finalizers_and_reattaches() {
    let vm = section_vm();
    install_preludes(
        vm.lua(),
        &[prelude(
            "kit",
            "local env_mt = getmetatable(_ENV)\n\
             local ok_mode = pcall(function() env_mt.__mode = 'v' end)\n\
             local ok_gc = pcall(function() env_mt.__gc = function() end end)\n\
             local clone = setmetatable({}, env_mt)\n\
             setmetatable(clone, nil)\n\
             local ok_after = pcall(function() env_mt.__mode = 'k' end)\n\
             checked = tostring(ok_mode) .. ':' .. tostring(ok_gc) .. ':' .. tostring(ok_after)",
        )],
    )
    .expect("prelude installs");
    let checked: String = vm
        .lua()
        .load("return checked")
        .eval()
        .expect("global reads");
    assert_eq!(checked, "false:false:false");
}
