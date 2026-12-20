//! Contract tests for `models.stop()`: single-shot tool exit in one round,
//! conditional stopping, schema-validation skip before stop, graceful parallel
//! batch completion in any order, the retry-wins safeguard across adhoc and
//! catalog invalid-argument failures, refusal outside `models.loop()` and on
//! unexpected arguments, error unwinding after `models.stop()`, and follow-up
//! `models.loop()` calls over the committed tool-call batch.

use runvil_engine_types::error::ErrorCode;
use runvil_prompt::test_support::{PromptSource, one_section};

use super::*;
use crate::execute::tests::fixtures::echo_tool;

#[test]
fn single_shot_adhoc_tool_calling_models_stop_exits_in_one_round() {
    let gateway = ScriptedChat::new(vec![calls(&[(
        "c1",
        "set_intake",
        r#"{"summary":"ready"}"#,
    )])]);
    let source = PromptSource::new()
        .front("max_tool_iterations: 1")
        .section(
            "Only",
            "local captured = nil
             tools.offer(tools.adhoc({
               name = 'set_intake',
               description = 'Record intake',
               parameters = { summary = 'string' }
             }, function(args)
               captured = args.summary
               local r1 = models.stop()
               local r2 = models.stop()
               assert(r1 == nil and r2 == nil, 'models.stop returns nil and is idempotent')
               return 'recorded'
             end))
             messages:user('extract intake')
             local n = select('#', models.loop())
             assert(n == 1, 'models.loop returns one value (nil)')
             assert(#messages == 3, 'user, assistant(tool_calls), tool(recorded)')
             assert(messages[1].role == 'user' and messages[1].content == 'extract intake')
             assert(messages[2].role == 'assistant' and #messages[2].tool_calls == 1)
             assert(messages[2].tool_calls[1].id == 'c1' and messages[2].tool_calls[1].name == 'set_intake')
             assert(messages[3].role == 'tool' and messages[3].tool_call_id == 'c1' and messages[3].content == 'recorded')
             return captured .. '|' .. #messages",
        )
        .build();
    let trace = loop_scenario(source).chat(&gateway).run();
    assert_eq!(trace.text(), "ready|3");
    assert_eq!(
        gateway.call_count(),
        1,
        "models.stop must exit immediately with no second model round"
    );
}

#[test]
fn conditional_stop_continues_until_handler_accepts_and_calls_models_stop() {
    let gateway = ScriptedChat::new(vec![
        calls(&[("c1", "submit", r#"{"answer":"bad"}"#)]),
        calls(&[("c2", "submit", r#"{"answer":"good"}"#)]),
    ]);
    let source = one_section(
        "local accepted = nil
         tools.offer(tools.adhoc({
           name = 'submit',
           description = 'Submit answer',
           parameters = { answer = 'string' }
         }, function(args)
           if args.answer ~= 'good' then
             return 'try again'
           end
           accepted = args.answer
           models.stop()
           return 'accepted'
         end))
         messages:user('submit the right answer')
         local result = models.loop()
         assert(result == nil)
         return accepted .. '|' .. #messages .. '|' .. messages[3].content .. '|' .. messages[5].content",
    );
    let trace = loop_scenario(source).chat(&gateway).run();
    assert_eq!(trace.text(), "good|5|try again|accepted");
    assert_eq!(gateway.call_count(), 2);
}

#[test]
fn invalid_schema_args_on_stopping_tool_skip_handler_and_stop_on_valid_retry() {
    let gateway = ScriptedChat::new(vec![
        calls(&[("c1", "set_intake", r#"{"count":"not-an-int"}"#)]),
        calls(&[("c2", "set_intake", r#"{"count":7}"#)]),
    ]);
    let source = one_section(
        "local runs = 0
         tools.offer(tools.adhoc({
           name = 'set_intake',
           description = 'Record count',
           parameters = { count = 'integer' }
         }, function(args)
           runs = runs + 1
           models.stop()
           return 'count=' .. tostring(math.tointeger(args.count) or args.count)
         end))
         messages:user('record count')
         models.loop()
         return runs .. '|' .. #messages .. '|' .. messages[5].content",
    );
    let trace = loop_scenario(source).chat(&gateway).run();
    assert_eq!(trace.text(), "1|5|count=7");
    assert_eq!(gateway.call_count(), 2);
    assert!(
        gateway.requests()[1].tool_contents()[0]
            .contains("Invalid arguments for 'set_intake': field 'count': expected integer"),
        "round 1 must return the schema correction message to the model"
    );
}

#[test]
fn parallel_batch_runs_all_sibling_calls_in_order_before_stopping_in_one_round() {
    // Case A: finish() last after two record_item calls.
    let gateway_last = ScriptedChat::new(vec![calls(&[
        ("c1", "record_item", r#"{"value":"a"}"#),
        ("c2", "record_item", r#"{"value":"b"}"#),
        ("c3", "finish", "{}"),
    ])]);
    let source_last = one_section(
        "local log_order = {}
         tools.offer(tools.adhoc({
           name = 'record_item',
           description = 'Record an item',
           parameters = { value = 'string' }
         }, function(args)
           log_order[#log_order + 1] = args.value
           return 'item:' .. args.value
         end))
         tools.offer(tools.adhoc({
           name = 'finish',
           description = 'Finish intake'
         }, function()
           log_order[#log_order + 1] = 'finish'
           models.stop()
           return 'finished'
         end))
         messages:user('record items and finish')
         models.loop()
         return table.concat(log_order, ',') .. '|' .. #messages .. '|' .. messages[3].content .. '|' .. messages[4].content .. '|' .. messages[5].content",
    );
    let trace_last = loop_scenario(source_last).chat(&gateway_last).run();
    assert_eq!(trace_last.text(), "a,b,finish|5|item:a|item:b|finished");
    assert_eq!(gateway_last.call_count(), 1);

    // Case B: finish() FIRST before adhoc and catalog siblings.
    let gateway_first = ScriptedChat::new(vec![calls(&[
        ("c1", "finish", "{}"),
        ("c2", "record_item", r#"{"value":"a"}"#),
        ("c3", "echo", r#"{"value":"b"}"#),
    ])]);
    let source_first = one_section(
        "local log_order = {}
         tools.offer('tools/echo')
         tools.offer(tools.adhoc({
           name = 'record_item',
           description = 'Record an item',
           parameters = { value = 'string' }
         }, function(args)
           log_order[#log_order + 1] = args.value
           return 'item:' .. args.value
         end))
         tools.offer(tools.adhoc({
           name = 'finish',
           description = 'Finish intake'
         }, function()
           log_order[#log_order + 1] = 'finish'
           models.stop()
           return 'finished'
         end))
         messages:user('finish and record')
         models.loop()
         return table.concat(log_order, ',') .. '|' .. #messages .. '|' .. messages[3].content .. '|' .. messages[4].content .. '|' .. messages[5].content",
    );
    let trace_first = loop_scenario(source_first)
        .offer("echo", echo_tool())
        .chat(&gateway_first)
        .run();
    assert_eq!(trace_first.text(), "finish,a|5|finished|item:a|echoed: b");
    assert_eq!(gateway_first.call_count(), 1);
}

#[test]
fn retry_wins_suppresses_stop_when_adhoc_sibling_fails_schema_validation() {
    for reverse in [false, true] {
        let round1 = if reverse {
            calls(&[("c1", "finish", "{}"), ("c2", "record_item", "{}")])
        } else {
            calls(&[("c1", "record_item", "{}"), ("c2", "finish", "{}")])
        };
        // Round 2 fixes record_item WITHOUT calling finish() to also prove the
        // suppressed stop was cleared and never leaks into round 2.
        let gateway = ScriptedChat::new(vec![
            round1,
            calls(&[("c3", "record_item", r#"{"value":"fixed"}"#)]),
            calls(&[("c4", "finish", "{}")]),
        ]);
        let source = one_section(
            "local items = {}
             local finishes = 0
             tools.offer(tools.adhoc({
               name = 'record_item',
               description = 'Record an item',
               parameters = { value = 'string' }
             }, function(args)
               items[#items + 1] = args.value
               return 'item:' .. args.value
             end))
             tools.offer(tools.adhoc({
               name = 'finish',
               description = 'Finish intake'
             }, function()
               finishes = finishes + 1
               models.stop()
               return 'finished'
             end))
             messages:user('record and finish')
             models.loop()
             return table.concat(items, ',') .. '|' .. finishes .. '|' .. #messages",
        );
        let trace = loop_scenario(source).chat(&gateway).run();
        assert_eq!(
            trace.text(),
            "fixed|2|8",
            "reverse={reverse}: stop must be suppressed on round 1 and not leak into round 2"
        );
        assert_eq!(gateway.call_count(), 3, "reverse={reverse}");
    }
}

#[test]
fn retry_wins_suppresses_stop_when_catalog_sibling_returns_tool_invalid_arguments() {
    for reverse in [false, true] {
        // `echo_tool()` returns ErrorCode::ToolInvalidArguments when `value` is missing.
        let round1 = if reverse {
            calls(&[("c1", "finish", "{}"), ("c2", "echo", "{}")])
        } else {
            calls(&[("c1", "echo", "{}"), ("c2", "finish", "{}")])
        };
        let gateway = ScriptedChat::new(vec![
            round1,
            calls(&[
                ("c3", "echo", r#"{"value":"fixed"}"#),
                ("c4", "finish", "{}"),
            ]),
        ]);
        let source = one_section(
            "local finishes = 0
             tools.offer('tools/echo')
             tools.offer(tools.adhoc({
               name = 'finish',
               description = 'Finish work'
             }, function()
               finishes = finishes + 1
               models.stop()
               return 'finished'
             end))
             messages:user('echo and finish')
             models.loop()
             return finishes .. '|' .. #messages .. '|' .. messages[6].content .. '|' .. messages[7].content",
        );
        let trace = loop_scenario(source)
            .offer("echo", echo_tool())
            .chat(&gateway)
            .run();
        assert_eq!(
            trace.text(),
            "2|7|echoed: fixed|finished",
            "reverse={reverse}: catalog ToolInvalidArguments must suppress stop for that turn"
        );
        assert_eq!(gateway.call_count(), 2, "reverse={reverse}");
    }
}

#[test]
fn calling_models_stop_outside_models_loop_raises_lua_runtime_error() {
    let gateway = ScriptedChat::new(vec![calls(&[("c1", "stopper", "{}")])]);
    let source = one_section(
        "local stopper = tools.adhoc({
           name = 'stopper',
           description = 'Calls models.stop'
         }, function()
           models.stop()
           return 'stopped'
         end)
         tools.offer(stopper)
         local ok1, err1 = pcall(models.stop)
         local ok2, err2 = pcall(tools.call, 'adhoc/stopper', {})
         messages:user('run loop then stop outside')
         models.loop()
         local ok3, err3 = pcall(models.stop)
         assert(not ok1 and not ok2 and not ok3, 'all three calls outside models.loop must raise')
         return err1.kind .. ':' .. err1.code .. '|'
           .. err2.kind .. ':' .. err2.code .. '|'
           .. err3.kind .. ':' .. err3.code .. '|'
           .. tostring(err1)",
    );
    let trace = loop_scenario(source).chat(&gateway).run();
    let out = trace.text();
    assert!(
        out.starts_with("lua:lua_runtime|lua:lua_runtime|lua:lua_runtime|")
            && out.contains("models.stop is only available while models.loop is running"),
        "expected lua_runtime error outside models.loop, got: {out}"
    );
    assert_eq!(gateway.call_count(), 1);

    // Uncaught top-level models.stop() ends the run with ErrorCode::LuaRuntime.
    let uncaught = loop_scenario(one_section("models.stop()")).run();
    assert_eq!(uncaught.error().code, ErrorCode::LuaRuntime);
}

#[test]
fn calling_models_stop_with_arguments_raises_lua_runtime_error_without_stopping() {
    let gateway = ScriptedChat::new(vec![calls(&[("c1", "probe", "{}")]), text("continued")]);
    let source = one_section(
        "local errs = {}
         tools.offer(tools.adhoc({
           name = 'probe',
           description = 'Probe bad stop args'
         }, function()
           for _, call in ipairs({
             function() return models.stop(1) end,
             function() return models.stop(nil) end,
             function() return models.stop('now') end,
           }) do
             local ok, err = pcall(call)
             assert(not ok, 'models.stop with args must raise')
             errs[#errs + 1] = err.kind .. ':' .. err.code .. ':' .. tostring(err)
           end
           return 'probed'
         end))
         messages:user('probe args')
         models.loop()
         return messages[#messages].content .. '|' .. table.concat(errs, '|')",
    );
    let trace = loop_scenario(source).chat(&gateway).run();
    let out = trace.text();
    assert!(
        out.starts_with("continued|")
            && out.contains("lua:lua_runtime:")
            && out.contains("models.stop takes no arguments, got integer")
            && out.contains("models.stop takes no arguments, got nil")
            && out.contains("models.stop takes no arguments, got string"),
        "unexpected output: {out}"
    );
    assert_eq!(
        gateway.call_count(),
        2,
        "a refused models.stop(arg) call must not arm a stop"
    );
}

#[test]
fn handler_raising_after_models_stop_aborts_uncommitted_and_resets_stop_state() {
    let gateway = ScriptedChat::new(vec![
        calls(&[("c1", "flaky", r#"{"fail":true}"#)]),
        calls(&[("c2", "flaky", r#"{"fail":false}"#)]),
        text("recovered cleanly"),
    ]);
    let source = one_section(
        "tools.offer(tools.adhoc({
           name = 'flaky',
           description = 'Calls stop then fails when asked',
           parameters = { fail = 'boolean' }
         }, function(args)
           if args.fail then
             models.stop()
             error('boom after stop')
           end
           return 'ok'
         end))
         messages:user('first attempt')
         local ok, err = pcall(models.loop)
         assert(not ok, 'handler error must propagate')
         assert(#messages == 1, 'aborted round must remain uncommitted')
         models.loop()
         return tostring(err) .. '|' .. #messages .. '|' .. messages[#messages].content",
    );
    let trace = loop_scenario(source).chat(&gateway).run();
    let out = trace.text();
    assert!(
        out.contains("boom after stop") && out.ends_with("|4|recovered cleanly"),
        "expected clean reset and normal follow-up loop, got: {out}"
    );
    assert_eq!(gateway.call_count(), 3);
}

#[test]
fn follow_up_models_loop_after_models_stop_runs_cleanly_on_committed_history() {
    let gateway = ScriptedChat::new(vec![
        calls(&[("c1", "set_intake", r#"{"topic":"rust"}"#)]),
        text("follow-up answer"),
    ]);
    let source = one_section(
        "tools.offer(tools.adhoc({
           name = 'set_intake',
           description = 'Record topic',
           parameters = { topic = 'string' }
         }, function(args)
           models.stop()
           return 'topic=' .. args.topic
         end))
         messages:user('first turn')
         models.loop()
         messages:user('second turn')
         models.loop()
         return #messages .. '|' .. messages[3].content .. '|' .. messages[5].content",
    );
    let trace = loop_scenario(source).chat(&gateway).run();
    assert_eq!(trace.text(), "5|topic=rust|follow-up answer");
    assert_eq!(gateway.call_count(), 2);

    let second_messages = &gateway.requests()[1].messages;
    assert_eq!(second_messages.len(), 4);
    assert_eq!(second_messages[0].role(), Role::User);
    assert_eq!(second_messages[1].role(), Role::Assistant);
    assert_eq!(second_messages[2].role(), Role::Tool);
    assert_eq!(second_messages[2].content(), "topic=rust");
    assert_eq!(second_messages[3].role(), Role::User);
    assert_eq!(second_messages[3].content(), "second turn");
}
