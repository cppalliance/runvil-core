//! A `Chat`, `ToolCall`, or `Timer` effect the caller drops while the
//! run's cancel flag is clear: the chain resumes with the canceled error,
//! which a `pcall` catches so the run continues, and which ends the run
//! as a cancel when nothing catches it. A `Chat` drop is covered for both
//! kinds of round, a nested `models.infer` round and a `models.loop` round.
//! A `Timer` drop is covered for the timed `tasks.join_any` and
//! `tasks.join` waits, and under a run cancel, where the drop wakes no one.

use runvil_context::InferenceResponse;
use runvil_engine_types::cancel::CancelHandle;
use runvil_types::{InferenceRoundId, InferenceRoundOrigin, ThinkingSupport};

use super::*;
use crate::test_support::scenario::{chat_answer, test_model_with};
use crate::test_support::scripted_chat::text;

#[track_caller]
fn bound_run(body: &str, cancel: &CancelHandle) -> StepRig {
    bound_sections(
        &[("Only", &format!("models.use('default')\n{body}"))],
        cancel,
    )
}

#[track_caller]
fn bound_sections(sections: &[(&str, &str)], cancel: &CancelHandle) -> StepRig {
    Scenario::sections(sections)
        .current_model(test_model_with("test-model", 4096, ThinkingSupport::Never))
        .tool(echo_catalog_tool())
        .with_cancel(cancel.clone())
        .into_rig()
}

#[test]
fn a_dropped_chat_or_tool_call_resumes_a_pcall_with_the_canceled_error_and_the_run_continues() {
    let cancel = CancelHandle::new();
    let mut run = bound_run(
        "local chat_ok, chat_err = pcall(models.infer, 'dropped')\n\
         local tool_ok, tool_err = pcall(tools.call, 'tools/echo', { value = 'dropped' })\n\
         local kept = models.infer('kept')\n\
         return tostring(chat_ok) .. ':' .. chat_err.kind .. '|' \
         .. tostring(tool_ok) .. ':' .. tool_err.kind .. '|' .. kept",
        &cancel,
    );
    let chat = run.drop_next();
    assert!(
        matches!(
            &chat,
            (EffectRecord::Chat { round, .. }, AnswerRecord::Dropped) if *round == InferenceRoundId::new(0)
        ),
        "the record holds the round and its dropped answer: {chat:?}"
    );
    let tool = run.drop_next();
    assert!(
        matches!(
            &tool,
            (EffectRecord::ToolCall { alias, .. }, AnswerRecord::Dropped) if alias == "tools/echo"
        ),
        "the record holds the call and its dropped answer: {tool:?}"
    );
    assert!(
        !cancel.is_canceled(),
        "the drops left the run's cancel flag clear"
    );
    let (id, effect) = only_effect(run.step());
    assert!(
        matches!(&effect, Effect::Chat { round, .. } if round.id == InferenceRoundId::new(1)),
        "the run went on to its next round: {effect:?}"
    );
    let completion = InferenceResponse::text("m", "kept").expect("a text result is accepted");
    let model = Box::new(runvil_types::ModelDescriptor::new(
        runvil_types::ModelId::new("test", "m").expect("valid id"),
        "test",
        None,
        None,
    ));
    run.resume(id, EffectAnswer::Chat(Ok((Box::new(completion), model))));
    let (result, events) = run.finish();
    assert_eq!(
        result.expect("a caught drop leaves the run to succeed"),
        "false:canceled|false:canceled|kept"
    );
    assert_eq!(
        reply_turns_in(&events),
        vec![1],
        "the dropped round took no turn, so the answered one is the first"
    );
}

#[test]
fn a_dropped_loop_round_resumes_a_pcall_with_the_canceled_error_and_the_run_continues() {
    let cancel = CancelHandle::new();
    let mut run = bound_run(
        "context:user('asked')\n\
         local loop_ok, loop_err = pcall(models.loop)\n\
         return tostring(loop_ok) .. ':' .. loop_err.kind .. '|' .. models.loop()",
        &cancel,
    );
    let (mut effects, _, _) = run.pending();
    assert_eq!(effects.len(), 1);
    let IssuedEffect { id, effect, .. } = effects.remove(0);
    assert!(
        matches!(
            &effect,
            Effect::Chat { round, .. }
                if *round == InferenceRound { id: InferenceRoundId::new(0), origin: InferenceRoundOrigin::Chat }
        ),
        "the loop's first round is a chat round numbered 0: {effect:?}"
    );
    let records = (effect.to_record(), EffectAnswer::Dropped.to_record());
    run.resume(id, EffectAnswer::Dropped);
    assert!(
        matches!(
            &records,
            (EffectRecord::Chat { round, .. }, AnswerRecord::Dropped) if *round == InferenceRoundId::new(0)
        ),
        "the record holds the loop round and its dropped answer: {records:?}"
    );
    assert!(
        !cancel.is_canceled(),
        "the drop left the run's cancel flag clear"
    );
    let (mut effects, _, _) = run.pending();
    assert_eq!(effects.len(), 1);
    let IssuedEffect { id, effect, .. } = effects.remove(0);
    assert!(
        matches!(
            &effect,
            Effect::Chat { round, .. }
                if *round == InferenceRound { id: InferenceRoundId::new(1), origin: InferenceRoundOrigin::Chat }
        ),
        "the run went on to the next loop's round: {effect:?}"
    );
    let completion = InferenceResponse::text("m", "kept").expect("a text result is accepted");
    let model = Box::new(runvil_types::ModelDescriptor::new(
        runvil_types::ModelId::new("test", "m").expect("valid id"),
        "test",
        None,
        None,
    ));
    run.resume(id, EffectAnswer::Chat(Ok((Box::new(completion), model))));
    let (result, events) = run.finish();
    assert_eq!(
        result.expect("a caught drop leaves the run to succeed"),
        "false:canceled|kept",
        "the dropped round appended nothing, and the answered one appended its reply"
    );
    assert_eq!(
        reply_turns_in(&events),
        vec![1],
        "the dropped round took no turn, so the answered one is the first"
    );
}

#[test]
fn an_uncaught_dropped_chat_or_tool_call_ends_the_run_canceled() {
    for body in [
        "return models.infer('dropped')",
        "context:user('dropped')\nreturn models.loop()",
        "return tools.call('tools/echo', { value = 'dropped' })",
    ] {
        let mut run = bound_run(body, &CancelHandle::new());
        let _ = run.drop_next();
        let result = run.finished();
        assert!(
            matches!(&result, Err(error) if error.is_canceled()),
            "{body}: the canceled error ends the run canceled: {result:?}"
        );
    }
}

#[track_caller]
fn timed_run(main: &str, cancel: &CancelHandle) -> StepRig {
    bound_sections(
        &[
            ("Main", &format!("models.use('default')\n{main}")),
            (
                "Child",
                "models.use('default')\nreturn models.infer('child')",
            ),
        ],
        cancel,
    )
}

fn caught_wait(wait: &str) -> String {
    format!(
        "local t = tasks.spawn('../Child')\n\
         local ok, err = pcall({wait}, {{ t }}, {{ timeout = 30 }})\n\
         local _t, _ok, result = tasks.join_any({{ t }})\n\
         return tostring(ok) .. ':' .. err.kind .. '|' .. result"
    )
}

#[track_caller]
fn parked_wait(run: &mut StepRig) -> (EffectId, EffectId) {
    let (effects, ..) = run.stepped();
    let issued = |kind: fn(&Effect) -> bool| {
        effects
            .iter()
            .find(|issued| kind(&issued.effect))
            .unwrap_or_else(|| panic!("the step issued the timer and the round: {effects:?}"))
            .id
    };
    let timer = issued(|effect| matches!(effect, Effect::Timer { .. }));
    let chat = issued(|effect| matches!(effect, Effect::Chat { .. }));
    assert_eq!(
        effects.len(),
        2,
        "only the timer and the round: {effects:?}"
    );
    (timer, chat)
}

#[test]
fn a_dropped_timer_raises_the_canceled_error_into_a_timed_waits_pcall_and_the_run_continues() {
    for wait in ["tasks.join_any", "tasks.join"] {
        let cancel = CancelHandle::new();
        let mut run = timed_run(&caught_wait(wait), &cancel);
        let (timer, chat) = parked_wait(&mut run);
        run.resume(timer, EffectAnswer::Dropped);
        assert!(
            !cancel.is_canceled(),
            "{wait}: the drop left the run's cancel flag clear"
        );
        let (effects, ..) = run.stepped();
        assert!(
            effects.is_empty(),
            "{wait}: the caught drop issued nothing new: {effects:?}"
        );
        run.resume(chat, chat_answer(&text("child")));
        assert_eq!(
            run.finished()
                .expect("a caught drop leaves the run to succeed"),
            "false:canceled|child"
        );

        let mut run = timed_run(&caught_wait(wait), &CancelHandle::new());
        let (timer, chat) = parked_wait(&mut run);
        run.resume(chat, chat_answer(&text("child")));
        run.resume(timer, EffectAnswer::Dropped);
        assert_eq!(
            run.finished()
                .expect("the drop ended the wait before the child did"),
            "false:canceled|child"
        );
    }
}

#[test]
fn an_uncaught_dropped_timer_ends_the_run_canceled() {
    for wait in ["tasks.join_any", "tasks.join"] {
        let mut run = timed_run(
            &format!(
                "local t = tasks.spawn('../Child')\n\
                 {wait}({{ t }}, {{ timeout = 30 }})\n\
                 return 'waited'"
            ),
            &CancelHandle::new(),
        );
        let (timer, chat) = parked_wait(&mut run);
        run.resume(timer, EffectAnswer::Dropped);
        let (effects, _, withdrawn) = run.stepped();
        assert!(effects.is_empty(), "{wait}: nothing new: {effects:?}");
        assert_eq!(withdrawn, [chat]);
        run.resume(chat, EffectAnswer::Dropped);
        let result = run.finished();
        assert!(
            matches!(&result, Err(error) if error.is_canceled()),
            "{wait}: the canceled error ends the run canceled: {result:?}"
        );
    }
}

#[test]
fn under_a_run_cancel_a_dropped_timer_ends_the_run_canceled_without_resuming_the_wait() {
    let cancel = CancelHandle::new();
    let mut run = timed_run(&caught_wait("tasks.join_any"), &cancel);
    let (timer, chat) = parked_wait(&mut run);
    cancel.cancel();
    run.resume(timer, EffectAnswer::Dropped);
    run.resume(chat, EffectAnswer::Dropped);
    let result = run.finished();
    assert!(
        matches!(&result, Err(error) if error.is_canceled()),
        "the wait's pcall never resumed, so the run did not go on: {result:?}"
    );
}
