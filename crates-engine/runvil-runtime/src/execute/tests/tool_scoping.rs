//! Tests for model-visible tool scoping through `tools.offer`.

use std::collections::BTreeMap;

use runvil_engine_types::tools::ToolCatalog;
use runvil_lua::ToolSet;
use runvil_prompt::test_support::one_section;
use runvil_types::ToolDescriptor;

use super::fixtures::scoped_tool;
use super::models_loop::{LOOP_TO_TEXT, loop_scenario};
use super::*;
use crate::execute::scope::{
    SectionOffers, merge_tool_sets, offered_packs, validate_binding_schema,
};
use crate::test_support::scenario::TEST_SEED;

/// The schemas a section advertises after running its offer statements.
fn advertised(
    alias: &str,
    description: &str,
    tool: &FnTool,
    source: &str,
) -> Vec<Arc<ToolDescriptor>> {
    let info = tool
        .clone()
        .description(description)
        .wire_name(alias)
        .info();
    let tools = Arc::new(ToolSet::new(
        Vec::new(),
        BTreeMap::new(),
        ToolCatalog::new([info]).expect("one tool"),
    ));
    let vm = SectionVm::new_for_section(
        &GuardNonce::from_seed(&TEST_SEED),
        &tools,
        &Arc::new(ModelBindings::default()),
        &null_emitter(),
        "Only",
    )
    .expect("the section VM builds")
    .inject_test_values(&json!({}), &json!({}))
    .expect("values must inject");

    let offer = LuaProgram::compile(
        source,
        "prompt",
        "prologue",
        NonZeroU32::new(1).expect("compile source line is non-zero"),
    )
    .expect("the offer chunk must compile");
    vm.run_chunk(&offer, &null_emitter(), "Only")
        .expect("tools.offer must succeed");
    let offers = SectionOffers::read(&vm).expect("the section offers resolve");
    vm.teardown(&null_emitter(), "Only");
    let frozen =
        merge_tool_sets(&offers, offered_packs(&offers), tools.catalog()).expect("the sets merge");
    frozen
        .static_set
        .iter()
        .map(|binding| {
            validate_binding_schema(binding).expect("the schema validates");
            Arc::clone(binding.info())
        })
        .collect()
}

/// The catalog alone exposes no tools to the model.
#[test]
fn offered_tools_are_not_injected_without_an_offer() {
    let (tool, _) = scoped_tool("concrete", "Concrete description.");
    let effective = advertised("tools_concrete", "capability", &tool, "");
    assert!(
        effective.is_empty(),
        "an offering must not expose a tool without an explicit offer"
    );
}

#[test]
fn an_offered_tool_advertises_its_concrete_schema_under_its_wire_name_and_dispatches_by_id() {
    let scripted = ScriptedChat::new(vec![
        calls(&[("aliased_call", "tools_concrete", "{\"value\":\"payload\"}")]),
        text("aliased final"),
    ]);
    let (tool, called) = scoped_tool("concrete", "Concrete description.");
    let schemas = advertised(
        "tools_concrete",
        "Concrete description.",
        &tool,
        "tools.offer('tools/concrete')",
    );
    assert_eq!(schemas.len(), 1);
    assert_eq!(schemas[0].effective_wire_name(), "tools_concrete");
    assert_eq!(schemas[0].description(), "Concrete description.");

    let source = one_section(&format!("tools.offer('tools/concrete')\n{LOOP_TO_TEXT}"));
    let trace = loop_scenario(source)
        .offer("tools_concrete", tool)
        .chat(&scripted)
        .run();

    assert_eq!(trace.text(), "aliased final");
    assert_eq!(called.load(Ordering::SeqCst), 1);
    let bodies = scripted.requests();
    let function = &bodies[0].tools[0];
    assert_eq!(function.effective_wire_name(), "tools_concrete");
    assert_eq!(function.description(), "Concrete description.");
    assert_eq!(
        function.input_schema(),
        &json!({
            "type": "object",
            "properties": {"value": {"type": "string"}},
            "required": ["value"]
        })
    );
}

#[test]
fn a_section_offer_by_id_scopes_the_tool_and_dispatches_it() {
    let scripted = ScriptedChat::new(vec![
        calls(&[("aliased_call", "tools_section", "{\"value\":\"payload\"}")]),
        text("aliased final"),
    ]);
    let (tool, called) = scoped_tool("section", "Section concrete.");
    let schemas = advertised(
        "tools_section",
        "capability",
        &tool,
        "tools.offer('tools/section')",
    );
    assert_eq!(schemas.len(), 1);
    assert_eq!(schemas[0].effective_wire_name(), "tools_section");

    // The same `tools.offer` inside a section scopes the tool for the
    // loop's rounds: the round advertises it and dispatches the concrete
    // tool behind it.
    let source = one_section(&format!("tools.offer('tools/section')\n{LOOP_TO_TEXT}"));
    let trace = loop_scenario(source)
        .offer("tools_section", tool)
        .chat(&scripted)
        .run();

    assert_eq!(trace.text(), "aliased final");
    assert_eq!(called.load(Ordering::SeqCst), 1);
    assert_eq!(
        scripted.requests()[0].tools[0].effective_wire_name(),
        "tools_section"
    );
}
