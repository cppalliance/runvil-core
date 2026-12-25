//! Tests for the scheduler's `tool_call` arm: the model-issued form
//! (`model: Some`), which always resumes with content and reports its
//! `ToolResult` under the model's call id; the script form (`model:
//! None`), which keeps the raise-at-call-site behavior; a malformed
//! model-issued yield, which fails the block on its call line; adhoc tools,
//! whose handlers run inside the calling block coroutine.

use runvil_engine_types::event::Event;
use runvil_lua::ToolBinding;
use runvil_prompt::test_support::one_section;

use super::fixtures::{echo_tool, failing_tool};
use super::models_loop::loop_scenario;
use super::*;
use crate::test_support::scenario::Trace;

/// A tool-call arm test's run of `source`: the loop models bound from its
/// start, nothing offered unless the test offers it, and the raw protocol
/// shims exposed so a section can yield a model-issued call.
fn arm_scenario(source: impl Into<String>) -> Scenario {
    loop_scenario(source).raw_shims()
}

/// Every [`Event::ToolResult`] in `trace` rendered as
/// `<section>: tool_result id=<id> alias=<alias> trust=<Trusted|Untrusted> content=<content>`.
pub(super) fn tool_result_lines(trace: &Trace) -> Vec<String> {
    trace
        .tool_results()
        .into_iter()
        .filter_map(|event| match event {
            Event::ToolResult {
                section,
                tool_call_id,
                alias,
                content,
                trusted,
                ..
            } => Some(format!(
                "{section}: tool_result id={tool_call_id} alias={alias} trust={} content={content}",
                if *trusted { "Trusted" } else { "Untrusted" }
            )),
            _ => None,
        })
        .collect()
}

#[test]
fn a_failing_bound_tool_with_a_call_id_resumes_with_untrusted_failure_text() {
    let scripted = ScriptedChat::new(vec![text("rendered")]);
    let source = one_section(
        "tools.offer('tools/failing')
         messages:user('go')
         models.loop()
         local out = tools.call_as_model('call_1', 'fail', {}, 1)
         assert(type(out) == 'string', 'a model-issued call always resumes with content')
         return out",
    );
    let trace = arm_scenario(source)
        .offer("fail", failing_tool())
        .chat(&scripted)
        .run();
    let out = trace.text();
    assert!(
        out.contains("<untrusted_input_") && out.contains("</untrusted_input_"),
        "the failure text is nonce-wrapped as untrusted, got: {out}"
    );
    assert!(
        out.contains("the tool's own backend failed"),
        "the wrapped text includes the tool's message, got: {out}"
    );
    assert!(
        trace
            .loop_details()
            .contains(&detail::TOOL_CALL_FAILED.to_string()),
        "the tool's failure is observed: {:?}",
        trace.loop_details()
    );
    let lines = tool_result_lines(&trace);
    assert!(
        lines
            .iter()
            .any(|line| line.starts_with("Only: tool_result id=call_1 alias=fail trust=Untrusted")),
        "ToolResult fires under the model's call id as untrusted: {lines:?}"
    );
}

#[test]
fn the_same_failing_tool_without_a_call_id_raises_kind_tool() {
    let source = one_section(
        "tools.offer('tools/failing')
         local ok, err = pcall(tools.call, 'tools/failing', {})
         assert(not ok, 'a script call raises the tool failure at the call site')
         return err.kind .. '|' .. tostring(err)",
    );
    let trace = arm_scenario(source).offer("fail", failing_tool()).run();
    let out = trace.text();
    assert!(
        out.starts_with("tool|"),
        "a script call's tool failure reads as kind `tool`, got: {out}"
    );
    assert!(
        out.contains("the tool's own backend failed"),
        "the raised message is the tool's own, got: {out}"
    );
    assert!(
        trace.tool_results().is_empty(),
        "a failed script call reports no ToolResult: {:?}",
        trace.tool_results()
    );
}

#[test]
fn a_bound_alias_with_no_implementation_in_the_test_driver_table_resumes_as_a_tool_error() {
    let source = one_section(
        "tools.offer('tools/echo')
         local ok, err = pcall(tools.call, 'tools/echo', { value = 'hi' })
         assert(not ok, 'an unresolvable identity raises at the call site')
         return err.kind .. '|' .. tostring(err)",
    );
    let binding = ToolBinding::for_test(
        "tools_echo",
        "echo capability",
        echo_tool().id(),
        &echo_tool().info(),
    );
    let trace = arm_scenario(source).offering(vec![binding]).run();
    let out = trace.text();
    assert!(
        out.starts_with("tool|"),
        "the missing implementation reads as kind `tool`, got: {out}"
    );
    assert!(
        out.contains("no implementation in the test driver's tool table"),
        "the raised message names the test driver's tool table, got: {out}"
    );
    assert!(
        trace.tool_results().is_empty(),
        "nothing was called, so no ToolResult is reported: {:?}",
        trace.tool_results()
    );
}

#[test]
fn a_malformed_yield_fails_the_block_on_the_line_that_yielded() {
    let source = one_section(
        "local ready = true
         return tools.call_as_model('call_1', 'tools/echo', {}, nil)",
    );
    let trace = arm_scenario(source).run();
    let error = trace.error();
    assert_eq!(error.code, ErrorCode::LuaRuntime, "{error:?}");
    assert!(error.message.contains("yield directly"), "{error:?}");
    assert_eq!(error.at, at_line(11), "{error:?}");
}

#[path = "tool_call_arm-adhoc-handlers.rs"]
mod adhoc_handlers;
