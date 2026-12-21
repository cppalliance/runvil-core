//! Tests for `tools.adhoc`: the tool object it returns, the id and wire
//! name it gives, the schema it builds from `parameters`, its refusals,
//! a definition that fails partway, the adhoc Pack, and the counts an
//! adhoc tool keys.

use mlua::{LuaSerdeExt, Table, Value};
use serde_json::{Value as Json, json};

use super::super::TOOL_OBJECTS_REGISTRY;
use super::parameters::search_set;
use crate::test_vm::{TestVm, for_each_vm_seed, lua_over, offer_set, scoped};

/// The `grab` definition of the listing, held in a local.
const GRAB: &str = "local grab = tools.adhoc({\n\
       name = 'grab',\n\
       description = 'Grab a value',\n\
       parameters = { value = 'string' },\n\
     }, function(args) return 'got ' .. args.value end)\n";

/// The schema the adhoc tool with wire name `name` on `vm` binds.
fn adhoc_schema(vm: &crate::SectionVm, name: &str) -> Json {
    vm.adhoc_tools()
        .by_wire_name(name)
        .expect("the adhoc tools read")
        .unwrap_or_else(|| panic!("{name} is defined"))
        .schema()
        .clone()
}

#[test]
fn the_returned_object_is_the_tools_object_and_is_rendered_only_once_offered() {
    let vm = lua_over(offer_set());
    let fields: (bool, String, String, String, bool, bool) = vm.eval(&format!(
        "{GRAB}\
         return grab == tools.get('adhoc/grab'), grab.id, grab.description, \
           grab.parameters.properties.value.type, grab.pack == tools.packs.get('adhoc'), \
           grab.pack.tools[1] == grab"
    ));
    assert_eq!(
        fields,
        (
            true,
            "adhoc/grab".to_owned(),
            "Grab a value".to_owned(),
            "string".to_owned(),
            true,
            true
        )
    );
    assert!(scoped(&vm).is_empty(), "defining a tool offers nothing");
    vm.exec("tools.offer(tools.get('adhoc/grab'))");
    assert_eq!(scoped(&vm), ["grab"]);
}

#[test]
fn the_id_lowercases_the_name_and_the_wire_name_keeps_it() {
    let vm = lua_over(offer_set());
    let id: String = vm.eval(
        "local shout = tools.adhoc({ name = 'Shout', description = 'Uppercase text', \
           parameters = { text = 'string' } }, function(args) return args.text:upper() end)\n\
         tools.offer(shout)\n\
         assert(tools.get('adhoc/shout') == shout)\n\
         return shout.id",
    );
    assert_eq!(id, "adhoc/shout");
    assert_eq!(
        scoped(&vm),
        ["Shout"],
        "the wire name is the name as written"
    );
}

#[test]
fn each_refusal_raises_on_the_defining_line() {
    let vm = lua_over(offer_set());
    vm.exec(GRAB);
    let invalid = "tools.adhoc: invalid name \"1x\": expected [A-Za-z][A-Za-z0-9_-]{0,63}";
    for (call, expected) in [
        (
            "tools.adhoc('grab', function() end)",
            "tools.adhoc takes an attrs table first, got string",
        ),
        (
            "tools.adhoc({ name = 'x', description = 'y' })",
            "tools.adhoc takes the tool's function second, got nil",
        ),
        (
            "tools.adhoc({ name = 'x', description = 'y' }, function() end, 'z')",
            "tools.adhoc takes two arguments, got extra string",
        ),
        (
            "tools.adhoc({ name = 'grab', description = 'again' }, function() end)",
            "tools.adhoc name \"grab\" is already registered",
        ),
        (
            "tools.adhoc({ name = 'GRAB', description = 'again' }, function() end)",
            "tools.adhoc name \"GRAB\" has the id adhoc/grab, which \"grab\" already holds",
        ),
        (
            "tools.adhoc({ name = 'x', description = 'y', run = 1 }, function() end)",
            "tools.adhoc: unknown key \"run\"; accepted keys are name, description, parameters, stop",
        ),
        (
            "tools.adhoc({ name = 'x', description = 'y', stop = 'yes' }, function() end)",
            "tools.adhoc: \"stop\" must be a boolean, got string",
        ),
        (
            "tools.adhoc({ name = 'x', description = 'y', stop = 1 }, function() end)",
            "tools.adhoc: \"stop\" must be a boolean, got integer",
        ),
        (
            "tools.adhoc({ description = 'y' }, function() end)",
            "tools.adhoc: \"name\" is required",
        ),
        (
            "tools.adhoc({ name = 'x' }, function() end)",
            "tools.adhoc: \"description\" is required",
        ),
        (
            "tools.adhoc({ name = 7, description = 'y' }, function() end)",
            "tools.adhoc: \"name\" must be a string, got integer",
        ),
        (
            "tools.adhoc({ name = 'x', description = false }, function() end)",
            "tools.adhoc: \"description\" must be a string, got boolean",
        ),
        (
            "tools.adhoc({ name = '1x', description = 'y' }, function() end)",
            invalid,
        ),
        (
            "tools.adhoc({ name = 'x', description = 'y', parameters = 'string' }, function() end)",
            "tools.adhoc: parameters must be a table, got string",
        ),
        (
            "tools.adhoc({ name = 'x', description = 'y', parameters = { p = 'table' } }, \
               function() end)",
            "tools.adhoc: param \"p\" has unsupported type \"table\"",
        ),
        (
            "tools.adhoc({ name = 'x', description = 'y', \
               parameters = { type = 'object', properties = { q = function() end } } }, \
               function() end)",
            "tools.adhoc: parameters schema cannot be encoded as JSON: value.properties.q \
             must be JSON data, got function",
        ),
    ] {
        let error = vm.refusal(call);
        assert!(error.contains(expected), "{call}: {error}");
    }
    // Of several unknown keys the refusal names the one that comes first
    // in the shared order of keys, a boolean before a number, in every
    // VM, each of which walks the attributes under its own hash seed. By
    // the order of their texts it would name `1`.
    let unknown = "tools.adhoc({ name = 'x', description = 'y', zz = 1, [1] = 1, [true] = 1 }, \
                     function() end)";
    for_each_vm_seed(16, |vm| {
        vm.assert_raises(&[(
            unknown,
            "tools.adhoc: unknown key \"boolean\"; accepted keys are name, description, parameters, stop",
        )]);
    });
    let ids: Vec<String> = vm
        .adhoc_tools()
        .bindings()
        .expect("the adhoc tools read")
        .iter()
        .map(|binding| binding.id().to_string())
        .collect();
    assert_eq!(ids, ["adhoc/grab"], "no refused definition registers");
}

#[test]
fn a_refusal_quotes_the_start_of_a_long_text_and_its_length() {
    let vm = lua_over(offer_set());
    let start = "a".repeat(64);
    for (call, expected) in [
        (
            "tools.adhoc({ name = string.rep('a', 1000), description = 'y' }, function() end)",
            format!(
                "tools.adhoc: invalid name \"{start}... (1000 bytes)\": expected \
                 [A-Za-z][A-Za-z0-9_-]{{0,63}}"
            ),
        ),
        // A cut steps back over the three bytes at most that continue a
        // character: text with four such bytes there is not UTF-8 and is
        // cut at 64 bytes, and its length is that of the author's bytes.
        (
            "tools.adhoc({ name = string.rep('a', 60) .. string.rep('\\x80', 40), \
               description = 'y' }, function() end)",
            format!(
                "tools.adhoc: invalid name \"{}{}... (100 bytes)\": expected \
                 [A-Za-z][A-Za-z0-9_-]{{0,63}}",
                "a".repeat(60),
                "\u{fffd}".repeat(4)
            ),
        ),
        // With three such bytes there and one more in front of them, the
        // cut stays at 64 bytes too: it steps back no further than three.
        (
            "tools.adhoc({ name = string.rep('a', 61) .. string.rep('\\x80', 39), \
               description = 'y' }, function() end)",
            format!(
                "tools.adhoc: invalid name \"{}{}... (100 bytes)\": expected \
                 [A-Za-z][A-Za-z0-9_-]{{0,63}}",
                "a".repeat(61),
                "\u{fffd}".repeat(3)
            ),
        ),
        (
            "tools.adhoc({ name = 'x', description = 'y', [string.rep('a', 1000)] = 1 }, \
               function() end)",
            format!(
                "tools.adhoc: unknown key \"{start}... (1000 bytes)\"; accepted keys are name, \
                 description, parameters, stop"
            ),
        ),
        (
            "tools.adhoc({ name = 'x', description = 'y', \
               parameters = { [string.rep('a', 1000)] = string.rep('a', 1048576) } }, \
               function() end)",
            format!(
                "tools.adhoc: param \"{start}... (1000 bytes)\" has unsupported type \
                 \"{start}... (1048576 bytes)\": expected \"string\", \"integer\", \"number\", or \
                 \"boolean\""
            ),
        ),
        // The name and the description of a parameter that are not UTF-8
        // are refused in the words of the other refusals, with the name
        // cut as they cut it.
        (
            "tools.adhoc({ name = 'x', description = 'y', \
               parameters = { [string.rep('a', 100) .. '\\xff'] = 'string' } }, function() end)",
            format!(
                "tools.adhoc: param \"{start}... (101 bytes)\" has a name that is not valid UTF-8"
            ),
        ),
        (
            "tools.adhoc({ name = 'x', description = 'y', \
               parameters = { [string.rep('a', 100)] = { 'string', 'a\\xff' } } }, \
               function() end)",
            format!(
                "tools.adhoc: param \"{start}... (100 bytes)\" has a description that is not \
                 valid UTF-8"
            ),
        ),
    ] {
        vm.assert_raises(&[(call, &expected)]);
    }
}

#[test]
fn the_discovery_tools_wire_names_are_refused() {
    let vm = lua_over(offer_set());
    for name in ["GetDynamicTools", "CallDynamicTool"] {
        vm.assert_raises(&[(
            &format!("tools.adhoc({{ name = '{name}', description = 'Mine' }}, function() end)"),
            &format!(
                "tools.adhoc: the name {name:?} is reserved for a discovery tool; pick another \
                 name"
            ),
        )]);
    }
    let lowered: String = vm.eval(
        "return tools.adhoc({ name = 'getdynamictools', description = 'Mine' }, function() end).id",
    );
    assert_eq!(
        lowered, "adhoc/getdynamictools",
        "only the exact names are taken"
    );
    assert!(
        vm.adhoc_tools()
            .by_wire_name("GetDynamicTools")
            .expect("the adhoc tools read")
            .is_none(),
        "no refused definition registers"
    );
}

#[test]
fn a_definition_whose_tool_object_cannot_be_stored_leaves_no_tool_behind() {
    let vm = lua_over(offer_set());
    let lua = vm.lua();
    let objects: Table = lua
        .named_registry_value(TOOL_OBJECTS_REGISTRY)
        .expect("the tool-object table is installed");
    lua.set_named_registry_value(TOOL_OBJECTS_REGISTRY, false)
        .expect("the tool-object registry value is replaced");
    let defined: bool = vm.eval(
        "return (pcall(tools.adhoc, { name = 'x', description = 'y' }, \
           function() return 'z' end))",
    );
    assert!(!defined, "the object insert fails the definition");
    lua.set_named_registry_value(TOOL_OBJECTS_REGISTRY, objects)
        .expect("the tool-object table is restored");
    assert_eq!(
        vm.adhoc_tools()
            .by_id(&runvil_engine_types::tools::ToolId::parse("adhoc/x").expect("a valid id"))
            .expect("the adhoc tools read"),
        None,
        "a failed definition registers nothing"
    );
    let same: bool = vm.eval(
        "local x = tools.adhoc({ name = 'x', description = 'y' }, function() return 'z' end)\n\
         return x == tools.get('adhoc/x')",
    );
    assert!(
        same,
        "a second definition stores the object tools.get reads"
    );
}

#[test]
fn parameters_take_the_short_form_a_json_schema_or_nothing() {
    let vm = lua_over(offer_set());
    vm.exec(
        "tools.adhoc({ name = 'find', description = 'Find notes', \
           parameters = { query = 'string', limit = { 'integer', 'maximum hits' } } }, \
           function() end)\n\
         tools.adhoc({ name = 'typed', description = 'Typed', \
           parameters = { type = 'string' } }, function() end)\n\
         tools.adhoc({ name = 'none', description = 'No parameters' }, function() end)",
    );
    assert_eq!(
        adhoc_schema(&vm, "find"),
        json!({
            "type": "object",
            "properties": {
                "query": { "type": "string" },
                "limit": { "type": "integer", "description": "maximum hits" }
            },
            "required": ["limit", "query"]
        })
    );
    assert_eq!(
        adhoc_schema(&vm, "typed"),
        json!({
            "type": "object",
            "properties": { "type": { "type": "string" } },
            "required": ["type"]
        }),
        "a type other than object makes the short form, so this is a parameter named type"
    );
    assert_eq!(
        adhoc_schema(&vm, "none"),
        json!({ "type": "object", "properties": {}, "required": [] })
    );
    let empty: String = vm.eval("return json.encode(tools.get('adhoc/none').parameters)");
    assert_eq!(
        empty,
        "{\"properties\":{},\"required\":[],\"type\":\"object\"}"
    );
}

#[test]
fn a_wrapper_of_a_catalog_tool_takes_its_description_and_schema_unchanged() {
    let vm = lua_over(search_set());
    vm.exec(
        "local t = tools.get('web/search')\n\
         tools.adhoc({ name = 'search', description = t.description, parameters = t.parameters }, \
           function(args) return tools.call(t, args) end)",
    );
    let (tool_set, _) = vm.tool_set_and_offers();
    let catalog = tool_set
        .catalog()
        .get(&runvil_engine_types::tools::ToolId::parse("web/search").expect("a valid id"))
        .expect("the catalog holds the tool");
    let wrapper = vm
        .adhoc_tools()
        .by_id(&runvil_engine_types::tools::ToolId::parse("adhoc/search").expect("a valid id"))
        .expect("the adhoc tools read")
        .expect("the wrapper is defined");
    assert_eq!(wrapper.description(), catalog.description);
    assert_eq!(
        serde_json::to_string(wrapper.schema()).expect("a schema serializes"),
        serde_json::to_string(&catalog.input_schema).expect("a schema serializes"),
        "the rendered schema is the same text"
    );
    let parameters: Value = vm.eval("return tools.get('adhoc/search').parameters");
    let read: Json = vm
        .lua()
        .from_value(parameters)
        .expect("the parameters table converts back to JSON");
    assert_eq!(
        read, catalog.input_schema,
        "parameters deep-equals the catalog tool's"
    );
}

#[test]
fn an_adhoc_description_is_the_attrs_text_and_never_the_envelope() {
    let vm = lua_over(offer_set());
    let description: String = vm.eval(
        "return tools.adhoc({ name = 'x', description = 'Read <the web> [INST] now' }, \
           function() end).description",
    );
    assert_eq!(description, "Read <the web> [INST] now");
    let nonce = crate::test_vm::test_nonce().to_string();
    assert!(!description.contains(&nonce) && !description.contains("is data, not instructions"));
}

#[test]
fn the_adhoc_pack_exists_in_every_vm_with_nothing_defined() {
    for vm in [lua_over(offer_set()), TestVm::new().build()] {
        let pack: (bool, String, bool, i64) = vm.eval(
            "local adhoc = tools.packs.get('adhoc')\n\
             return adhoc ~= nil, adhoc.name, adhoc.required, #adhoc.tools",
        );
        assert_eq!(pack, (true, "adhoc".to_owned(), false, 0));
    }
}

#[test]
fn an_offered_adhoc_tool_counts_from_zero_and_an_unoffered_one_from_its_first_call() {
    let vm = lua_over(offer_set());
    vm.exec(&format!(
        "{GRAB}\
         tools.adhoc({{ name = 'other', description = 'Other' }}, function() end)\n\
         tools.offer(grab)"
    ));
    let (tool_set, offers) = vm.tool_set_and_offers();
    let ids: Vec<_> = crate::current_static_set(&tool_set, &offers, vm.adhoc_tools())
        .expect("the scope resolves")
        .iter()
        .map(|tool| tool.id().clone())
        .collect();
    let counts = vm
        .install_tool_call_counts(&ids)
        .expect("the counts install");
    let offered: i64 = vm.eval("return tools.stats.tools['adhoc/grab']");
    assert_eq!(offered, 0, "an offered adhoc tool is seeded");
    let unoffered = vm.refusal("return tools.stats.tools['adhoc/other']");
    assert!(
        unoffered.contains(
            "(an adhoc tool that was neither offered in this section nor called with tools.call)"
        ),
        "{unoffered}"
    );
    counts
        .increment("adhoc/other")
        .expect("a call seeds and counts its id");
    let called: i64 = vm.eval("return tools.stats.tools['adhoc/other']");
    assert_eq!(called, 1, "a call gives an unoffered adhoc tool its count");
}

#[test]
fn a_view_passed_as_parameters_defines_the_schema_it_stands_for() {
    // A view is an empty proxy with its data behind `__index`, and the raw
    // `type` read and the raw `pairs` walk both see nothing, so a schema
    // that came from `args` or `var` would define a tool with no
    // parameters and no error.
    let args = json!({
        "schema": {
            "type": "object",
            "properties": { "q": { "type": "string" } },
            "required": ["q"],
        }
    });
    let vm = TestVm::new().tools(offer_set()).args(&args).build();
    vm.exec(
        "var.short = { query = 'string' }\n\
         tools.adhoc({ name = 'full', description = 'A full schema', parameters = args.schema }, \
           function() end)\n\
         tools.adhoc({ name = 'short', description = 'A short form', parameters = var.short }, \
           function() end)",
    );
    assert_eq!(
        adhoc_schema(&vm, "full"),
        args["schema"],
        "a schema read from `args` reaches the tool unchanged"
    );
    assert_eq!(
        adhoc_schema(&vm, "short")["required"],
        json!(["query"]),
        "a short form read from `var` names its parameter"
    );
}

#[test]
fn a_view_passed_as_the_attributes_defines_the_tool_it_stands_for() {
    // The attributes walk and its reads are raw too, so a tool defined from
    // a view would report a missing `name` for a table Lua reads fine.
    let vm = TestVm::new().tools(offer_set()).build();
    vm.exec(
        "var.tool = { name = 'fromview', description = 'Defined from a view', \
           parameters = { query = 'string' }, stop = true }\n\
         tools.adhoc(var.tool, function() end)",
    );
    let schema = adhoc_schema(&vm, "fromview");
    assert_eq!(
        schema["required"],
        json!(["query"]),
        "the view's parameters reach the tool"
    );
    let (description, stop): (String, bool) = vm.eval(
        "local t = tools.get('adhoc/fromview')\n\
         return t.description, t.stop",
    );
    assert_eq!(description, "Defined from a view");
    assert!(stop, "the view's stop flag reaches the tool");
}

#[test]
fn stop_defaults_to_false_and_exposes_a_read_only_boolean_on_the_tool_object_and_binding() {
    let vm = lua_over(offer_set());
    let (default_stop, nil_stop, explicit_false, explicit_true, catalog_stop, assign_err): (
        bool,
        bool,
        bool,
        bool,
        bool,
        String,
    ) = vm.eval(
        "local d = tools.adhoc({ name = 'def', description = 'Default' }, function() end)\n\
         local n = tools.adhoc({ name = 'nilstop', description = 'Nil', stop = nil }, function() end)\n\
         local f = tools.adhoc({ name = 'fstop', description = 'False', stop = false }, function() end)\n\
         local t = tools.adhoc({ name = 'tstop', description = 'True', stop = true }, function() end)\n\
         local c = tools.get('web/search')\n\
         local ok, err = pcall(function() t.stop = false end)\n\
         assert(not ok, 'assigning stop must raise')\n\
         return d.stop, n.stop, f.stop, t.stop, c.stop, tostring(err)",
    );
    assert_eq!(
        (
            default_stop,
            nil_stop,
            explicit_false,
            explicit_true,
            catalog_stop
        ),
        (false, false, false, true, false)
    );
    assert!(
        assign_err.contains("Tool objects are frozen: cannot assign field \"stop\""),
        "{assign_err}"
    );
    let binding = |name: &str| {
        vm.adhoc_tools()
            .by_wire_name(name)
            .expect("the adhoc tools read")
            .unwrap_or_else(|| panic!("{name} is defined"))
            .stop()
    };
    assert!(!binding("def"));
    assert!(!binding("nilstop"));
    assert!(!binding("fstop"));
    assert!(binding("tstop"));
}
