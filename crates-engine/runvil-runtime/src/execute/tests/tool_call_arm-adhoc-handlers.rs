//! Adhoc tools: a handler runs inside the calling block coroutine
//! with no leaf work of its own and reports its trusted result under
//! the model's call id or none.

use runvil_prompt::test_support::prompt;

use super::*;
use crate::execute::tests::fixtures::{echo_tool, failing_tool, untrusted_echo_tool};

const ADD_ADHOC_GRAB: &str = "tools.offer(tools.adhoc({ name = 'grab', description = 'Grab a \
     value', parameters = { value = 'string' } }, function(args) return 'got ' .. args.value \
     end))\n";

const RENDER: &str = "messages:user('go')\nmodels.loop()\n";

fn rendered_scenario(source: impl Into<String>) -> (Scenario, ScriptedChat) {
    let scripted = ScriptedChat::new(vec![text("rendered")]);
    (arm_scenario(source), scripted)
}

fn tool_call_effects(trace: &Trace) -> usize {
    trace
        .effects()
        .iter()
        .filter(|(effect, _)| matches!(effect, EffectRecord::ToolCall { .. }))
        .count()
}

#[test]
fn an_adhoc_tool_call_issues_no_leaf_work() {
    let source = one_section(&format!(
        "{ADD_ADHOC_GRAB}\
         local out = tools.call('adhoc/grab', {{ value = 'hi' }})\n\
         return out .. '|' .. tostring(tools.stats.tools['adhoc/grab'])"
    ));
    let trace = arm_scenario(source).run();
    assert_eq!(trace.text(), "got hi|1");
    assert_eq!(trace.effects().len(), 0);
    assert!(
        trace
            .loop_details()
            .contains(&detail::TOOL_CALL_SUCCEEDED.to_string())
    );
    assert_eq!(
        tool_result_lines(&trace),
        vec!["Only: tool_result id= alias=grab trust=Trusted content=got hi".to_owned()]
    );
}

#[test]
fn a_script_calls_an_unoffered_adhoc_tool_by_id_or_object_before_and_after_the_render() {
    let (scenario, scripted) = rendered_scenario(one_section(&format!(
        "local grab = tools.adhoc({{ name = 'grab', description = 'Grab a value', \
           parameters = {{ value = 'string' }} }}, function(args) return 'got ' .. args.value end)\n\
         local before = tools.call(grab, {{ value = 'a' }})\n\
         {RENDER}\
         local after = tools.call('adhoc/grab', {{ value = 'b' }})\n\
         return before .. '|' .. after .. '|' .. tostring(tools.stats.tools['adhoc/grab'])"
    )));
    let trace = scenario.chat(&scripted).run();
    assert_eq!(trace.text(), "got a|got b|2");
    assert!(scripted.requests()[0].tools.is_empty());
}

#[test]
fn a_model_issued_adhoc_tool_call_reports_under_its_call_id() {
    let (scenario, scripted) = rendered_scenario(one_section(&format!(
        "{ADD_ADHOC_GRAB}{RENDER}\
         return tools.call_as_model('call_7', 'grab', {{ value = 'hi' }}, 1)"
    )));
    let trace = scenario.chat(&scripted).run();
    assert_eq!(trace.text(), "got hi");
    assert_eq!(tool_call_effects(&trace), 0);
    assert_eq!(
        tool_result_lines(&trace),
        vec!["Only: tool_result id=call_7 alias=grab trust=Trusted content=got hi".to_owned()]
    );
}

#[test]
fn a_script_called_adhoc_handler_uses_the_store() {
    let source = one_section(
        "tools.offer(tools.adhoc({ name = 'grab', description = 'Grab a value', parameters = { value = 'string' } }, function(args)
           store.write('grab.txt', 'kept ' .. args.value)
           return store.read('grab.txt')
         end))
         return tools.call('adhoc/grab', { value = 'hi' })",
    );
    let trace = arm_scenario(source).run();
    assert_eq!(trace.text(), "kept hi");
    assert_eq!(
        tool_result_lines(&trace),
        vec!["Only: tool_result id= alias=grab trust=Trusted content=kept hi".to_owned()]
    );
}

#[test]
fn a_script_caller_catches_the_handlers_own_error_and_jump_is_restored() {
    let only = "local raised = { kind = 'custom', message = 'handler exploded' }
                tools.offer(tools.adhoc({ name = 'grab', description = 'Grab a value' }, function() error(raised) end))
                local ok, err = pcall(tools.call, 'adhoc/grab', {})
                assert(not ok, 'the handler raise reaches the call site')
                assert(err == raised and err.kind == 'custom', 'the caller catches the handler table')
                jump('../Other')";
    let source = prompt("", &[("Only", only), ("Other", "return 'jumped'")]);
    let trace = arm_scenario(source).run();
    assert_eq!(trace.text(), "jumped");
    assert!(
        trace
            .loop_details()
            .contains(&detail::TOOL_CALL_FAILED.to_string())
    );
    assert!(trace.tool_results().is_empty());
}

#[test]
fn a_nested_adhoc_call_reports_both_results_innermost_first() {
    let (scenario, scripted) = rendered_scenario(one_section(&format!(
        "tools.offer(tools.adhoc({{ name = 'inner', description = 'Inner', parameters = {{ value = 'string' }} }}, function(args)
           return 'inner ' .. args.value
         end))
         tools.offer(tools.adhoc({{ name = 'outer', description = 'Outer', parameters = {{ value = 'string' }} }}, function(args)
           return 'outer ' .. tools.call('adhoc/inner', {{ value = args.value }})
         end))
         {RENDER}return tools.call_as_model('call_1', 'outer', {{ value = 'hi' }}, 1)",
    )));
    let trace = scenario.chat(&scripted).run();
    assert_eq!(trace.text(), "outer inner hi");
    assert_eq!(
        tool_result_lines(&trace),
        vec![
            "Only: tool_result id= alias=inner trust=Trusted content=inner hi".to_owned(),
            "Only: tool_result id=call_1 alias=outer trust=Trusted content=outer inner hi"
                .to_owned(),
        ]
    );
}

#[test]
fn a_handler_dispatches_a_bound_tool_as_one_leaf_request() {
    let source = one_section(
        "tools.offer('tools/echo')
         tools.offer(tools.adhoc({ name = 'grab', description = 'Grab a value', parameters = { value = 'string' } }, function(args)
           return tools.call('tools/echo', { value = args.value })
         end))
         local out = tools.call('adhoc/grab', { value = 'hi' })
         return out .. '|' .. tostring(tools.stats.tools['adhoc/grab']) .. '|' .. tostring(tools.stats.tools['tools/echo'])",
    );
    let trace = arm_scenario(source).offer("echo", echo_tool()).run();
    assert_eq!(trace.text(), "echoed: hi|1|1");
    assert_eq!(trace.effects().len(), 1);
}

#[test]
fn a_bound_failure_inside_a_model_issued_adhoc_call_raises_kind_tool_in_the_handler() {
    let (scenario, scripted) = rendered_scenario(one_section(&format!(
        "tools.offer('tools/failing')
         tools.offer(tools.adhoc({{ name = 'grab', description = 'Grab a value' }}, function()
           local ok, err = pcall(tools.call, 'tools/failing', {{}})
           assert(not ok, 'the bound failure raises inside the handler')
           return err.kind
         end))
         {RENDER}return tools.call_as_model('call_1', 'grab', {{}}, 1)",
    )));
    let trace = scenario.offer("fail", failing_tool()).chat(&scripted).run();
    assert_eq!(trace.text(), "tool");
    assert_eq!(
        tool_result_lines(&trace),
        vec!["Only: tool_result id=call_1 alias=grab trust=Trusted content=tool".to_owned()]
    );
}

#[test]
fn a_handlers_text_stays_trusted_and_a_bound_tools_wrapper_survives() {
    let source = one_section(
        "tools.offer('tools/untrusted_echo')
         tools.offer(tools.adhoc({ name = 'plain', description = 'Plain' }, function() return 'plain text' end))
         tools.offer(tools.adhoc({ name = 'grab', description = 'Grab a value', parameters = { value = 'string' } }, function(args)
           return tools.call('tools/untrusted_echo', { value = args.value })
         end))
         return tools.call('adhoc/plain', {}) .. '||' .. tools.call('adhoc/grab', { value = 'hi' })",
    );
    let trace = arm_scenario(source)
        .offer("echo", untrusted_echo_tool())
        .run();
    let (plain, wrapped) = trace
        .text()
        .split_once("||")
        .expect("the block joins both results");
    assert_eq!(plain, "plain text");
    assert!(
        wrapped.contains("<untrusted_input_")
            && wrapped.contains("</untrusted_input_")
            && wrapped.contains("echoed: hi"),
        "{wrapped}"
    );
    let lines = tool_result_lines(&trace);
    assert!(lines.contains(
        &"Only: tool_result id= alias=plain trust=Trusted content=plain text".to_owned()
    ));
    assert!(lines.iter().any(|line| {
        line.starts_with("Only: tool_result id= alias=grab trust=Trusted content=")
            && line.contains("<untrusted_input_")
    }));
}
