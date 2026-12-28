//! Messages steering a running `models.loop`, at the run's boundary.

use runvil_prompt::test_support::prompt;
use runvil_types::{InferenceResponse, ThinkingSupport, ToolCall, ToolOutput};
use runvil_vfs::VfsOutcome;
use serde_json::json;

use super::*;
use crate::test_support::scenario::{chat_answer, pass_through, test_model_with};
use crate::test_support::scripted_chat::text;

const MAIN_LINE: &str = "This message arrived while you were working:";
const TASK_LINE: &str = "The task that started you sent this message while you were working:";

const RECORDS: &str = "local out = {}\n\
     for i = 1, #messages do out[i] = messages[i].role .. ':' .. messages[i].content end\n\
     return table.concat(out, '|')";

fn arrived(line: &str, text: &str) -> String {
    format!("{line}\n\n{text}")
}

fn steered_run(front: &str, sections: &[(&str, &str)], cancel: &CancelHandle) -> StepRig {
    Scenario::new(prompt(front, sections))
        .current_model(test_model_with("test-model", 4096, ThinkingSupport::Never))
        .tool(echo_catalog_tool())
        .with_cancel(cancel.clone())
        .into_rig()
}

fn loop_run(front: &str, body: &str) -> StepRig {
    steered_run(
        front,
        &[("Only", &format!("models.use('default')\n{body}"))],
        &CancelHandle::new(),
    )
}

fn last_sent(effect: &Effect) -> &str {
    let Effect::Chat { messages, .. } = effect else {
        panic!("a model round: {effect:?}");
    };
    messages.last().expect("a round sends a message").content()
}

fn one_call() -> EffectAnswer {
    let call = ToolCall::from_parts("c1", "tools_echo", json!({ "value": "v" }))
        .expect("a scripted call is whole");
    let completion = InferenceResponse::tool_calls("test-model", vec![call])
        .expect("a scripted batch is accepted");
    let model = Box::new(runvil_types::ModelDescriptor::new(
        runvil_types::ModelId::new("test", "test-model").expect("static id"),
        "test",
        None,
        None,
    ));
    EffectAnswer::Chat(Ok((Box::new(completion), model)))
}

#[track_caller]
fn position(events: &[Event], what: &str, wanted: impl Fn(&Event) -> bool) -> usize {
    events
        .iter()
        .position(wanted)
        .unwrap_or_else(|| panic!("the events hold {what}: {events:?}"))
}

#[test]
fn a_message_queued_before_the_first_request_is_appended_before_it_under_the_main_chains_line() {
    let mut run = loop_run(
        "",
        &format!("messages:user('hi')\nmodels.loop()\n{RECORDS}"),
    );
    let _ = run.deliver("queued early".to_owned());
    let pending = run.step_past_renders();
    let (round, effect) = pending.only_round();
    assert!(
        last_sent(effect).ends_with(&arrived(MAIN_LINE, "queued early")),
        "the first request holds the message: {effect:?}"
    );
    run.resume(round, chat_answer(&text("ok")));
    assert_eq!(
        run.finished().expect("the loop returns"),
        format!(
            "user:hi|user:{}|assistant:ok",
            arrived(MAIN_LINE, "queued early")
        )
    );
}

#[test]
fn two_messages_queued_before_one_request_become_two_user_records_each_with_its_arrival_line() {
    let mut run = loop_run(
        "",
        &format!("messages:user('hi')\nmodels.loop()\n{RECORDS}"),
    );
    let _ = run.deliver("one".to_owned());
    let _ = run.deliver("two".to_owned());
    let pending = run.step_past_renders();
    let (round, effect) = pending.only_round();
    assert!(
        last_sent(effect).ends_with(&format!(
            "{}\n\n{}",
            arrived(MAIN_LINE, "one"),
            arrived(MAIN_LINE, "two")
        )),
        "the projection joins the records, each keeping its line: {effect:?}"
    );
    run.resume(round, chat_answer(&text("ok")));
    assert_eq!(
        run.finished().expect("the loop returns"),
        format!(
            "user:hi|user:{}|user:{}|assistant:ok",
            arrived(MAIN_LINE, "one"),
            arrived(MAIN_LINE, "two")
        )
    );
}

#[test]
fn a_message_while_a_request_has_no_answer_withdraws_it_and_the_loop_sends_it_again_holding_it() {
    let mut run = loop_run(
        "max_tool_iterations: 1",
        &format!("messages:user('hi')\nmodels.loop()\n{RECORDS}"),
    );
    let first = run.step_past_renders();
    let (withdrawn, _) = first.only_round();
    let _ = run.deliver("steer".to_owned());
    let second = run.step_past_renders();
    assert_eq!(
        second.withdrawn,
        [withdrawn],
        "the message withdraws the request"
    );
    let (reissued, effect) = second.only_round();
    assert!(
        last_sent(effect).ends_with(&arrived(MAIN_LINE, "steer")),
        "the request goes out again holding the message: {effect:?}"
    );
    run.resume(withdrawn, EffectAnswer::Dropped);
    run.resume(reissued, chat_answer(&text("done")));
    let (result, events) = run.finish();
    assert_eq!(
        result.expect("nothing raises, and a cap of 1 is not spent"),
        format!(
            "user:hi|user:{}|assistant:done",
            arrived(MAIN_LINE, "steer")
        ),
        "nothing of the withdrawn request is in `messages`"
    );
    assert_eq!(
        reply_turns_in(&events),
        [1],
        "the withdrawn request took no turn"
    );
}

#[test]
fn a_message_while_the_final_request_has_no_answer_keeps_the_loop_going() {
    let mut run = loop_run(
        "",
        &format!("messages:user('hi')\nmodels.loop()\n{RECORDS}"),
    );
    let first = run.step_past_renders();
    let (stale, _) = first.only_round();
    let _ = run.deliver("one more thing".to_owned());
    let second = run.step_past_renders();
    let (fresh, _) = second.only_round();
    run.resume(stale, chat_answer(&text("stale reply")));
    run.resume(fresh, chat_answer(&text("fresh reply")));
    let (result, events) = run.finish();
    assert_eq!(
        result.expect("the loop returns after the request it sent again"),
        format!(
            "user:hi|user:{}|assistant:fresh reply",
            arrived(MAIN_LINE, "one more thing")
        ),
        "the reply to the withdrawn request is discarded"
    );
    assert_eq!(reply_turns_in(&events), [1]);
}

#[test]
fn a_message_that_lands_as_the_final_request_answers_makes_the_loop_go_on() {
    let mut run = loop_run(
        "",
        &format!("messages:user('hi')\nmodels.loop()\n{RECORDS}"),
    );
    let first = run.step_past_renders();
    let (round, _) = first.only_round();
    run.resume(round, chat_answer(&text("first")));
    let (mut delivered, message) = run.deliver("late".to_owned());
    delivered.extend(message);
    let second = run.step_past_renders();
    assert!(
        second.withdrawn.is_empty(),
        "the answer applied first, so nothing was withdrawn: {:?}",
        second.withdrawn
    );
    let (next, effect) = second.only_round();
    assert!(
        last_sent(effect).ends_with(&arrived(MAIN_LINE, "late")),
        "the loop reads its inbox before it returns and goes on: {effect:?}"
    );
    run.resume(next, chat_answer(&text("second")));
    let (result, events) = run.finish();
    assert_eq!(
        result.expect("the loop returns"),
        format!(
            "user:hi|assistant:first|user:{}|assistant:second",
            arrived(MAIN_LINE, "late")
        )
    );
    assert_eq!(
        [
            reply_turns_in(&delivered),
            reply_turns_in(&second.events),
            reply_turns_in(&events)
        ]
        .concat(),
        [1, 2],
        "both rounds were answered, so each took a turn"
    );
}

#[test]
fn deliver_returns_the_events_a_resumed_answer_produced_ahead_of_the_message() {
    let mut run = loop_run(
        "",
        &format!("messages:user('hi')\nmodels.loop()\n{RECORDS}"),
    );
    let first = run.step_past_renders();
    let (round, _) = first.only_round();
    run.resume(round, chat_answer(&text("first")));
    let (mut delivered, message) = run.deliver("late".to_owned());
    delivered.extend(message);
    let completed = position(&delivered, "the round's turn", |event| {
        matches!(event, Event::ModelTurnCompleted { .. })
    });
    let replied = position(
        &delivered,
        "the round's reply",
        |event| matches!(event, Event::AssistantReply { text, .. } if text == "first"),
    );
    let message = position(
        &delivered,
        "the message",
        |event| matches!(event, Event::InboxMessage { text, .. } if text == "late"),
    );
    assert!(
        completed < replied && replied < message && message + 1 == delivered.len(),
        "the round's events come first and the message last: {delivered:?}"
    );
    let second = run.step_past_renders();
    let (next, _) = second.only_round();
    run.resume(next, chat_answer(&text("second")));
    let (result, events) = run.finish();
    result.expect("the loop returns");
    let recorded = [first.events, delivered, second.events, events].concat();
    let seqs: Vec<u32> = recorded
        .iter()
        .filter(|event| event.provenance().task == main_task())
        .map(|event| event.provenance().seq)
        .collect();
    assert!(
        seqs.windows(2).all(|pair| pair[0] < pair[1]),
        "task 0's events in record order are in seq order: {seqs:?}"
    );
}

#[test]
fn at_a_spent_round_cap_a_message_that_lands_with_the_final_reply_stays_queued() {
    let mut run = loop_run(
        "max_tool_iterations: 1",
        &format!("messages:user('hi')\nmodels.loop()\n{RECORDS}"),
    );
    let first = run.step_past_renders();
    let (round, _) = first.only_round();
    run.resume(round, chat_answer(&text("reply")));
    let _ = run.deliver("late".to_owned());
    let (result, unread) = run.done();
    assert_eq!(
        result.expect("the loop returns its reply, and nothing raises"),
        "user:hi|assistant:reply",
        "the spent cap leaves the message out of `messages`"
    );
    assert_eq!(unread, ["late"], "the message stays queued, unread");

    let mut run = loop_run(
        "max_tool_iterations: 1",
        "messages:user('hi')\n\
         local ok = pcall(models.loop)\n\
         return tostring(ok) .. '|' .. messages[#messages].content .. '|' .. tasks.receive()",
    );
    let first = run.step_past_renders();
    let (round, _) = first.only_round();
    run.resume(round, chat_answer(&text("reply")));
    let _ = run.deliver("late".to_owned());
    let (result, unread) = run.done();
    assert_eq!(
        result.expect("the next read returns the message at once"),
        "true|reply|late"
    );
    assert!(unread.is_empty(), "{unread:?}");
}

#[test]
fn a_message_while_tool_calls_have_no_answer_withdraws_nothing_and_is_appended_before_the_next_request()
 {
    let mut run = loop_run(
        "",
        &format!("tools.offer('tools/echo')\nmessages:user('hi')\nmodels.loop()\n{RECORDS}"),
    );
    let first = run.step_past_renders();
    let (round, _) = first.only_round();
    run.resume(round, one_call());
    let calls = run.step_past_renders();
    let [(call, Effect::ToolCall { .. })] = calls.effects.as_slice() else {
        panic!("the round's one call is in flight: {:?}", calls.effects);
    };
    let call = *call;
    let _ = run.deliver("mid-tool".to_owned());
    let waiting = run.step_past_renders();
    assert!(
        waiting.effects.is_empty() && waiting.withdrawn.is_empty(),
        "the running call is left alone: {:?} {:?}",
        waiting.effects,
        waiting.withdrawn
    );
    run.resume(
        call,
        EffectAnswer::ToolCall(Ok(ToolOutput::trusted("echoed"))),
    );
    let next = run.step_past_renders();
    assert!(next.withdrawn.is_empty(), "{:?}", next.withdrawn);
    let (round, effect) = next.only_round();
    assert!(
        last_sent(effect).ends_with(&arrived(MAIN_LINE, "mid-tool")),
        "the next request holds the message after the call's result: {effect:?}"
    );
    run.resume(round, chat_answer(&text("done")));
    assert_eq!(
        run.finished().expect("the loop returns"),
        format!(
            "user:hi|assistant:|tool:echoed|user:{}|assistant:done",
            arrived(MAIN_LINE, "mid-tool")
        ),
        "the call kept its real result"
    );
}

#[test]
fn a_message_while_the_render_has_no_answer_withdraws_nothing_and_the_first_request_holds_it() {
    let mut run = loop_run(
        "",
        &format!("tools.offer('tools/echo')\nmessages:user('hi')\nmodels.loop()\n{RECORDS}"),
    );
    let (render, effect) = only_effect(run.step());
    assert!(
        matches!(&effect, Effect::Render { .. }),
        "the first round renders its offers before it goes out: {effect:?}"
    );
    let _ = run.deliver("mid-render".to_owned());
    let waiting = run.step_past_renders();
    assert!(
        waiting.effects.is_empty() && waiting.withdrawn.is_empty(),
        "a render is no model request, so the message waits in the inbox: {:?} {:?}",
        waiting.effects,
        waiting.withdrawn
    );
    run.resume(render, pass_through(&effect));
    let next = run.step_past_renders();
    let (round, effect) = next.only_round();
    assert!(
        last_sent(effect).ends_with(&arrived(MAIN_LINE, "mid-render")),
        "the round the render held goes out holding the message: {effect:?}"
    );
    run.resume(round, chat_answer(&text("done")));
    assert_eq!(
        run.finished().expect("the loop returns"),
        format!(
            "user:hi|user:{}|assistant:done",
            arrived(MAIN_LINE, "mid-render")
        )
    );
}

const STEERED_TASK: &[(&str, &str)] = &[
    (
        "Main",
        "models.use('default')\n\
         local t = tasks.spawn('../Worker')\n\
         store.exists('busy')\n\
         tasks.send(t, 'shorter please')\n\
         local _, _, result = tasks.join_any({ t })\n\
         return result",
    ),
    (
        "Worker",
        "messages:user('write')\nmodels.loop()\nreturn messages[2].content",
    ),
];

#[test]
fn on_a_task_the_arrival_line_is_the_tasks() {
    let mut run = steered_run("", STEERED_TASK, &CancelHandle::new());
    let first = run.step_past_renders();
    let (round, _) = first.only_round();
    let (store, _) = first
        .effects
        .iter()
        .find(|(_, effect)| matches!(effect, Effect::Vfs { .. }))
        .expect("Main waits on its store call");
    run.resume(*store, EffectAnswer::Vfs(Ok(VfsOutcome::Bool(false))));
    let second = run.step_past_renders();
    assert_eq!(
        second.withdrawn,
        [round],
        "the send withdraws Worker's request"
    );
    let (reissued, effect) = second.only_round();
    assert!(last_sent(effect).ends_with(&arrived(TASK_LINE, "shorter please")));
    let worker = spawned(0);
    assert!(
        second.events.iter().any(|event| matches!(
            event,
            Event::InboxMessage { provenance, text, .. }
                if provenance.task == worker && text == "shorter please"
        )),
        "the send is reported under Worker: {:?}",
        second.events
    );
    run.resume(round, EffectAnswer::Dropped);
    run.resume(reissued, chat_answer(&text("done")));
    assert_eq!(
        run.finished()
            .expect("Worker returns the record it appended"),
        arrived(TASK_LINE, "shorter please")
    );
}

#[test]
fn a_message_to_one_task_does_not_withdraw_another_chains_request() {
    let mut run = steered_run(
        "",
        &[
            (
                "Main",
                "models.use('default')\n\
                 local a = tasks.spawn('../A')\n\
                 local b = tasks.spawn('../B')\n\
                 store.exists('busy')\n\
                 tasks.send(a, 'for a')\n\
                 local results = tasks.join({ a, b })\n\
                 return results[1].result .. '|' .. results[2].result",
            ),
            (
                "A",
                "messages:user('a')\nmodels.loop()\nreturn #messages .. ''",
            ),
            (
                "B",
                "messages:user('b')\nmodels.loop()\nreturn #messages .. ''",
            ),
        ],
        &CancelHandle::new(),
    );
    let first = run.step_past_renders();
    let asking = |effects: &[(EffectId, Effect)], user: &str| {
        effects
            .iter()
            .find_map(|(id, effect)| {
                (matches!(effect, Effect::Chat { .. }) && last_sent(effect) == user).then_some(*id)
            })
            .unwrap_or_else(|| panic!("a round asking {user:?}: {effects:?}"))
    };
    let (a, b) = (asking(&first.effects, "a"), asking(&first.effects, "b"));
    let (store, _) = first
        .effects
        .iter()
        .find(|(_, effect)| matches!(effect, Effect::Vfs { .. }))
        .expect("Main waits on its store call");
    let _ = run.deliver("for main".to_owned());
    run.resume(*store, EffectAnswer::Vfs(Ok(VfsOutcome::Bool(false))));
    let second = run.step_past_renders();
    assert_eq!(second.withdrawn, [a], "only A's request is withdrawn");
    let (again, _) = second.only_round();
    run.resume(a, EffectAnswer::Dropped);
    run.resume(again, chat_answer(&text("a done")));
    run.resume(b, chat_answer(&text("b done")));
    let (result, unread) = run.done();
    assert_eq!(
        result.expect("both tasks return"),
        "3|2",
        "A appended the message, and B's request ran untouched"
    );
    assert_eq!(
        unread,
        ["for main"],
        "the main chain's message stays unread"
    );
}

#[test]
fn a_tool_call_answered_dropped_raises_canceled_and_leaves_the_queued_message_in_the_inbox() {
    let mut run = loop_run(
        "",
        "tools.offer('tools/echo')\n\
         messages:user('hi')\n\
         local ok, err = pcall(models.loop)\n\
         return tostring(ok) .. ':' .. err.kind .. '|' .. tasks.receive()",
    );
    let first = run.step_past_renders();
    let (round, _) = first.only_round();
    run.resume(round, one_call());
    let calls = run.step_past_renders();
    let [(call, Effect::ToolCall { .. })] = calls.effects.as_slice() else {
        panic!("the round's one call is in flight: {:?}", calls.effects);
    };
    let _ = run.deliver("kept".to_owned());
    run.resume(*call, EffectAnswer::Dropped);
    assert_eq!(
        run.finished().expect("the pcall catches the stop"),
        "false:canceled|kept",
        "the stop raised at the call site, and the next reader took the message"
    );
}

#[test]
fn a_dropped_request_and_a_message_applied_in_the_same_step_raise_canceled_and_leave_it_queued() {
    for deliver_first in [true, false] {
        let mut run = loop_run(
            "",
            "messages:user('hi')\n\
             local ok, err = pcall(models.loop)\n\
             return tostring(ok) .. ':' .. err.kind .. '|' .. #messages .. '|' .. tasks.receive()",
        );
        let first = run.step_past_renders();
        let (round, _) = first.only_round();
        if deliver_first {
            let _ = run.deliver("kept".to_owned());
            run.resume(round, EffectAnswer::Dropped);
        } else {
            run.resume(round, EffectAnswer::Dropped);
            let _ = run.deliver("kept".to_owned());
        }
        assert_eq!(
            run.finished().expect("the pcall catches the stop"),
            "false:canceled|1|kept",
            "deliver first: {deliver_first}: the stop wins, and the message waits unappended"
        );
    }
}

#[test]
fn a_canceled_run_hands_back_the_messages_its_steered_loop_never_resumed_with() {
    let cancel = CancelHandle::new();
    let mut run = steered_run(
        "",
        &[(
            "Only",
            "models.use('default')\nmessages:user('hi')\nmodels.loop()",
        )],
        &cancel,
    );
    let first = run.step_past_renders();
    let (round, _) = first.only_round();
    let _ = run.deliver("one".to_owned());
    let _ = run.deliver("two".to_owned());
    cancel.cancel();
    let ending = run.step_past_renders();
    assert_eq!(
        ending.withdrawn,
        [round],
        "the round is withdrawn, and the run waits for its answer"
    );
    run.resume(round, EffectAnswer::Dropped);
    let (result, unread) = run.done();
    assert!(
        matches!(&result, Err(error) if error.is_canceled()),
        "{result:?}"
    );
    assert_eq!(
        unread,
        ["one", "two"],
        "the loop never resumed with the message that withdrew its round, so it comes back first"
    );
}
