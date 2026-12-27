//! Tests for the Pack objects and `tools.packs`: the walk in name order,
//! `get` and `extras`, the frozen proxy, `required`, shared objects, names
//! that collide with members, and the roster's usable and unavailable
//! Packs.

use std::collections::BTreeMap;

use runvil_engine_types::tools::ToolCatalog;
use runvil_types::PackId;

use crate::bindings::ToolSet;
use crate::error::root_text;
use crate::test_vm::{lua_over, offer_set, offers, scoped, tool_at};

/// A Lua helper joining the `name` of each Pack object in a list.
const NAMES: &str = "local function names(list)\n\
       local out = {}\n\
       for i, pack in ipairs(list) do out[i] = pack.name end\n\
       return table.concat(out, ',')\n\
     end\n";

/// A set declaring `mail`, which has no tool, beside the undeclared
/// Packs `get`, `extras`, and `tools`, whose names a member of
/// `tools.packs` or a Pack object also has.
fn colliding_set() -> ToolSet {
    ToolSet::new(
        vec![PackId::parse("mail").expect("`mail` is a valid Pack id")],
        BTreeMap::new(),
        ToolCatalog::new(["extras/list", "get/one", "tools/tools"].map(tool_at))
            .expect("the fixture ids differ"),
    )
}

#[test]
fn tools_packs_walks_every_pack_object_in_name_order_the_adhoc_pack_included() {
    let vm = lua_over(offer_set());
    let walked: (String, String, String, i64, bool) = vm.eval(&format!(
        "{NAMES}\
         local indexed = {{}}\n\
         for i = 1, #tools.packs do indexed[i] = tools.packs[i] end\n\
         local paired, keys = {{}}, {{}}\n\
         for key, pack in pairs(tools.packs) do\n\
           keys[#keys + 1] = type(key)\n\
           paired[#paired + 1] = pack\n\
         end\n\
         return names(tools.packs), names(indexed), names(paired), #tools.packs, \
           table.concat(keys, ',') == 'number,number,number,number,number'"
    ));
    let order = "adhoc,gh,subagents,user-input,web";
    assert_eq!(
        walked,
        (
            order.to_owned(),
            order.to_owned(),
            order.to_owned(),
            5,
            true
        ),
        "ipairs, integer keys, and pairs walk the Pack objects in name order, and \
         pairs yields only Packs"
    );
}

#[test]
fn get_returns_a_shared_object_or_nil_and_refuses_anything_but_one_pack_id() {
    let vm = lua_over(offer_set());
    let read: (bool, bool, bool, bool, bool) = vm.eval(
        "local web = tools.packs.get('web')\n\
         return web == tools.packs.get('web'), web == tools.packs[5], \
           tools.get('web/search').pack == web, tools.packs.get('missing') == nil, \
           tools.packs.get('web/search') == nil",
    );
    assert_eq!(
        read,
        (true, true, true, true, true),
        "one object per Pack across get, integer keys, and tool.pack; nil for an \
         unknown name and a tool id"
    );
    vm.assert_raises(&[
        (
            "tools.packs.get(42)",
            "tools.packs.get takes one Pack id, got integer",
        ),
        (
            "tools.packs.get({ 'web', 'subagents' })",
            "tools.packs.get takes one Pack id, got table",
        ),
        (
            "tools.packs.get()",
            "tools.packs.get takes one Pack id, got nil",
        ),
    ]);
}

#[test]
fn tools_packs_and_pack_objects_are_frozen_and_other_keys_read_nil() {
    let vm = lua_over(offer_set());
    vm.assert_values(&[
        ("tools.packs['web']", "nil"),
        ("tools.packs['name']", "nil"),
        ("tools.packs[99]", "nil"),
        ("getmetatable(tools.packs)", r#""tools.packs is read-only""#),
    ]);
    vm.assert_raises(&[
        ("tools.packs.get = nil", "tools.packs is read-only"),
        ("tools.packs[1] = 'web'", "tools.packs is read-only"),
        ("tools.packs['web'] = 1", "tools.packs is read-only"),
        (
            "setmetatable(tools.packs, nil)",
            "cannot change a protected metatable",
        ),
        (
            "tools.packs.get('web').name = 'x'",
            "Pack objects are frozen: cannot assign field \"name\"",
        ),
        (
            "tools.packs.get('web').extra = 1",
            "Pack objects are frozen: cannot assign field \"extra\"",
        ),
    ]);
    vm.assert_values(&[("tools.packs.get('web').name", r#""web""#)]);
    // A key that is not UTF-8 has a text too, and a long one is cut,
    // where a long key of UTF-8 is whole. A key that is neither a string
    // nor a number is named by its type, without the quotes of a field's
    // name.
    let whole = format!("{:?}", "a".repeat(100));
    let cut = format!("{:?}", format!("{}... (101 bytes)", "a".repeat(64)));
    for (key, field) in [
        ("'a\\xff'", "\"a\u{fffd}\""),
        ("string.rep('a', 100)", whole.as_str()),
        ("string.rep('a', 100) .. '\\xff'", cut.as_str()),
        ("5", "\"5\""),
        ("5.0", "\"5.0\""),
        ("'boolean'", "\"boolean\""),
        ("true", "boolean"),
    ] {
        assert_eq!(
            root_text(&vm.eval_err(&format!("tools.packs.get('web')[{key}] = 1"))),
            format!("Pack objects are frozen: cannot assign field {field}"),
            "{key}"
        );
    }
}

#[test]
fn extras_are_the_usable_undeclared_packs_in_a_fresh_array() {
    let vm = lua_over(offer_set());
    let result: (String, bool, bool) = vm.eval(&format!(
        "{NAMES}\
         local extras = tools.packs.extras()\n\
         return names(extras), extras ~= tools.packs.extras(), \
           extras[1] == tools.packs.get('gh')"
    ));
    assert_eq!(
        result,
        ("gh,subagents".to_owned(), true, true),
        "never a declared Pack, the adhoc Pack, or a Pack that cannot serve"
    );
}

#[test]
fn required_is_true_only_for_a_declared_pack() {
    let vm = lua_over(colliding_set());
    let required: (bool, bool, bool, bool, bool) = vm.eval(
        "return tools.packs.get('mail').required, tools.packs.get('tools').required, \
           tools.packs.get('adhoc').required, #tools.packs.get('tools').tools > 0, \
           #tools.packs.get('mail').tools > 0",
    );
    assert_eq!(
        required,
        (true, false, false, true, false),
        "a declared Pack is required even with no tools, and #pack.tools tells \
         whether it has tools"
    );
}

#[test]
fn packs_whose_names_collide_with_members_are_reached_through_get_and_offered_by_id() {
    let vm = lua_over(colliding_set());
    let reads: (String, String, String, String, bool, bool) = vm.eval(
        "return tools.packs.get('get').name, tools.packs.get('extras').name, \
           tools.packs.get('tools').name, tools.packs.get('tools').tools[1].id, \
           type(tools.packs.get) == 'function', type(tools.packs.extras) == 'function'",
    );
    assert_eq!(
        reads,
        (
            "get".to_owned(),
            "extras".to_owned(),
            "tools".to_owned(),
            "tools/tools".to_owned(),
            true,
            true
        )
    );
    vm.exec("tools.offer({ 'get', 'extras', 'tools' })");
    assert_eq!(offers(&vm), ["static:get", "static:extras", "static:tools"]);
    assert_eq!(scoped(&vm), ["get_one", "extras_list", "tools_tools"]);
}

#[test]
fn pack_and_tool_objects_hold_no_field_beyond_their_own() {
    let vm = lua_over(colliding_set());
    let extra: Option<String> = vm.eval(
        "local probes = {\n\
           { tools.packs.get('tools'), { 'get', 'extras', 'id', 'vendor', 'pack' } },\n\
           { tools.get('tools/tools'), { 'tools', 'name', 'required', 'vendor', 'alias' } },\n\
         }\n\
         for _, probe in ipairs(probes) do\n\
           for _, field in ipairs(probe[2]) do\n\
             local ok, value = pcall(function() return probe[1][field] end)\n\
             if ok and value ~= nil then return field end\n\
           end\n\
         end\n\
         return nil",
    );
    assert_eq!(extra, None);
}

#[test]
fn the_adhoc_pack_reads_live_descriptors_in_id_order_with_shared_objects() {
    let vm = lua_over(offer_set());
    vm.exec(
        r#"
        local pack = tools.packs.get("adhoc")
        local empty = pack.tools
        local function define(name)
            return tools.adhoc({name = name, description = "test"}, function() end)
        end
        local last = define("Zoo")
        local before = pack.tools
        local first = define("a")
        local middle = define("B" .. string.rep("c", 63))
        local after = pack.tools
        assert(#empty == 0 and #before == 1 and before[1] == last)
        assert(#after == 3 and after[1] == first and after[2] == middle and after[3] == last)
        assert(after[3] == tools.get("adhoc/zoo"))
        after[1] = nil
        assert(pack.tools[1] == first)
        "#,
    );
}

#[test]
fn a_packs_tools_are_the_shared_tool_objects_in_a_fresh_array_that_offer_takes() {
    let vm = lua_over(offer_set());
    let result: (i64, bool, bool, bool) = vm.eval(
        "local web = tools.packs.get('web')\n\
         local tools_list = web.tools\n\
         tools.offer(web.tools)\n\
         return #tools_list, tools_list[1] == tools.get('web/fetch'), \
           tools_list[2] == tools.get('web/search'), web.tools ~= tools_list",
    );
    assert_eq!(
        result,
        (2, true, true, true),
        "a Pack's tools are its shared tool objects, in id order, in a new array per read"
    );
    assert_eq!(
        scoped(&vm),
        ["web_fetch", "web_search"],
        "tools.offer takes a Pack's tools array"
    );
}

#[test]
fn every_tool_objects_pack_is_its_packs_object() {
    let vm = lua_over(offer_set());
    let mismatched: String = vm.eval(
        "local bad, walked = {}, 0\n\
         for _, pack in ipairs(tools.packs) do\n\
           for _, tool in ipairs(pack.tools) do\n\
             walked = walked + 1\n\
             if tool.pack ~= pack or tool.pack.name ~= tool.id:match('^[^/]+') then\n\
               bad[#bad + 1] = tool.id\n\
             end\n\
           end\n\
         end\n\
         assert(walked == 5, 'every tool is walked')\n\
         return table.concat(bad, ',')",
    );
    assert_eq!(
        mismatched, "",
        "each tool object's pack is == to its Pack's object"
    );
}

#[test]
fn the_render_lists_each_offer_in_call_order_each_tool_once() {
    let vm = lua_over(offer_set());
    vm.exec(
        "tools.offer('web/search')\n\
         tools.offer({ 'gh', 'web', 'user-input' })",
    );
    let before = scoped(&vm);
    assert_eq!(
        before,
        [
            "web_search",
            "gh_issues_list",
            "gh_search",
            "web_fetch",
            "user-input_ask"
        ],
        "each offer in call order, a Pack's tools in id order, each tool at its first place"
    );
    vm.exec("tools.offer('subagents')");
    assert_eq!(scoped(&vm), before, "a Pack with no tools adds nothing");
}

#[test]
fn a_usable_roster_pack_with_no_tools_has_an_object_and_is_an_extra() {
    let vm = lua_over(offer_set());
    let result: (String, i64, bool) = vm.eval(
        "tools.offer('subagents')\n\
         local stub = tools.packs.get('subagents')\n\
         return stub.name, #stub.tools, stub.required",
    );
    assert_eq!(result, ("subagents".to_owned(), 0, false));
    assert_eq!(offers(&vm), ["static:subagents"]);
    assert!(
        scoped(&vm).is_empty(),
        "offering a Pack with no tools adds nothing to a round"
    );
}

#[test]
fn an_unavailable_roster_pack_has_no_object_and_offering_it_raises_its_reason() {
    let vm = lua_over(offer_set());
    let missing: bool = vm.eval("return tools.packs.get('mcp') == nil");
    assert!(missing, "an unavailable Pack has no object");
    let unavailable = "tools.offer: the mcp Pack is unavailable in this run: \
                       the mcp server is down";
    vm.assert_raises(&[
        ("tools.offer('mcp')", unavailable),
        ("tools.offer({ 'web', 'mcp' })", unavailable),
    ]);
    assert!(offers(&vm).is_empty(), "a refused call records no Pack");
}
