//! Contract tests for `stop = true` on `tools.adhoc`: removal of `models.stop`,
//! single-shot exit returning the accepted scalar or `nil`, conditional
//! rejection via `(nil, reason)` and `(false, reason)`, schema-validation skip,
//! multi-item batches ending with a stop tool, skipping a stop tool when an
//! earlier sibling fails argument validation, batch exclusivity and ordering
//! enforcement with 4-turn exhaustion, plain-text continuation and exhaustion
//! when stop tools are offered, handler-raise unwinding, and follow-up loops.

use runvil_prompt::test_support::{PromptSource, one_section, prompt};
use runvil_types::ErrorCode;

use super::*;
use crate::execute::tests::fixtures::echo_tool;

#[test]
fn models_stop_is_nil_outside_and_inside_models_loop() {
    let scripted = ScriptedChat::new(vec![calls(&[("c1", "probe", "{}")]), text("done")]);
    let source = one_section(
        "assert(models.stop == nil, 'models.stop must not exist before loop')
         local inside_is_nil = false
         tools.offer(tools.adhoc({
           name = 'probe',
           description = 'Check models.stop inside handler'
         }, function()
           inside_is_nil = (models.stop == nil)
           return 'checked'
         end))
         messages:user('check')
         local r = models.loop()
         assert(r == nil and models.stop == nil)
         return tostring(inside_is_nil) .. '|' .. messages[#messages].content",
    );
    let trace = loop_scenario(source).chat(&scripted).run();
    assert_eq!(trace.text(), "true|done");
}

#[test]
fn single_shot_stop_tool_exits_in_one_round_and_returns_accepted_value_or_nil() {
    // String return value: returned from models.loop() and stored in MessageRole::Tool.
    let scripted = ScriptedChat::new(vec![calls(&[(
        "c1",
        "set_intake",
        r#"{"summary":"ready"}"#,
    )])]);
    let source = PromptSource::new()
        .front("max_tool_iterations: 1")
        .section(
            "Only",
            "local intake = tools.adhoc({
               name = 'set_intake',
               description = 'Record intake',
               parameters = { summary = 'string' },
               stop = true
             }, function(args)
               return 'recorded:' .. args.summary
             end)
             assert(intake.stop == true)
             tools.offer(intake)
             messages:user('extract intake')
             local n, val = (function(...) return select('#', ...), ... end)(models.loop())
             assert(n == 1, 'models.loop returns one value')
             assert(#messages == 3, 'user, assistant(tool_calls), tool')
             assert(messages[1].role == 'user' and messages[1].content == 'extract intake')
             assert(messages[2].role == 'assistant' and #messages[2].tool_calls == 1)
             assert(messages[2].tool_calls[1].id == 'c1' and messages[2].tool_calls[1].name == 'set_intake')
             assert(messages[3].role == 'tool' and messages[3].tool_call_id == 'c1' and messages[3].content == 'recorded:ready')
             return val .. '|' .. #messages",
        )
        .build();
    let trace = loop_scenario(source).chat(&scripted).run();
    assert_eq!(trace.text(), "recorded:ready|3");
    assert_eq!(scripted.call_count(), 1);

    // Bare `return` -> wire content `""`, `models.loop()` returns `nil`.
    let bare_gw = ScriptedChat::new(vec![calls(&[("c1", "finish", "{}")])]);
    let bare_src = PromptSource::new()
        .front("max_tool_iterations: 1")
        .section(
            "Only",
            "tools.offer(tools.adhoc({
               name = 'finish',
               description = 'Finish',
               stop = true
             }, function()
               return
             end))
             messages:user('go')
             local n, val = (function(...) return select('#', ...), ... end)(models.loop())
             assert(n == 1 and val == nil)
             return '[' .. messages[3].content .. ']|' .. tostring(val)",
        )
        .build();
    let bare_trace = loop_scenario(bare_src).chat(&bare_gw).run();
    assert_eq!(bare_trace.text(), "[]|nil");

    // Integer scalar return -> wire content `"42"`, `models.loop()` returns integer `42`.
    let int_gw = ScriptedChat::new(vec![calls(&[("c1", "count_done", "{}")])]);
    let int_src = one_section(
        "tools.offer(tools.adhoc({
           name = 'count_done',
           description = 'Return count',
           stop = true
         }, function()
           return 42
         end))
         messages:user('count')
         local val = models.loop()
         return math.type(val) .. ':' .. tostring(val) .. '|' .. messages[3].content",
    );
    let int_trace = loop_scenario(int_src).chat(&int_gw).run();
    assert_eq!(int_trace.text(), "integer:42|42");
}

#[test]
fn conditional_stop_rejection_via_nil_reason_and_false_reason_continues_until_accepted() {
    let scripted = ScriptedChat::new(vec![
        calls(&[("c1", "finish", "{}")]),
        calls(&[("c2", "finish", "{}")]),
        calls(&[("c3", "finish", "{}")]),
    ]);
    let source = one_section(
        "local attempts = 0
         local finish = tools.adhoc({
           name = 'finish',
           description = 'Finish once ready',
           stop = true
         }, function()
           attempts = attempts + 1
           if attempts == 1 then
             return nil, 'need 3 searches'
           elseif attempts == 2 then
             return false, 'still need 1 search'
           end
           return 'all searches done'
         end)
         tools.offer(finish)
         messages:user('finish when ready')
         local out = models.loop()
         -- Also verify script tools.call outside models.loop preserves rejection tuple vs accepted string:
         attempts = 0
         local r1, why1 = tools.call(finish, {})
         local r2, why2 = tools.call('adhoc/finish', {})
         local r3, why3 = tools.call(finish, {})
         assert(r1 == nil and why1 == 'need 3 searches')
         assert(r2 == false and why2 == 'still need 1 search')
         assert(r3 == 'all searches done' and why3 == nil)
         return out .. '|' .. #messages .. '|' .. messages[3].content .. '|' .. messages[5].content .. '|' .. messages[7].content",
    );
    let trace = loop_scenario(source).chat(&scripted).run();
    assert_eq!(
        trace.text(),
        "all searches done|7|need 3 searches|still need 1 search|all searches done"
    );
    assert_eq!(scripted.call_count(), 3);

    // Returning `false` with no reason string raises a clear Lua runtime error.
    let bad_gw = ScriptedChat::new(vec![calls(&[("c1", "finish", "{}")])]);
    let bad_src = one_section(
        "tools.offer(tools.adhoc({
           name = 'finish',
           description = 'Bad reject',
           stop = true
         }, function()
           return false
         end))
         messages:user('go')
         local ok, err = pcall(models.loop)
         assert(not ok)
         return err.kind .. '|' .. tostring(err)",
    );
    let bad_trace = loop_scenario(bad_src).chat(&bad_gw).run();
    assert!(
        bad_trace.text().starts_with("lua|")
            && bad_trace
                .text()
                .contains("stop tool rejection reason must be a string, got nil"),
        "got: {}",
        bad_trace.text()
    );
}

#[test]
fn invalid_schema_args_on_stop_tool_skip_handler_and_stop_on_valid_retry() {
    let scripted = ScriptedChat::new(vec![
        calls(&[("c1", "set_intake", r#"{"count":"not-an-int"}"#)]),
        calls(&[("c2", "set_intake", r#"{"count":7}"#)]),
    ]);
    let source = one_section(
        "local runs = 0
         tools.offer(tools.adhoc({
           name = 'set_intake',
           description = 'Record count',
           parameters = { count = 'integer' },
           stop = true
         }, function(args)
           runs = runs + 1
           return 'count=' .. tostring(math.tointeger(args.count) or args.count)
         end))
         messages:user('record count')
         local res = models.loop()
         return runs .. '|' .. res .. '|' .. #messages .. '|' .. messages[5].content",
    );
    let trace = loop_scenario(source).chat(&scripted).run();
    assert_eq!(trace.text(), "1|count=7|5|count=7");
    assert_eq!(scripted.call_count(), 2);
    assert!(
        scripted.requests()[1].tool_contents()[0]
            .contains("Invalid arguments for 'set_intake': field 'count': expected integer"),
        "round 1 must return the schema correction message to the model"
    );
}

#[test]
fn multi_item_batch_runs_siblings_in_order_then_stop_tool_and_returns_its_value() {
    let scripted = ScriptedChat::new(vec![calls(&[
        ("c1", "echo", r#"{"value":"pre"}"#),
        ("c2", "record_fact", r#"{"fact":"a"}"#),
        ("c3", "record_fact", r#"{"fact":"b"}"#),
        ("c4", "finish", "{}"),
    ])]);
    let source = one_section(
        "local log_order = {}
         tools.offer('tools/echo')
         tools.offer(tools.adhoc({
           name = 'record_fact',
           description = 'Record a fact',
           parameters = { fact = 'string' }
         }, function(args)
           log_order[#log_order + 1] = args.fact
           return 'fact:' .. args.fact
         end))
         tools.offer(tools.adhoc({
           name = 'finish',
           description = 'Finish intake',
           stop = true
         }, function()
           log_order[#log_order + 1] = 'finish'
           return 'finished:' .. table.concat(log_order, ',')
         end))
         messages:user('record facts and finish')
         local res = models.loop()
         return res .. '|' .. #messages .. '|' .. messages[3].content .. '|' .. messages[4].content .. '|' .. messages[5].content .. '|' .. messages[6].content",
    );
    let trace = loop_scenario(source)
        .offer("echo", echo_tool())
        .chat(&scripted)
        .run();
    assert_eq!(
        trace.text(),
        "finished:a,b,finish|6|echoed: pre|fact:a|fact:b|finished:a,b,finish"
    );
    assert_eq!(scripted.call_count(), 1);
}

#[test]
fn retry_wins_skips_stop_tool_when_earlier_adhoc_or_catalog_sibling_fails_validation() {
    // Case A: earlier adhoc sibling fails schema validation -> finish handler does not run.
    let scripted_adhoc = ScriptedChat::new(vec![
        calls(&[("c1", "record_item", "{}"), ("c2", "finish", "{}")]),
        // Round 2 fixes record_item without calling finish.
        calls(&[("c3", "record_item", r#"{"value":"fixed"}"#)]),
        calls(&[("c4", "finish", "{}")]),
    ]);
    let source_adhoc = one_section(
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
           description = 'Finish intake',
           stop = true
         }, function()
           finishes = finishes + 1
           return 'done:' .. table.concat(items, ',')
         end))
         messages:user('record and finish')
         local res = models.loop()
         return res .. '|' .. finishes .. '|' .. messages[4].content",
    );
    let trace_adhoc = loop_scenario(source_adhoc).chat(&scripted_adhoc).run();
    assert_eq!(
        trace_adhoc.text(),
        "done:fixed|1|Skipped 'finish' because an earlier tool call in this turn failed argument validation; fix the failed call and call 'finish' again."
    );
    assert_eq!(scripted_adhoc.call_count(), 3);

    // Case B: earlier catalog sibling returns ToolInvalidArguments -> finish handler does not run.
    let scripted_cat = ScriptedChat::new(vec![
        calls(&[("c1", "echo", "{}"), ("c2", "finish", "{}")]),
        calls(&[
            ("c3", "echo", r#"{"value":"fixed"}"#),
            ("c4", "finish", "{}"),
        ]),
    ]);
    let source_cat = one_section(
        "local finishes = 0
         tools.offer('tools/echo')
         tools.offer(tools.adhoc({
           name = 'finish',
           description = 'Finish work',
           stop = true
         }, function()
           finishes = finishes + 1
           return 'finished'
         end))
         messages:user('echo and finish')
         local res = models.loop()
         return res .. '|' .. finishes .. '|' .. messages[4].content .. '|' .. messages[6].content .. '|' .. messages[7].content",
    );
    let trace_cat = loop_scenario(source_cat)
        .offer("echo", echo_tool())
        .chat(&scripted_cat)
        .run();
    assert!(
        trace_cat
            .text()
            .starts_with("finished|1|Skipped 'finish' because an earlier tool call")
            && trace_cat.text().ends_with("|echoed: fixed|finished"),
        "got: {}",
        trace_cat.text()
    );
    assert_eq!(scripted_cat.call_count(), 2);
}

#[test]
fn conflicting_stop_calls_and_non_final_stop_call_reject_batch_and_exhaust_after_four_turns() {
    // 1. Two stop = true tools in one turn: neither executes, round 2 single call succeeds.
    let conflict_gw = ScriptedChat::new(vec![
        calls(&[("c1", "pass_test", "{}"), ("c2", "flag_finding", "{}")]),
        calls(&[("c3", "pass_test", "{}")]),
    ]);
    let conflict_src = one_section(
        "local ran = {}
         tools.offer(tools.adhoc({
           name = 'pass_test',
           description = 'Pass test',
           stop = true
         }, function()
           ran[#ran + 1] = 'pass'
           return 'passed'
         end))
         tools.offer(tools.adhoc({
           name = 'flag_finding',
           description = 'Flag finding',
           stop = true
         }, function()
           ran[#ran + 1] = 'flag'
           return 'flagged'
         end))
         messages:user('audit')
         local res = models.loop()
         return table.concat(ran, ',') .. '|' .. tools.stats.total .. ':' .. tools.stats.tools['adhoc/pass_test'] .. ':' .. tools.stats.tools['adhoc/flag_finding'] .. '|' .. res .. '|' .. messages[3].content .. '|' .. messages[4].content",
    );
    let conflict_trace = loop_scenario(conflict_src).chat(&conflict_gw).run();
    let expected_conflict = "Conflicting stop tool calls in one turn (pass_test, flag_finding); call at most one stop tool as the final call of the turn.";
    assert_eq!(
        conflict_trace.text(),
        format!("pass|1:1:0|passed|{expected_conflict}|{expected_conflict}")
    );
    assert_eq!(conflict_gw.call_count(), 2);

    // 2. Non-final stop = true call (`[finish, echo]`): neither finish nor echo executes!
    let order_gw = ScriptedChat::new(vec![
        calls(&[("c1", "finish", "{}"), ("c2", "echo", r#"{"value":"x"}"#)]),
        calls(&[("c3", "echo", r#"{"value":"x"}"#), ("c4", "finish", "{}")]),
    ]);
    let order_src = one_section(
        "local finishes = 0
         tools.offer('tools/echo')
         tools.offer(tools.adhoc({
           name = 'finish',
           description = 'Finish',
           stop = true
         }, function()
           finishes = finishes + 1
           return 'done'
         end))
         messages:user('work')
         local res = models.loop()
         return finishes .. '|' .. tools.stats.total .. ':' .. tools.stats.tools['tools/echo'] .. ':' .. tools.stats.tools['adhoc/finish'] .. '|' .. res .. '|' .. messages[3].content",
    );
    let order_trace = loop_scenario(order_src)
        .offer("echo", echo_tool())
        .chat(&order_gw)
        .run();
    assert_eq!(
        order_trace.text(),
        "1|2:1:1|done|Stop tool 'finish' must be the final tool call of the turn; call at most one stop tool as the final call of the turn."
    );
    assert_eq!(order_gw.call_count(), 2);

    // 3. Four consecutive conflicting turns abort uncommitted with `tool_invalid_arguments`.
    let exhaust_gw = ScriptedChat::new(vec![
        calls(&[("a1", "pass_test", "{}"), ("b1", "flag_finding", "{}")]),
        calls(&[("a2", "pass_test", "{}"), ("b2", "flag_finding", "{}")]),
        calls(&[("a3", "pass_test", "{}"), ("b3", "flag_finding", "{}")]),
        calls(&[("a4", "pass_test", "{}"), ("b4", "flag_finding", "{}")]),
    ]);
    let exhaust_src = one_section(
        "local runs = 0
         tools.offer(tools.adhoc({ name = 'pass_test', description = 'Pass', stop = true }, function() runs = runs + 1 return 'pass' end))
         tools.offer(tools.adhoc({ name = 'flag_finding', description = 'Flag', stop = true }, function() runs = runs + 1 return 'flag' end))
         messages:user('conflict forever')
         local ok, err = pcall(models.loop)
         assert(not ok)
         return runs .. '|' .. tostring(tools.stats) .. '|' .. err.kind .. '|' .. err.code .. '|' .. #messages",
    );
    let exhaust_trace = loop_scenario(exhaust_src).chat(&exhaust_gw).run();
    // 1 user + 3 committed turns (assistant + 2 tool records each = 9) = 10 records; turn 4 stays uncommitted.
    assert_eq!(exhaust_trace.text(), "0|nil|tool|tool_invalid_arguments|10");
    let uncaught_gw = ScriptedChat::new(vec![
        calls(&[("c1", "finish", "{}"), ("e1", "echo", r#"{"value":"x"}"#)]),
        calls(&[("c2", "finish", "{}"), ("e2", "echo", r#"{"value":"x"}"#)]),
        calls(&[("c3", "finish", "{}"), ("e3", "echo", r#"{"value":"x"}"#)]),
        calls(&[("c4", "finish", "{}"), ("e4", "echo", r#"{"value":"x"}"#)]),
    ]);
    let uncaught_src = one_section(
        "tools.offer('tools/echo')
         tools.offer(tools.adhoc({ name = 'finish', description = 'Finish', stop = true }, function() return 'done' end))
         messages:user('bad order forever')
         models.loop()",
    );
    let uncaught_trace = loop_scenario(uncaught_src)
        .offer("echo", echo_tool())
        .chat(&uncaught_gw)
        .run();
    assert_eq!(uncaught_trace.error().code, ErrorCode::ToolInvalidArguments);

    // 4. Non-final stop = true call followed by an unbound tool (`[finish, no_such_tool]`):
    //    `finish` never executes and the batch fails uncommitted with `out_of_scope_tool`.
    let unbound_gw = ScriptedChat::new(vec![calls(&[
        ("c1", "finish", "{}"),
        ("c2", "no_such_tool", "{}"),
    ])]);
    let unbound_src = one_section(
        "local finishes = 0
         tools.offer(tools.adhoc({ name = 'finish', description = 'Finish', stop = true }, function()
           finishes = finishes + 1
           return 'done'
         end))
         messages:user('bad tail')
         local ok, err = pcall(models.loop)
         assert(not ok)
         return finishes .. '|' .. err.code .. '|' .. #messages",
    );
    let unbound_trace = loop_scenario(unbound_src).chat(&unbound_gw).run();
    assert_eq!(unbound_trace.text(), "0|out_of_scope_tool|1");
}

#[test]
fn plain_text_reply_when_stop_tool_offered_nudges_and_exhausts_in_fanout_at_max_rounds() {
    // 1. Single stop tool: plain text on round 1 appends user nudge, round 2 stop call succeeds.
    let single_gw = ScriptedChat::new(vec![
        text("I think I am finished."),
        calls(&[("c1", "finish", "{}")]),
    ]);
    let single_src = one_section(
        "tools.offer(tools.adhoc({
           name = 'finish',
           description = 'Finish work',
           stop = true
         }, function()
           return 'completed'
         end))
         messages:user('do work')
         local res = models.loop()
         return res .. '|' .. #messages .. '|' .. messages[2].role .. ':' .. messages[2].content
           .. '|' .. messages[3].role .. ':' .. messages[3].content",
    );
    let single_trace = loop_scenario(single_src).chat(&single_gw).run();
    assert_eq!(
        single_trace.text(),
        "completed|5|assistant:I think I am finished.|user:You must call finish to finish."
    );
    assert_eq!(single_gw.call_count(), 2);

    // 2. Multiple stop tools + post-tool empty stop reply: nudges with both names in Static Set order.
    let multi_gw = ScriptedChat::new(vec![
        calls(&[("c1", "echo", r#"{"value":"ping"}"#)]),
        text_finish("", "stop"),
        calls(&[("c2", "flag_finding", "{}")]),
    ]);
    let multi_src = one_section(
        "tools.offer('tools/echo')
         tools.offer(tools.adhoc({ name = 'pass_test', description = 'Pass', stop = true }, function() return 'passed' end))
         tools.offer(tools.adhoc({ name = 'flag_finding', description = 'Flag', stop = true }, function() return 'flagged' end))
         messages:user('check')
         local res = models.loop()
         return res .. '|' .. messages[5].role .. ':' .. messages[5].content",
    );
    let multi_trace = loop_scenario(multi_src)
        .offer("echo", echo_tool())
        .chat(&multi_gw)
        .run();
    assert_eq!(
        multi_trace.text(),
        "flagged|user:You must call one of: pass_test, flag_finding to finish."
    );

    // 3. Exhaustion in tasks.fanout when model keeps replying in plain text up to max_tool_iterations.
    let fanout_gw = ScriptedChat::new(vec![text("plain reply 1"), text("plain reply 2")]);
    let fanout_src = PromptSource::new()
        .front("max_tool_iterations: 2")
        .section(
            "Main",
            "local results = tasks.fanout('../Worker', { 'arm-1' })
             local r = results[1]
             return tostring(r.ok) .. '|' .. tostring(r.exhausted)
               .. '|' .. tostring(r.text:find('tool loop exhausted', 1, true) ~= nil)",
        )
        .section(
            "Worker",
            "tools.offer(tools.adhoc({ name = 'finish', description = 'Finish', stop = true }, function() return 'done' end))
             messages:user('work on ' .. item)
             models.loop()
             return 'unreachable'",
        )
        .build();
    let fanout_trace = loop_scenario(fanout_src).chat(&fanout_gw).run();
    assert_eq!(fanout_trace.text().trim(), "false|true|true");
    assert_eq!(fanout_gw.call_count(), 2);
}

#[test]
fn handler_raising_inside_stop_tool_aborts_uncommitted_and_follow_up_loop_recovers() {
    let scripted = ScriptedChat::new(vec![
        calls(&[("c1", "flaky", r#"{"fail":true}"#)]),
        calls(&[("c2", "flaky", r#"{"fail":false}"#)]),
    ]);
    let source = one_section(
        "tools.offer(tools.adhoc({
           name = 'flaky',
           description = 'Fails when asked, otherwise stops',
           parameters = { fail = 'boolean' },
           stop = true
         }, function(args)
           if args.fail then
             error('boom inside stop tool')
           end
           return 'recovered cleanly'
         end))
         messages:user('first attempt')
         local ok, err = pcall(models.loop)
         assert(not ok, 'handler error must propagate')
         assert(#messages == 1, 'aborted round must remain uncommitted')
         local res = models.loop()
         return tostring(err) .. '|' .. #messages .. '|' .. res",
    );
    let trace = loop_scenario(source).chat(&scripted).run();
    let out = trace.text();
    assert!(
        out.contains("boom inside stop tool") && out.ends_with("|3|recovered cleanly"),
        "expected clean reset and normal follow-up loop, got: {out}"
    );
    assert_eq!(scripted.call_count(), 2);
}

#[test]
fn follow_up_models_loop_and_next_section_run_cleanly_after_stop_tool() {
    let scripted = ScriptedChat::new(vec![
        calls(&[("c1", "set_intake", r#"{"topic":"rust"}"#)]),
        calls(&[("c2", "set_intake", r#"{"topic":"cargo"}"#)]),
        text("plain section answer"),
    ]);
    let source = prompt(
        "",
        &[
            (
                "First",
                "tools.offer(tools.adhoc({
                   name = 'set_intake',
                   description = 'Record topic',
                   parameters = { topic = 'string' },
                   stop = true
                 }, function(args)
                   return 'topic=' .. args.topic
                 end))
                 messages:user('first turn')
                 local r1 = models.loop()
                 messages:user('second turn')
                 local r2 = models.loop()
                 var.first = r1 .. ',' .. r2 .. '|' .. #messages",
            ),
            (
                "Second",
                "messages:user('plain turn')
                 local r3 = models.loop()
                 assert(r3 == nil)
                 return var.first .. '|' .. messages[#messages].content",
            ),
        ],
    );
    let trace = loop_scenario(source).chat(&scripted).run();
    assert_eq!(
        trace.text(),
        "topic=rust,topic=cargo|6|plain section answer"
    );
    assert_eq!(scripted.call_count(), 3);

    let second_messages = &scripted.requests()[1].messages;
    assert_eq!(second_messages.len(), 4);
    assert_eq!(second_messages[0].role(), MessageRole::User);
    assert_eq!(second_messages[1].role(), MessageRole::Assistant);
    assert_eq!(second_messages[2].role(), MessageRole::Tool);
    assert_eq!(second_messages[2].content(), "topic=rust");
    assert_eq!(second_messages[3].role(), MessageRole::User);
    assert_eq!(second_messages[3].content(), "second turn");
}
