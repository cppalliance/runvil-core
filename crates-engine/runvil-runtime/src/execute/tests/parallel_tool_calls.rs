//! A round's catalog tool calls run in parallel: the loop sends every
//! unanswered call as one batch, the scheduler issues each catalog call in
//! the same step and answers once every issued call has landed, and the
//! records append in call order. An adhoc tool stops the batch and runs
//! alone between its neighbors, as a call to a tool that changes files
//! does, and a task canceled while parked on a
//! batch orphans every call in it and lists each in the step's
//! `withdrawn`, where the step that decides the run lists every effect
//! still outstanding. Each test steps a `Run`
//! by hand, so it sees exactly what each step issued and withdrew, and
//! answers each section's render with its tools unchanged.

use runvil_context::InferenceResponse;
use runvil_engine_types::event::Event;
use runvil_prompt::test_support::one_section;
use runvil_types::{InferenceRoundOrigin, ToolCall};

use super::fixtures::echo_tool;
use super::models_loop::loop_scenario;
use super::*;
use crate::execute::run::{Effect, EffectAnswer, EffectId, IssuedEffect, Step};
use crate::test_support::scenario::{chat_answer, only_effect, pass_through, text_of};

/// The effects one step issued, in issue order, and the events it
/// reported. Panics when the run is over.
fn pending(step: Step) -> (Vec<(EffectId, Effect)>, Vec<Event>) {
    let (effects, events) = match step {
        Step::Pending {
            effects, events, ..
        } => (effects, events),
        other @ Step::Done { .. } => panic!("the run is still going: {other:?}"),
    };
    let effects = effects
        .into_iter()
        .map(|issued| (issued.id, issued.effect))
        .collect();
    (effects, events)
}

/// Steps the run, answering each render a step issues with its tools
/// unchanged and stepping again until a step issues none, and returns
/// every other effect those steps issued, in issue order, beside every
/// call they withdrew. Panics when the run is over.
fn step_past_renders(run: &mut Run) -> (Vec<(EffectId, Effect)>, Vec<EffectId>) {
    let (mut effects, mut withdrawn) = (Vec::new(), Vec::new());
    loop {
        let Step::Pending {
            effects: issued,
            withdrawn: dropped,
            ..
        } = run.step()
        else {
            panic!("the run is still going");
        };
        withdrawn.extend(dropped);
        let mut rendered = false;
        for IssuedEffect { id, effect, .. } in issued {
            if matches!(effect, Effect::Render { .. }) {
                run.resume(id, pass_through(&effect));
                rendered = true;
            } else if let Effect::Models(query) = &effect {
                let info = super::models_loop::loop_models()
                    .binding("default")
                    .expect("default")
                    .render_info();
                let answer = match query {
                    crate::execute::ModelQuery::List { .. } => {
                        crate::execute::ModelQueryAnswer::List(vec![info])
                    }
                    crate::execute::ModelQuery::Resolve { .. } => {
                        crate::execute::ModelQueryAnswer::Resolved(Some(Box::new(info)))
                    }
                };
                run.resume(id, EffectAnswer::Models(answer));
                rendered = true;
            } else {
                effects.push((id, effect));
            }
        }
        if !rendered {
            return (effects, withdrawn);
        }
    }
}

/// Steps `run` past any `Effect::Models` queries, returning the step's
/// remaining effects and events.
fn pending_run(run: &mut Run) -> (Vec<(EffectId, Effect)>, Vec<Event>) {
    let mut all_events = Vec::new();
    let mut all_effects = Vec::new();
    loop {
        let (effects, events) = pending(run.step());
        all_events.extend(events);
        let mut answered = false;
        for (id, effect) in effects {
            if let Effect::Models(query) = &effect {
                let info = super::models_loop::loop_models()
                    .binding("default")
                    .expect("default")
                    .render_info();
                let answer = match query {
                    crate::execute::ModelQuery::List { .. } => {
                        crate::execute::ModelQueryAnswer::List(vec![info])
                    }
                    crate::execute::ModelQuery::Resolve { .. } => {
                        crate::execute::ModelQueryAnswer::Resolved(Some(Box::new(info)))
                    }
                };
                run.resume(id, EffectAnswer::Models(answer));
                answered = true;
            } else {
                all_effects.push((id, effect));
            }
        }
        if !answered {
            return (all_effects, all_events);
        }
    }
}

/// A round requesting every `(id, name, arguments)` call, in order.
fn calls_reply(calls: &[(&str, &str, Value)]) -> EffectAnswer {
    let calls = calls
        .iter()
        .map(|(id, name, arguments)| {
            ToolCall::from_parts(*id, *name, arguments.clone()).expect("a scripted call is whole")
        })
        .collect();
    let completion = InferenceResponse::tool_calls("test-model", calls)
        .expect("a scripted model batch is accepted");
    let model = Box::new(runvil_types::ModelDescriptor::new(
        runvil_types::ModelId::new("test", "test-model").expect("static id"),
        "test",
        None,
        None,
    ));
    EffectAnswer::Chat(Ok((Box::new(completion), model)))
}

/// A tool call's trusted answer `text`.
fn tool_text(text: &str) -> EffectAnswer {
    EffectAnswer::ToolCall(Ok(ToolOutput::trusted(text)))
}

/// The `value` argument of a `ToolCall` effect, which names the call in
/// these tests.
fn call_value(effect: &Effect) -> &str {
    match effect {
        Effect::ToolCall { args, .. } => args["value"].as_str().expect("the call names its value"),
        other => panic!("a tool call: {other:?}"),
    }
}

/// The tool messages of a `Chat` effect's request, in order.
fn tool_messages(effect: &Effect) -> Vec<String> {
    let messages = match effect {
        Effect::Chat { messages, .. } => messages,
        other => panic!("a model round: {other:?}"),
    };
    messages
        .iter()
        .filter(|message| message.role() == MessageRole::Tool)
        .enumerate()
        .map(|(i, message)| {
            let id = format!("c{}", i + 1);
            assert_eq!(
                message,
                &runvil_context::SharedItem::tool(&id, message.content())
            );
            message.content().to_owned()
        })
        .collect()
}

#[test]
fn a_rounds_catalog_calls_are_issued_in_one_step_and_append_in_call_order() {
    let md = one_section(
        "tools.offer('tools/echo')\n\
         context:user('echo twice')\n\
         return models.loop()",
    );
    let mut run = loop_scenario(md).offer("echo", echo_tool()).into_run();
    let mut events = Vec::new();
    let (mut effects, _) = step_past_renders(&mut run);
    assert_eq!(effects.len(), 1);
    let (round, _) = effects.remove(0);
    run.resume(
        round,
        calls_reply(&[
            ("c1", "echo", json!({ "value": "one" })),
            ("c2", "echo", json!({ "value": "two" })),
        ]),
    );
    let (calls, step_events) = pending(run.step());
    events.extend(step_events);
    let values: Vec<&str> = calls.iter().map(|(_, effect)| call_value(effect)).collect();
    assert_eq!(
        values,
        ["one", "two"],
        "both calls issue in one step, c1 first"
    );
    run.resume(calls[1].0, tool_text("second"));
    let (issued, step_events) = pending(run.step());
    events.extend(step_events);
    assert!(
        issued.is_empty(),
        "the loop waits for c1 before it goes on: {issued:?}"
    );
    run.resume(calls[0].0, tool_text("first"));
    let (next, step_events) = pending_run(&mut run);
    events.extend(step_events);
    assert_eq!(next.len(), 1, "the next round is the one effect: {next:?}");
    assert_eq!(
        tool_messages(&next[0].1),
        ["first", "second"],
        "the records hold c1's result before c2's"
    );
    run.resume(next[0].0, chat_answer(&text("done")));
    let result = match run.step() {
        Step::Done { result, .. } => result,
        other @ Step::Pending { .. } => panic!("the reply ends the section: {other:?}"),
    };
    assert_eq!(text_of(result), "done");
    let batch_turn = events
        .iter()
        .find_map(|event| match event {
            Event::AssistantToolCalls { turn, .. } => Some(*turn),
            _ => None,
        })
        .expect("the round reports its batch");
    let mut results: Vec<(&str, u32)> = events
        .iter()
        .filter_map(|event| match event {
            Event::ToolResult {
                turn, tool_call_id, ..
            } => Some((tool_call_id.as_str(), *turn)),
            _ => None,
        })
        .collect();
    results.sort_unstable();
    assert_eq!(results, [("c1", batch_turn), ("c2", batch_turn)]);
}

#[test]
fn a_failed_batch_waits_for_the_earlier_call() {
    let md = one_section(
        "tools.offer('tools/echo')
         context:user('two calls')
         local ok, err = pcall(models.loop)
         assert(not ok)
         return err.code",
    );
    let mut run = loop_scenario(md).offer("echo", echo_tool()).into_run();
    let (mut effects, _) = step_past_renders(&mut run);
    assert_eq!(effects.len(), 1);
    let (round, _) = effects.remove(0);
    run.resume(
        round,
        calls_reply(&[
            ("c1", "echo", json!({ "value": "one" })),
            ("c2", "echo", json!({ "value": "two" })),
        ]),
    );
    let (calls, _) = pending(run.step());
    assert_eq!(calls.len(), 2);
    let failure = runvil_types::Error::from_text(runvil_types::ErrorCode::Internal, "failed");
    run.resume(calls[1].0, EffectAnswer::ToolCall(Err(failure)));
    assert!(pending(run.step()).0.is_empty());
    run.resume(calls[0].0, tool_text("first"));
    let Step::Done { result, .. } = run.step() else {
        panic!("the failed slot needs no further reply");
    };
    assert_eq!(text_of(result), "internal");
}

#[test]
fn adhoc_calls_run_alone_between_their_neighbors() {
    let md = one_section(
        "tools.offer('tools/echo')\n\
         tools.offer(tools.adhoc({ name = 'grab', description = 'Local grab', parameters = { value = 'string' } }, function(args)\n\
           return 'grabbed ' .. args.value\n\
         end))\n\
         context:user('use them all')\n\
         return models.loop()",
    );
    let mut run = loop_scenario(md).offer("echo", echo_tool()).into_run();
    let (mut effects, _) = step_past_renders(&mut run);
    assert_eq!(effects.len(), 1);
    let (round, _) = effects.remove(0);
    run.resume(
        round,
        calls_reply(&[
            ("c1", "echo", json!({ "value": "a" })),
            ("c2", "grab", json!({ "value": "b" })),
            ("c3", "grab", json!({ "value": "c" })),
            ("c4", "echo", json!({ "value": "d" })),
        ]),
    );
    let (first, effect) = only_effect(run.step());
    assert_eq!(
        call_value(&effect),
        "a",
        "the batch stops before the adhoc call"
    );
    run.resume(first, tool_text("echoed a"));
    let (last, effect) = only_effect(run.step());
    assert_eq!(
        call_value(&effect),
        "d",
        "both grab calls answer on the driver thread, then c4 issues"
    );
    run.resume(last, tool_text("echoed d"));
    let (mut effects, _) = pending_run(&mut run);
    assert_eq!(effects.len(), 1);
    let (next, effect) = effects.remove(0);
    assert_eq!(
        tool_messages(&effect),
        ["echoed a", "grabbed b", "grabbed c", "echoed d"],
        "all four results reach the round"
    );
    run.resume(next, chat_answer(&text("done")));
    let result = match run.step() {
        Step::Done { result, .. } => result,
        other @ Step::Pending { .. } => panic!("the reply ends the section: {other:?}"),
    };
    assert_eq!(text_of(result), "done");
}

#[test]
fn canceling_a_task_parked_on_a_batch_orphans_every_call() {
    let md = "---\nname: loop\ndescription: d\nrunvil: 0\n---\n\n\
              ## Main\n\n```lua\n\
              local t = tasks.spawn('../Child')\n\
              models.infer('wait')\n\
              tasks.cancel(t)\n\
              models.infer('linger')\n\
              return 'canceled'\n```\n\n\
              ## Child\n\n```lua\n\
              tools.offer('tools/echo')\n\
              context:user('go')\n\
              models.loop()\n\
              return 'child done'\n```\n";
    let mut run = loop_scenario(md).offer("echo", echo_tool()).into_run();
    let (rounds, _) = step_past_renders(&mut run);
    let origin = |wanted: InferenceRoundOrigin| {
        rounds
            .iter()
            .find_map(|(id, effect)| match effect {
                Effect::Chat { round, .. } if round.origin == wanted => Some(*id),
                _ => None,
            })
            .unwrap_or_else(|| panic!("a {wanted:?} round: {rounds:?}"))
    };
    let (infer, round) = (
        origin(InferenceRoundOrigin::Infer),
        origin(InferenceRoundOrigin::Chat),
    );
    run.resume(
        round,
        calls_reply(&[
            ("c1", "echo", json!({ "value": "one" })),
            ("c2", "echo", json!({ "value": "two" })),
        ]),
    );
    let (calls, _) = pending(run.step());
    assert_eq!(calls.len(), 2, "both calls are in flight: {calls:?}");
    run.resume(infer, chat_answer(&text("go")));
    // Main outlives the cancel, so a call the cancel left pending would
    // land on Child's cleared batch instead of in the run's teardown.
    let (linger, effect) = only_effect(run.step());
    assert!(
        matches!(&effect, Effect::Chat { round, .. } if round.origin == InferenceRoundOrigin::Infer),
        "the cancel issues only Main's next round: {effect:?}"
    );
    for (id, _) in &calls {
        run.resume(*id, tool_text("late"));
    }
    let (issued, _) = pending(run.step());
    assert!(issued.is_empty(), "both orphans are discarded: {issued:?}");
    run.resume(linger, chat_answer(&text("done")));
    let result = match run.step() {
        Step::Done { result, .. } => result,
        other @ Step::Pending { .. } => panic!("Main's second round ends the run: {other:?}"),
    };
    assert_eq!(text_of(result), "canceled");
}

#[path = "parallel_tool_calls-changes.rs"]
mod changes;
#[path = "parallel_tool_calls-withdrawn.rs"]
mod withdrawn;
