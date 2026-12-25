//! Runtime and `models.loop` behavior tests for Engine-side JSON Schema
//! argument validation on `tools.adhoc` and the per-tool consecutive
//! invalid-argument retry cap (default 3 retries) across adhoc and catalog
//! tools.

use runvil_engine_types::error::ErrorCode;
use runvil_engine_types::event::Event;
use runvil_prompt::test_support::one_section;

use super::super::fixtures::{echo_tool, failing_tool};
use super::super::models_loop::loop_scenario;
use super::super::tool_call_arm::tool_result_lines;
use super::super::*;

#[test]
fn invalid_adhoc_args_from_model_skip_handler_and_return_trusted_correction_then_succeed() {
    let scripted = ScriptedChat::new(vec![
        calls(&[("c1", "grab", r#"{"count":"nope"}"#)]),
        calls(&[("c2", "grab", r#"{"text":"hi","count":3.0}"#)]),
        text("recovered"),
    ]);
    let source = one_section(
        "local invocations = 0
         tools.offer(tools.adhoc({
           name = 'grab',
           description = 'Grab text',
           parameters = { text = 'string', count = 'integer' }
         }, function(args)
           invocations = invocations + 1
           return args.text .. ':' .. tostring(math.tointeger(args.count) or args.count)
         end))
         messages:user('call grab')
         models.loop()
         return invocations .. '|' .. tools.stats.tools['adhoc/grab'] .. '|' .. messages[#messages].content",
    );
    let trace = loop_scenario(source).chat(&scripted).run();
    assert_eq!(trace.text(), "1|2|recovered");

    let second_request_tools = scripted.requests()[1].tool_contents();
    assert_eq!(
        second_request_tools,
        vec![
            "Invalid arguments for 'grab': field 'text': required; \
             field 'count': expected integer, got string. \
             Fix the arguments and call the tool again."
                .to_owned()
        ]
    );
    assert!(
        trace
            .loop_details()
            .contains(&detail::TOOL_CALL_FAILED.to_string()),
        "validation failure emits TOOL_CALL_FAILED: {:?}",
        trace.loop_details()
    );
    assert_eq!(
        tool_result_lines(&trace),
        vec![
            "Only: tool_result id=c1 alias=grab trust=Trusted content=Invalid arguments for 'grab': \
             field 'text': required; field 'count': expected integer, got string. \
             Fix the arguments and call the tool again."
                .to_owned(),
            "Only: tool_result id=c2 alias=grab trust=Trusted content=hi:3".to_owned(),
        ]
    );
}

#[test]
fn invalid_adhoc_args_via_call_dynamic_tool_return_correction_and_recover() {
    let scripted = ScriptedChat::new(vec![
        calls(&[(
            "c1",
            "CallDynamicTool",
            r#"{"toolName":"grab","arguments":{"value":99}}"#,
        )]),
        calls(&[(
            "c2",
            "CallDynamicTool",
            r#"{"toolName":"grab","arguments":{"value":"ok"}}"#,
        )]),
        text("done"),
    ]);
    let source = one_section(
        "local runs = 0
         tools.offer_dynamic(tools.adhoc({
           name = 'grab',
           description = 'Grab a value',
           parameters = { value = 'string' }
         }, function(args)
           runs = runs + 1
           return 'grabbed ' .. args.value
         end))
         messages:user('call dynamic adhoc')
         models.loop()
         return runs .. '|' .. tools.stats.tools['adhoc/grab'] .. '|' .. messages[#messages].content",
    );
    let trace = loop_scenario(source).chat(&scripted).run();
    assert_eq!(trace.text(), "1|2|done");
    assert_eq!(
        scripted.requests()[1].tool_contents(),
        vec![
            "Invalid arguments for 'grab': field 'value': expected string, got number. \
             Fix the arguments and call the tool again."
                .to_owned()
        ]
    );
    let results: Vec<(String, String, bool)> = trace
        .events()
        .iter()
        .filter_map(|event| match event {
            Event::ToolResult {
                tool_call_id,
                alias,
                trusted,
                ..
            } => Some((tool_call_id.clone(), alias.clone(), *trusted)),
            _ => None,
        })
        .collect();
    assert_eq!(
        results,
        vec![
            ("c1".to_owned(), "grab".to_owned(), true),
            ("c2".to_owned(), "grab".to_owned(), true),
        ]
    );
}

#[test]
fn parallel_batch_runs_valid_sibling_alongside_invalid_adhoc_call() {
    let scripted = ScriptedChat::new(vec![
        calls(&[
            ("c1", "echo", r#"{"value":"good"}"#),
            ("c2", "grab", "{}"),
            ("c3", "echo", r#"{"value":"also-good"}"#),
        ]),
        calls(&[("c4", "grab", r#"{"value":"fixed"}"#)]),
        text("all set"),
    ]);
    let source = one_section(
        "local ran = 0
         tools.offer('tools/echo')
         tools.offer(tools.adhoc({
           name = 'grab',
           description = 'Grab a value',
           parameters = { value = 'string' }
         }, function(args)
           ran = ran + 1
           return 'grabbed ' .. args.value
         end))
         messages:user('run batch')
         models.loop()
         return ran .. '|' .. messages[#messages].content",
    );
    let trace = loop_scenario(source)
        .offer("echo", echo_tool())
        .chat(&scripted)
        .run();
    assert_eq!(trace.text(), "1|all set");
    assert_eq!(
        scripted.requests()[1].tool_contents(),
        vec![
            "echoed: good".to_owned(),
            "Invalid arguments for 'grab': field 'value': required. \
             Fix the arguments and call the tool again."
                .to_owned(),
            "echoed: also-good".to_owned(),
        ]
    );
}

#[test]
fn multiple_invalid_calls_to_same_adhoc_tool_in_one_turn_deduplicate_to_one_retry() {
    let scripted = ScriptedChat::new(vec![
        calls(&[
            ("c1", "grab", "{}"),
            ("c2", "grab", r#"{"value":1}"#),
            ("c3", "grab", r#"{"value":2}"#),
            ("c4", "grab", r#"{"value":3}"#),
        ]),
        calls(&[("c5", "grab", r#"{"value":"ok"}"#)]),
        text("recovered"),
    ]);
    let source = one_section(
        "local ran = 0
         tools.offer(tools.adhoc({
           name = 'grab',
           description = 'Grab a value',
           parameters = { value = 'string' }
         }, function(args)
           ran = ran + 1
           return 'grabbed ' .. args.value
         end))
         messages:user('try many bad calls at once')
         models.loop()
         return ran .. '|' .. messages[#messages].content",
    );
    let trace = loop_scenario(source).chat(&scripted).run();
    assert_eq!(trace.text(), "1|recovered");
    assert_eq!(scripted.requests()[1].tool_contents().len(), 4);
}

#[test]
fn per_tool_consecutive_counter_resets_after_valid_turn_and_does_not_reset_on_mixed_turn() {
    let scripted = ScriptedChat::new(vec![
        calls(&[("c1", "grab", "{}")]),
        calls(&[("c2", "grab", "{}")]),
        // Turn 3: valid only -> resets counter to 0 at turn boundary.
        calls(&[("c3", "grab", r#"{"value":"ok"}"#)]),
        // Turns 4, 5, 6: three consecutive invalid turns (including a mixed
        // valid+invalid turn that still counts as invalid for the tool).
        calls(&[("c4", "grab", "{}")]),
        calls(&[("c5", "grab", r#"{"value":"good"}"#), ("c6", "grab", "{}")]),
        calls(&[("c7", "grab", "{}")]),
        // Turn 7: valid again -> succeeds without hitting the 4th consecutive cap!
        calls(&[("c8", "grab", r#"{"value":"done"}"#)]),
        text("finished"),
    ]);
    let source = one_section(
        "local ran = 0
         tools.offer(tools.adhoc({
           name = 'grab',
           description = 'Grab a value',
           parameters = { value = 'string' }
         }, function(args)
           ran = ran + 1
           return 'grabbed ' .. args.value
         end))
         messages:user('exercise reset')
         models.loop()
         return ran .. '|' .. messages[#messages].content",
    );
    let trace = loop_scenario(source).chat(&scripted).run();
    assert_eq!(trace.text(), "3|finished");

    // Verify mixed valid+invalid DOES increment rather than reset:
    // Turn 1 bad (1), Turn 2 bad (2), Turn 3 mixed valid+bad (3), Turn 4 bad (4 -> abort).
    let mixed_model = ScriptedChat::new(vec![
        calls(&[("m1", "grab", "{}")]),
        calls(&[("m2", "grab", "{}")]),
        calls(&[("m3", "grab", r#"{"value":"ok"}"#), ("m4", "grab", "{}")]),
        calls(&[("m5", "grab", r#"{"value":42}"#)]),
    ]);
    let mixed_source = one_section(
        "tools.offer(tools.adhoc({
           name = 'grab',
           description = 'Grab a value',
           parameters = { value = 'string' }
         }, function(args) return args.value end))
         messages:user('mixed turn does not reset')
         local ok, err = pcall(models.loop)
         return tostring(ok) .. '|' .. err.kind .. '|' .. err.code .. '|' .. #messages",
    );
    let mixed_trace = loop_scenario(mixed_source).chat(&mixed_model).run();
    // 1 user + 3 committed rounds (1+1, 1+1, 1+2 = 7 messages) => 8 messages total.
    assert_eq!(mixed_trace.text(), "false|tool|tool_invalid_arguments|8");
}

#[test]
fn four_consecutive_invalid_adhoc_turns_abort_loop_uncommitted_with_tool_invalid_arguments() {
    let scripted = ScriptedChat::new(vec![
        calls(&[("c1", "grab", "{}")]),
        calls(&[("c2", "grab", r#"{"value":1}"#)]),
        calls(&[("c3", "grab", r#"{"value":true}"#)]),
        calls(&[("c4", "grab", r#"{"value":999}"#)]),
    ]);
    let source = one_section(
        "local ran = 0
         tools.offer(tools.adhoc({
           name = 'grab',
           description = 'Grab a value',
           parameters = { value = 'string' }
         }, function(args)
           ran = ran + 1
           return args.value
         end))
         messages:user('keep failing')
         local ok, err = pcall(models.loop)
         assert(not ok, '4th consecutive invalid turn must raise')
         return ran .. '|' .. err.kind .. '|' .. err.code .. '|' .. #messages .. '|' .. tostring(err)",
    );
    let trace = loop_scenario(source).chat(&scripted).run();
    let out = trace.text();
    // 1 user + 3 committed rounds (2 records each) = 7 records; turn 4 stays uncommitted.
    assert!(
        out.starts_with("0|tool|tool_invalid_arguments|7|"),
        "expected uncommitted round 4 and tool_invalid_arguments, got: {out}"
    );
    assert!(
        out.contains("grab")
            && out.contains("3 consecutive retries")
            && out.contains("field 'value': expected string, got number"),
        "error message must name tool, retry limit, and latest error: {out}"
    );
    assert_eq!(scripted.call_count(), 4);
}

#[test]
fn four_consecutive_invalid_catalog_tool_turns_abort_loop_with_tool_invalid_arguments() {
    // `echo_tool()` returns ErrorCode::ToolInvalidArguments when `value` is missing/non-string.
    let scripted = ScriptedChat::new(vec![
        calls(&[("c1", "echo", "{}")]),
        calls(&[("c2", "echo", r#"{"value":1}"#)]),
        calls(&[("c3", "echo", r#"{"value":2}"#)]),
        calls(&[("c4", "echo", r#"{"value":3}"#)]),
    ]);
    let source = one_section(
        "tools.offer('tools/echo')
         messages:user('bad catalog args')
         local ok, err = pcall(models.loop)
         assert(not ok, '4th consecutive catalog invalid args must raise')
         return err.kind .. '|' .. err.code .. '|' .. #messages .. '|' .. tostring(err)",
    );
    let trace = loop_scenario(source)
        .offer("echo", echo_tool())
        .chat(&scripted)
        .run();
    let out = trace.text();
    assert!(
        out.starts_with("tool|tool_invalid_arguments|7|"),
        "expected uncommitted round 4 and tool_invalid_arguments, got: {out}"
    );
    assert!(
        out.contains("echo")
            && out.contains("3 consecutive retries")
            && out.contains("fixture tool requires a string `value` argument"),
        "error message must name tool, retry limit, and latest error: {out}"
    );
    assert_eq!(scripted.call_count(), 4);
}

#[test]
fn non_invalid_arg_catalog_errors_do_not_trigger_invalid_arg_retry_cap() {
    // `failing_tool()` returns ToolBackend, not ToolInvalidArguments, so 5
    // consecutive rounds still run normally until text reply.
    let scripted = ScriptedChat::new(vec![
        calls(&[("c1", "fail", "{}")]),
        calls(&[("c2", "fail", "{}")]),
        calls(&[("c3", "fail", "{}")]),
        calls(&[("c4", "fail", "{}")]),
        calls(&[("c5", "fail", "{}")]),
        text("still running"),
    ]);
    let source = one_section(
        "tools.offer('tools/failing')
         messages:user('backend failures')
         models.loop()
         return messages[#messages].content",
    );
    let trace = loop_scenario(source)
        .offer("fail", failing_tool())
        .chat(&scripted)
        .run();
    assert_eq!(trace.text(), "still running");
    assert_eq!(scripted.call_count(), 6);
}

#[test]
fn script_call_to_adhoc_tool_with_invalid_args_raises_immediately_without_running_handler() {
    let source = one_section(
        "local ran = 0
         local grab = tools.adhoc({
           name = 'grab',
           description = 'Grab a value',
           parameters = {
             type = 'object',
             properties = { value = { type = 'string' } },
             required = { 'value' },
             additionalProperties = false
           }
         }, function(args)
           ran = ran + 1
           return args.value
         end)
         local ok1, err1 = pcall(tools.call, 'adhoc/grab', { extra = 1 })
         local ok2, err2 = pcall(tools.call, grab, { value = 42 })
         assert(not ok1 and not ok2, 'both invalid script calls must raise')
         return ran .. '|' .. tools.stats.tools['adhoc/grab'] .. '|'
           .. err1.kind .. ':' .. err1.code .. '|'
           .. err2.kind .. ':' .. err2.code .. '|'
           .. tostring(err1)",
    );
    let trace = loop_scenario(source).run();
    let out = trace.text();
    assert!(
        out.starts_with("0|2|tool:tool_invalid_arguments|tool:tool_invalid_arguments|"),
        "expected immediate tool_invalid_arguments without running handler, got: {out}"
    );
    assert!(
        out.contains("field 'value': required")
            && out.contains("field 'extra': additional property is not allowed"),
        "error message must describe both validation errors: {out}"
    );
    assert!(
        trace
            .loop_details()
            .contains(&detail::TOOL_CALL_FAILED.to_string()),
        "failed script call must emit TOOL_CALL_FAILED"
    );
    assert!(
        trace.tool_results().is_empty(),
        "failed script call reports no ToolResult: {:?}",
        trace.tool_results()
    );
}

#[test]
fn uncaught_invalid_arg_exhaustion_ends_run_with_tool_invalid_arguments_code() {
    let scripted = ScriptedChat::new(vec![
        calls(&[("c1", "grab", "{}")]),
        calls(&[("c2", "grab", "{}")]),
        calls(&[("c3", "grab", "{}")]),
        calls(&[("c4", "grab", "{}")]),
    ]);
    let source = one_section(
        "tools.offer(tools.adhoc({
           name = 'grab',
           description = 'Grab a value',
           parameters = { value = 'string' }
         }, function(args) return args.value end))
         messages:user('fail forever')
         models.loop()
         return 'unreachable'",
    );
    let trace = loop_scenario(source).chat(&scripted).run();
    let error = trace.error();
    assert_eq!(error.code, ErrorCode::ToolInvalidArguments, "{error:?}");
}

#[test]
fn genuine_lua_runtime_error_inside_valid_adhoc_handler_still_aborts_immediately() {
    let scripted = ScriptedChat::new(vec![calls(&[("c1", "grab", r#"{"value":"valid"}"#)])]);
    let source = one_section(
        "tools.offer(tools.adhoc({
           name = 'grab',
           description = 'Grab a value',
           parameters = { value = 'string' }
         }, function(args)
           error('boom inside handler')
         end))
         messages:user('trigger handler error')
         local ok, err = pcall(models.loop)
         assert(not ok, 'handler error must abort loop immediately')
         return tostring(err) .. '|' .. #messages",
    );
    let trace = loop_scenario(source).chat(&scripted).run();
    assert!(
        trace.text().contains("boom inside handler") && trace.text().ends_with("|1"),
        "expected immediate abort with uncommitted round, got: {}",
        trace.text()
    );
    assert_eq!(scripted.call_count(), 1);
}

#[test]
fn distinct_tools_and_separate_loop_calls_maintain_independent_retry_counters() {
    let scripted = ScriptedChat::new(vec![
        // Loop 1: 3 invalid turns for tool A and 3 invalid turns for tool B -> both survive!
        calls(&[("a1", "tool_a", "{}"), ("b1", "tool_b", "{}")]),
        calls(&[("a2", "tool_a", "{}"), ("b2", "tool_b", "{}")]),
        calls(&[("a3", "tool_a", "{}"), ("b3", "tool_b", "{}")]),
        text("loop 1 done"),
        // Loop 2 in the same section: fresh counter, so 1 invalid turn for tool A survives!
        calls(&[("a4", "tool_a", "{}")]),
        calls(&[("a5", "tool_a", r#"{"v":"ok"}"#)]),
        text("loop 2 done"),
    ]);
    let source = one_section(
        "tools.offer(tools.adhoc({ name = 'tool_a', description = 'A', parameters = { v = 'string' } }, function(a) return a.v end))
         tools.offer(tools.adhoc({ name = 'tool_b', description = 'B', parameters = { v = 'string' } }, function(a) return a.v end))
         messages:user('first loop')
         models.loop()
         messages:user('second loop')
         models.loop()
         return messages[#messages].content",
    );
    let trace = loop_scenario(source).chat(&scripted).run();
    assert_eq!(trace.text(), "loop 2 done");
    assert_eq!(scripted.call_count(), 7);
}

#[test]
fn dynamic_adhoc_tool_exhausts_after_four_consecutive_invalid_turns() {
    let scripted = ScriptedChat::new(vec![
        calls(&[("c1", "CallDynamicTool", r#"{"toolName":"grab"}"#)]),
        calls(&[("c2", "CallDynamicTool", r#"{"toolName":"grab"}"#)]),
        calls(&[("c3", "CallDynamicTool", r#"{"toolName":"grab"}"#)]),
        calls(&[("c4", "CallDynamicTool", r#"{"toolName":"grab"}"#)]),
    ]);
    let source = one_section(
        "tools.offer_dynamic(tools.adhoc({
           name = 'grab',
           description = 'Grab a value',
           parameters = { value = 'string' }
         }, function(args) return args.value end))
         messages:user('bad dynamic adhoc calls')
         local ok, err = pcall(models.loop)
         assert(not ok, '4th consecutive invalid dynamic adhoc call must raise')
         return err.kind .. '|' .. err.code .. '|' .. #messages",
    );
    let trace = loop_scenario(source).chat(&scripted).run();
    assert_eq!(trace.text(), "tool|tool_invalid_arguments|7");
}
