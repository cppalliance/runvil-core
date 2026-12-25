//! Contract tests for `models.loop`'s rounds: the clean exit's call
//! count, the batch rule under a raising handler, a dropped model-issued
//! call, an adhoc tool's return and its cancellation, and the full trace a
//! run reports for the loop.

use runvil_engine_types::event::Event;
use runvil_prompt::test_support::{PromptSource, one_section};

use super::*;
use crate::execute::tests::fixtures::{echo_tool, failing_tool};
use crate::execute::tests::tool_call_arm::tool_result_lines;
use crate::test_support::scenario::{chat_answer, only_effect, pass_through, text_of};

#[test]
fn a_failing_bound_tool_counts_toward_the_clean_exit() {
    let scripted = ScriptedChat::new(vec![
        calls(&[("call_1", "fail", "{}")]),
        text_finish("", "stop"),
    ]);
    let source = one_section(
        "tools.offer('tools/failing')
         messages:user('try the tool')
         local result = models.loop()
         return tostring(result) .. '|' .. #messages .. '|' .. messages[3].role \
         .. '|' .. messages[4].role .. ':' .. messages[4].content",
    );
    let trace = loop_scenario(source)
        .offer("fail", failing_tool())
        .chat(&scripted)
        .run();
    let out = trace.text();
    assert_eq!(
        out, "nil|4|tool|assistant:",
        "the failing tool counts as tool work for the clean exit: {out}"
    );
    assert_eq!(
        trace.loop_details(),
        vec![
            detail::MODEL_TURN_COMPLETED.to_string(),
            detail::TOOL_CALL_FAILED.to_string(),
            detail::MODEL_TURN_COMPLETED.to_string(),
        ]
    );
}

#[test]
fn a_raising_adhoc_handler_in_a_batch_stops_later_calls_and_leaves_messages_uncommitted() {
    let scripted = ScriptedChat::new(vec![calls(&[
        ("c1", "grab", "{\"value\":\"a\"}"),
        ("c2", "grab", "{\"value\":\"b\"}"),
        ("c3", "grab", "{\"value\":\"c\"}"),
    ])]);
    let source = one_section(
        "local own = { kind = 'custom', reason = 'second failed' }
         local count = 0
         tools.offer(tools.adhoc({ name = 'grab', description = 'Local grab', parameters = { value = 'string' } }, function(args)
           count = count + 1
           if count == 2 then error(own) end
           return 'grabbed ' .. args.value
         end))
         messages:user('grab twice')
         local ok, err = pcall(models.loop)
         return tostring(ok) .. '|' .. tostring(err == own) .. '|' .. count \
         .. '|' .. #messages .. '|' .. messages[1].role",
    );
    let trace = loop_scenario(source).chat(&scripted).run();
    assert_eq!(trace.text(), "false|true|2|1|user");
    assert!(
        trace
            .loop_details()
            .contains(&detail::TOOL_CALL_FAILED.to_string())
    );
    assert_eq!(
        tool_result_lines(&trace),
        vec!["Only: tool_result id=c1 alias=grab trust=Trusted content=grabbed a".to_owned()]
    );
    assert_eq!(scripted.call_count(), 1, "no round follows the raise");
}

#[test]
fn a_dropped_model_issued_call_raises_canceled_at_the_loop_call_site() {
    let source = one_section(
        "tools.offer('tools/echo')
         messages:user('asked')
         local ok, err = pcall(models.loop)
         return tostring(ok) .. ':' .. err.kind .. '|' .. #messages .. '|' .. messages[1].role",
    );
    let mut run = loop_scenario(source).offer("echo", echo_tool()).into_run();
    let (render, effect) = only_effect(run.step());
    run.resume(render, pass_through(&effect));
    let (round, effect) = only_effect(run.step());
    assert!(matches!(effect, Effect::Chat { .. }));
    run.resume(
        round,
        chat_answer(&calls(&[("call_1", "echo", r#"{"value":"x"}"#)])),
    );
    let (call, effect) = only_effect(run.step());
    assert!(matches!(&effect, Effect::ToolCall { alias, .. } if alias == "echo"));
    run.resume(call, EffectAnswer::Dropped);
    let result = match run.step() {
        Step::Done { result, .. } => result,
        other @ Step::Pending { .. } => panic!("the caught drop ends the section: {other:?}"),
    };
    assert_eq!(text_of(result), "false:canceled|1|user");
}

#[test]
fn an_adhoc_tools_first_return_value_is_its_text_and_nil_is_empty() {
    let scripted = ScriptedChat::new(vec![
        calls(&[
            ("c1", "none", "{}"),
            ("c2", "num", "{}"),
            ("c3", "two", "{}"),
        ]),
        text("done"),
    ]);
    let source = one_section(
        "tools.offer(tools.adhoc({ name = 'none', description = 'Returns nothing' }, function() end))
         tools.offer(tools.adhoc({ name = 'num', description = 'Returns a number' }, function() return 42 end))
         tools.offer(tools.adhoc({ name = 'two', description = 'Returns two values' }, function() return 'first', 'second' end))
         messages:user('call all three')
         models.loop()
         return '[' .. messages[3].content .. ']|' .. messages[4].content .. '|' .. messages[5].content",
    );
    let trace = loop_scenario(source).chat(&scripted).run();
    assert_eq!(trace.text(), "[]|42|first");
}

#[test]
fn an_adhoc_tool_canceled_mid_handler_reports_no_failed_tool_call() {
    let scripted = ScriptedChat::new(vec![calls(&[("call_1", "grab", "{\"value\":\"hi\"}")])]);
    let source = one_section(
        "tools.offer(tools.adhoc({ name = 'grab', description = 'Grab a value', parameters = { value = 'string' } }, function(args)
           while true do end
         end))
         messages:user('Use the tool.')
         models.loop()
         return 'unreachable'",
    );
    let mut driving = loop_scenario(source).chat(&scripted).start();
    while scripted.call_count() == 0 {
        assert!(driving.step(), "the run reaches its first round");
    }
    driving.cancel();
    let trace = driving.finish();
    assert!(trace.error().is_canceled());
    assert_eq!(
        trace.loop_details(),
        vec![detail::MODEL_TURN_COMPLETED.to_string()],
        "the round completed and the canceled handler reported nothing"
    );
}

#[test]
fn the_scheduler_reports_the_whole_trace_of_a_bound_round_an_adhoc_round_and_a_reply() {
    let scripted = ScriptedChat::new(vec![
        calls(&[("call_1", "echo", "{\"value\":\"a\"}")]),
        calls(&[("call_2", "grab", "{\"value\":\"b\"}")]),
        text("done"),
    ]);
    let source = PromptSource::new().name("loop").section(
        "Only",
        "tools.offer('tools/echo')
         tools.offer(tools.adhoc({ name = 'grab', description = 'Local grab', parameters = { value = 'string' } }, function(args)
           return 'grabbed ' .. args.value
         end))
         messages:user('use both tools')
         models.loop()
         return messages[#messages].content",
    );
    let trace = loop_scenario(source.build())
        .offer("echo", echo_tool())
        .chat(&scripted)
        .run();
    assert_eq!(trace.text(), "done");
    let lines: Vec<String> = trace
        .events()
        .iter()
        .map(|event| match event {
            Event::AssistantToolCalls {
                section,
                turn,
                calls,
                ..
            } => {
                let calls: Vec<String> = calls.iter().map(|c| format!("{}:{}", c.id, c.name)).collect();
                format!("{section}: tool_calls turn={turn} calls={calls:?}")
            }
            Event::ToolResult {
                section,
                turn,
                tool_call_id,
                alias,
                content,
                trusted,
                ..
            } => format!(
                "{section}: tool_result turn={turn} id={tool_call_id} alias={alias} trust={} content={content}",
                if *trusted { "Trusted" } else { "Untrusted" }
            ),
            Event::AssistantReply {
                section,
                turn,
                text,
                finish_reason,
                origin,
                ..
            } => format!(
                "{section}: reply turn={turn} origin={origin:?} finish={finish_reason:?} text={text}"
            ),
            other => {
                let record = &crate::test_support::scenario::records_of(std::slice::from_ref(other))[0];
                format!("{}: {}", record.section, record.detail)
            }
        })
        .collect();
    let expected = vec![
        "loop: Run started",
        "Only: Section started",
        "Only: Lua chunk started",
        "Only: Tool scope validation started",
        "Only: Tool scope validation succeeded",
        "Only: Model turn completed",
        "Only: tool_calls turn=1 calls=[\"call_1:echo\"]",
        "Only: Tool call succeeded",
        "Only: tool_result turn=1 id=call_1 alias=echo trust=Trusted content=echoed: a",
        "Only: Model turn completed",
        "Only: tool_calls turn=2 calls=[\"call_2:grab\"]",
        "Only: Tool call succeeded",
        "Only: tool_result turn=2 id=call_2 alias=grab trust=Trusted content=grabbed b",
        "Only: Model turn completed",
        "Only: reply turn=3 origin=Chat finish=Some(\"stop\") text=done",
        "Only: Lua chunk succeeded",
        "Only: Lua teardown started",
        "Only: Lua teardown succeeded",
        "Only: Section finished",
        "loop: Run succeeded",
    ];
    assert_eq!(lines, expected);
}
