//! The globals a section reads: the `tasks` namespace, `item`, `var` across
//! the walk, `call`, and fanout arms and the line its failed read-back is
//! placed on, bare globals in prose, and the `sys` metadata.

use runvil_engine_types::error::ErrorCode;

use super::*;
use crate::test_support::at_line;

/// The `tasks` global is the task namespace (`tasks.spawn` and the
/// waits), not a control-flow table: indexing it by a section path reads
/// nil, and control flow takes section paths only.
#[test]
fn tasks_global_is_the_task_namespace() {
    let source = prompt(
        "",
        &[(
            "Main",
            "
            assert(type(tasks) == 'table', 'the tasks namespace is installed')
            assert(type(tasks.spawn) == 'function', 'tasks.spawn is a namespace function')
            assert(tasks['../Main'] == nil, 'the namespace is not a table of sections')
            return 'ok'",
        )],
    );
    assert_eq!(Scenario::new(source).run().text(), "ok");
}

/// A walked section never sees the fanout `item` global: the seed split
/// installs `item` only for an arm, so a regression seeding it on the walk
/// path must fail here.
#[test]
fn item_global_is_absent_in_a_walked_section() {
    let source = one_section(
        "
        assert(item == nil, 'a walked section must not see the fanout item global')
        return 'ok'",
    );
    assert_eq!(Scenario::new(source).run().text(), "ok");
}

/// `{{ item }}` in walked (non-arm) prose is a substitution error at the
/// read site: the walk pins `item: None`, so only a spawned task's first
/// entry (a fanout arm's included) may reference it.
#[test]
fn item_in_walked_prose_is_a_substitution_error() {
    let source = PromptSource::new().prose(
        "Only",
        "
        Ask about {{ item }}.

        ```lua
        return prose
        ```",
    );
    let trace = Scenario::new(source.build()).run();
    let rendered = trace.error().to_string();
    assert!(
        rendered.contains("{{ item }} is nil"),
        "the walked section's prose must reject {{ item }}: {rendered}"
    );
}

/// Each fanout arm seeds `var` from a fresh clone of the caller's `var` (here
/// the value the preamble wrote), so an arm reads the caller's entries but
/// sibling and caller writes never cross arm boundaries.
#[test]
fn fanout_arms_get_fresh_var_clones() {
    let source = PromptSource::new()
        .preamble("var.from_preamble = 'seeded'")
        .section(
            "Parent",
            "
            local r = tasks.fanout('Worker', {'a', 'b'})
            assert(var.a == nil and var.b == nil, 'arm writes must not reach the caller')
            return r[1].text .. r[2].text",
        )
        .section(
            "### Worker",
            "
            assert(var.from_preamble == 'seeded', 'an arm var clones the caller var in')
            local sibling = item == 'a' and 'b' or 'a'
            assert(var[sibling] == nil, 'each arm gets a fresh clone')
            var[item] = true
            return item",
        );
    assert_eq!(Scenario::new(source.build()).run().text(), "ab");
}

/// The walk's `var` table persists: the preamble is the walk's first section,
/// and one section's writes reach the next across both fall-through and a
/// jump.
#[test]
fn var_persists_across_sections_fallthrough_and_jump() {
    let source = PromptSource::new()
        .preamble("var.from_preamble = 'seed'")
        .section(
            "A",
            "
            assert(var.from_preamble == 'seed', 'the preamble var writes must reach the next section')
            var.from_a = 'a'
            jump('../C')",
        )
        .section("B", "error('the jump must skip B')")
        .section(
            "C",
            "
            assert(var.from_preamble == 'seed', 'the jump shares the walk var')
            assert(var.from_a == 'a', 'the jump keeps the jumper writes')
            var.from_c = 'c'",
        )
        .section(
            "D",
            "
            assert(var.from_c == 'c', 'fall-through after the jumped target keeps var')
            return var.from_preamble .. var.from_a .. var.from_c",
        );
    assert_eq!(Scenario::new(source.build()).run().text(), "seedac");
}

/// `call` clones the caller's `var` in: the contained chain reads the
/// clone, and its writes are discarded when the chain ends.
#[test]
fn call_clones_var_in_and_discards_child_writes() {
    let source = prompt(
        "",
        &[
            (
                "Main",
                "
                var.shared = 'caller'
                local r = call('../Sub')
                assert(r == 'sub saw caller', 'the child reads the cloned var')
                assert(var.child_write == nil, 'child writes must not reach the caller')
                return 'ok'",
            ),
            (
                "Sub",
                "
                var.child_write = 'sub'
                return 'sub saw ' .. var.shared",
            ),
        ],
    );
    assert_eq!(Scenario::new(source).run().text(), "ok");
}

/// The `var` write guard turns a non-JSON assignment into a run failure at
/// the assigning line (the lua module tests pin the guard's messages).
#[test]
fn var_write_of_a_function_fails_the_run() {
    let trace = Scenario::new(one_section("var.f = function() end")).run();
    let error = trace.error();
    assert_eq!(
        error.code,
        ErrorCode::LuaRuntime,
        "the guard raises in Lua: {error}"
    );
    assert!(
        error
            .to_string()
            .contains("var.f must be JSON data, got function"),
        "the guard error must name the field and the type: {error}"
    );
}

/// The `var` read-back at a section's fall-through fails on the section's
/// last Lua block, the walk having moved past it and its trailing prose.
#[test]
fn a_var_read_back_failure_at_fall_through_is_placed_on_the_last_lua_block() {
    let source = PromptSource::new().prose(
        "Only",
        "
        ```lua
        var.first = true
        ```

        ```lua
        local later = true
        var = 5
        ```

        Trailing commentary.",
    );
    let error = Scenario::new(source.build()).run().error().clone();
    assert!(
        error.to_string().contains("global was reassigned"),
        "{error}"
    );
    assert_eq!(error.at, at_line(14), "{error:?}");
}

/// The `var` read-back at a jump fails on the jumping block, not on the
/// section's last one.
#[test]
fn a_var_read_back_failure_at_a_jump_is_placed_on_the_jumping_block() {
    let source = PromptSource::new()
        .prose(
            "A",
            "
            ```lua
            local leaving = true
            var = 5
            jump('../B')
            ```

            ```lua
            error('the jump leaves this block unrun')
            ```",
        )
        .section("B", "return 'unreached'");
    let error = Scenario::new(source.build()).run().error().clone();
    assert!(
        error.to_string().contains("global was reassigned"),
        "{error}"
    );
    assert_eq!(error.at, at_line(10), "{error:?}");
}

/// The `var` read-back at a scalar return fails on the returning block,
/// not on the section's last one.
#[test]
fn a_var_read_back_failure_at_a_return_is_placed_on_the_returning_block() {
    let source = PromptSource::new().prose(
        "Only",
        "
        ```lua
        var.first = true
        ```

        ```lua
        local done = true
        var = 5
        return 'early'
        ```

        ```lua
        error('the return leaves this block unrun')
        ```",
    );
    let error = Scenario::new(source.build()).run().error().clone();
    assert!(
        error.to_string().contains("global was reassigned"),
        "{error}"
    );
    assert_eq!(error.at, at_line(14), "{error:?}");
}

/// A bare global (`x = 42` without `local`) resolves in prose read through
/// the lazy `prose` value, with dotted paths indexing into a table global
/// and a whole table rendering as JSON.
#[test]
fn bare_global_resolves_in_prose() {
    let source = PromptSource::new().prose(
        "Only",
        "
        ```lua
        answer = 42
        data = { score = 9 }
        ```

        The answer is {{ answer }}; score {{ data.score }}; raw {{ data }}.

        ```lua
        return prose
        ```",
    );
    assert_eq!(
        Scenario::new(source.build()).run().text(),
        "The answer is 42; score 9; raw {\"score\":9}."
    );
}

/// A `{{ }}` path whose first segment names no known namespace and no bare
/// global is a hard substitution error at the read site.
#[test]
fn missing_bare_global_in_prose_errors() {
    let source = PromptSource::new().prose(
        "Only",
        "
        {{ ghost }} here.

        ```lua
        return prose
        ```",
    );
    let trace = Scenario::new(source.build()).run();
    let error = trace.error();
    assert_eq!(
        error.code,
        ErrorCode::Substitution,
        "the Lua read of `prose` raises the substitution failure: {error}"
    );
    assert!(
        error
            .to_string()
            .contains("unknown namespace or global 'ghost'"),
        "the error must name the missing global: {error}"
    );
}

/// A bare global holding `json.null` reads as JSON null, so naming it in
/// prose is the null-value substitution failure a null `var` field is.
#[test]
fn bare_global_holding_json_null_in_prose_is_the_null_value_failure() {
    let source = PromptSource::new().prose(
        "Only",
        "
        ```lua
        nothing = json.null
        ```

        Value: {{ nothing }}.

        ```lua
        return prose
        ```",
    );
    let trace = Scenario::new(source.build()).run();
    let error = trace.error();
    assert_eq!(
        error.code,
        ErrorCode::Substitution,
        "the Lua read of `prose` raises the substitution failure: {error}"
    );
    let rendered = error.to_string();
    assert!(
        rendered.contains("missing {{ nothing }}") && rendered.contains("[NullValue at byte "),
        "the error is the null-value failure naming the global: {rendered}"
    );
}

#[test]
fn sys_exposes_section_metadata() {
    let source = prompt(
        "",
        &[
            (
                "Alpha",
                "
                assert(sys.section_name == 'Alpha')
                assert(sys.section_count == 2)",
            ),
            (
                "Beta",
                "
                assert(sys.section_name == 'Beta')
                assert(sys.section_count == 2)
                return 'done'",
            ),
        ],
    );
    assert_eq!(Scenario::new(source).run().text(), "done");
}

/// The preamble is a top-level section whose name is the empty string:
/// `sys.section_name` is `''` there, it takes the root chain's first entry,
/// and `sys.section_count` counts it with the sections under headings.
#[test]
fn sys_names_the_preamble_with_the_empty_string_and_counts_it_as_a_section() {
    let source = PromptSource::new()
        .preamble(
            "
            assert(sys.section_name == '', 'the preamble has the empty name')
            assert(sys.id == '0.0', 'the preamble takes entry 0 of the root chain')
            assert(sys.section_count == 2, 'the count includes the preamble')",
        )
        .section(
            "Alpha",
            "
            assert(sys.id == '0.1', 'the section after the preamble takes entry 1')
            assert(sys.section_count == 2, 'every section reads the same count')
            return sys.section_name",
        );
    assert_eq!(Scenario::new(source.build()).run().text(), "Alpha");
}

/// `sys` holds no run label: reading `sys.execution` in a section raises
/// the sealed-sys unknown-field error, as any absent `sys` field does.
#[test]
fn sys_holds_no_execution_label() {
    let trace = Scenario::new(prompt("", &[("Only", "return tostring(sys.execution)")])).run();
    let rendered = trace.error().to_string();
    assert!(
        rendered.contains("unknown sys field 'execution'"),
        "sys.execution is absent in a section: {rendered}"
    );
}

#[test]
fn dotted_bare_global_walks_tables_without_converting_siblings_or_indexing_strings() {
    // `cfg.name` and `math.pi` must succeed even though sibling keys hold
    // functions.
    let ok_source = PromptSource::new().prose(
        "Only",
        "
        ```lua
        cfg = { name = 'ok', helper = function() return 1 end }
        ```

        name={{ cfg.name }} pi={{ math.pi }}

        ```lua
        return prose
        ```",
    );
    let ok_trace = Scenario::new(ok_source.build()).run();
    let rendered = ok_trace.text();
    assert!(
        rendered.starts_with("name=ok pi=3.14159"),
        "expected dotted bare-global lookup to resolve cfg.name and math.pi, got: {rendered}"
    );

    // `{{ ghost.x }}` keeps `unknown_namespace`.
    let ghost_source = PromptSource::new().prose(
        "Only",
        "
        {{ ghost.x }}

        ```lua
        return prose
        ```",
    );
    let ghost_trace = Scenario::new(ghost_source.build()).run();
    let ghost_err = ghost_trace.error();
    assert_eq!(ghost_err.code, ErrorCode::Substitution);
    assert_eq!(
        ghost_err
            .facts
            .get(&runvil_engine_types::error::ErrorFact::Reason)
            .and_then(|v| v.as_str()),
        Some("unknown_namespace"),
        "missing root global must keep unknown_namespace: {ghost_err:?}"
    );

    // `{{ str.upper }}` must report `missing_key` instead of indexing Lua's
    // string metatable into a function.
    let str_source = PromptSource::new().prose(
        "Only",
        "
        ```lua
        str = 'hello'
        ```

        {{ str.upper }}

        ```lua
        return prose
        ```",
    );
    let str_trace = Scenario::new(str_source.build()).run();
    let str_err = str_trace.error();
    assert_eq!(str_err.code, ErrorCode::Substitution);
    assert_eq!(
        str_err
            .facts
            .get(&runvil_engine_types::error::ErrorFact::Reason)
            .and_then(|v| v.as_str()),
        Some("missing_key"),
        "indexing a string global must return missing_key, not index string metatable: {str_err:?}"
    );
}

#[test]
fn returning_a_table_from_a_block_places_the_error_on_that_block_not_the_caller() {
    let top_md = "\
---
name: top-bad-return
description: test
runvil: 0
---

## Only

```lua
return {}
```
";
    let top_trace = Scenario::new(top_md).run();
    let top_err = top_trace.error();
    assert_eq!(top_err.code, ErrorCode::LuaRuntime);
    assert_eq!(
        top_err.at.as_ref().map(|loc| loc.start_line.get()),
        Some(10),
        "top-level `return {{}}` must be placed on the block's first line (10), got: {top_err:?}"
    );

    let child_md = "\
---
name: child-bad-return
description: test
runvil: 0
---

## Main

```lua
return call('../Child')
```

## Child

```lua
return {}
```
";
    let child_trace = Scenario::new(child_md).run();
    let child_err = child_trace.error();
    assert_eq!(child_err.code, ErrorCode::LuaRuntime);
    assert_eq!(
        child_err.at.as_ref().map(|loc| loc.start_line.get()),
        Some(16),
        "child `return {{}}` must stay placed on the child block (line 16), not caller line 10: {child_err:?}"
    );
}

#[test]
fn raising_inside_an_earlier_block_helper_maps_to_the_earlier_blocks_prompt_line() {
    let md = "\
---
name: earlier-block-helper
description: test
runvil: 0
---

## Only

```lua
function boom()
  error('from block 1')
end
```

```lua
boom()
```
";
    let trace = Scenario::new(md).run();
    let err = trace.error();
    assert_eq!(err.code, ErrorCode::LuaRuntime);
    assert!(
        !err.message.contains("[string \"line "),
        "earlier-block helper raise must not leak raw `[string \"line ...\"]`: {}",
        err.message
    );
    assert_eq!(
        err.at.as_ref().map(|loc| loc.start_line.get()),
        Some(11),
        "helper defined in block 1 must map `at` to block 1's error line (11): {err:?}"
    );
}
