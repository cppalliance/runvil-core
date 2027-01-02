//! The effect record: every effect kind projects onto a record that
//! round-trips through serde, and the projection drops exactly the live
//! handles. Then the run's boundary with its caller: `Done` waits on
//! outstanding effects, a drop is an answer, and the run is `Send`.

use std::num::NonZeroU32;
use std::sync::Arc;

use runvil_context::SharedItem;
use runvil_engine_types::cancel::CancelHandle;
use runvil_engine_types::event::Event;
use runvil_engine_types::ids::ChainId;
use runvil_prompt::test_support::one_section;
use runvil_types::{
    ErrorCode, InferenceOptions, InferenceRoundId, InferenceRoundOrigin, ModelBinding,
    ModelBindingOptions, ModelControls, SamplingTemperature, ThinkingRequest, ThinkingSupport,
    ToolCaller, ToolDescriptor, ToolId,
};
use runvil_vfs::{VfsOp, VfsOutcome};
use serde_json::json;

use super::*;
use crate::test_support::FnTool;
use crate::test_support::scenario::{
    Scenario, StepRig, TEST_SEED, ended, inbox_messages, inbox_waits, main_task, only_effect,
    only_effect_id, reply_turns_in, round_trip, spawned, spawned_by, test_binding,
};
use crate::test_support::scenario_serial::{
    AnswerRecord, ChatAnswerRecord, EffectRecord, FailureRecord, ToolAnswerRecord,
};

#[path = "run-tests-drops.rs"]
mod drops;
#[path = "run-tests-effect.rs"]
mod effect;
#[path = "run-tests-files.rs"]
mod files;
#[path = "run-tests-inbox.rs"]
mod inbox;
#[path = "run-tests-reply.rs"]
mod reply;
#[path = "run-tests-send.rs"]
mod send;
#[path = "run-tests-start.rs"]
mod start;
#[path = "run-tests-steer.rs"]
mod steer;

/// The params for a run under fixed caller inputs; nothing here reads
/// the seed or `sys.when`.
fn run_params() -> RunParams {
    RunParams::new(TEST_SEED, runvil_types::Timestamp::UNIX_EPOCH)
}

/// The `tools/echo` catalog fixture for boundary runs stepped by hand.
fn echo_catalog_tool() -> FnTool {
    FnTool::new("tools/echo", json!({ "type": "object" }), |_| {
        unreachable!("boundary tests answer tool effects directly")
    })
    .description("Echoes its value.")
}

/// A run of one section whose only Lua block is `body`, Pack-free.
fn run_of(body: &str, params: RunParams) -> Run {
    Scenario::one(body).params(move |_| params).into_run()
}

/// A [`StepRig`] over one section whose Lua block is `body`.
fn rig_of(body: &str) -> StepRig {
    Scenario::one(body).into_rig()
}

/// A [`StepRig`] over `sections`.
fn rig_of_sections(sections: &[(&str, &str)]) -> StepRig {
    Scenario::sections(sections).into_rig()
}

fn binding() -> ModelBinding {
    let binding = test_binding("writer", "A general model for tests", "test-model");
    let info = ModelDescriptor::new(
        binding.id().clone(),
        binding.description(),
        binding.context(),
        ThinkingSupport::Switchable,
    );
    binding.with_catalog_info(info).with_invocation(
        ModelBindingOptions::new()
            .with_temperature(Some(
                SamplingTemperature::new(0.2).expect("0.2 is in range"),
            ))
            .with_max_tokens(NonZeroU32::new(256))
            .with_thinking(Some(false)),
    )
}

#[test]
fn a_chat_effect_records_its_round_alias_messages_tools_and_invocation() {
    let binding = binding();
    let requested = binding.invocation().clone();
    let grab = ToolDescriptor::new("grab", "Grab a value", json!({ "type": "object" }))
        .with_pack("adhoc")
        .with_wire_name("grab");
    let effect = Effect::Chat {
        binding,
        messages: vec![SharedItem::user("ask")].into(),
        after: None,
        tools: vec![Arc::new(grab.clone())],
        round: InferenceRound {
            id: InferenceRoundId::new(3),
            origin: InferenceRoundOrigin::Chat,
        },
        frozen_tools: Some(json!({ "entry": "0.0", "static_set": [grab], "dynamic_set": [] })),
    };
    let record = effect.to_record();
    assert_eq!(
        record,
        EffectRecord::Chat {
            round: InferenceRoundId::new(3),
            alias: "writer".to_owned(),
            after: None,
            keep: 0,
            messages: vec![
                json!({ "role": "user", "blocks": [{ "type": "text", "text": "ask" }] })
            ],
            tools: vec!["grab".to_owned()],
            requested,
            effective: Box::new(InferenceOptions {
                temperature: Some(SamplingTemperature::new(0.2).expect("valid temperature")),
                max_tokens: NonZeroU32::new(256),
                thinking: Some(ThinkingRequest::Disabled),
                ..InferenceOptions::default()
            }),
        }
    );
    assert_eq!(round_trip(&record), record);
    assert_eq!(effect.record(), record.record());
    assert_eq!(effect.record()["Chat"]["thinking"], false);
}

#[test]
fn chat_distinguishes_relative_effort_and_native_controls_from_the_resolved_options() {
    let binding = binding();
    let budget = NonZeroU32::new(1024).expect("positive");
    let info = binding
        .render_info()
        .with_effort_levels(vec!["low".into(), "high".into()])
        .with_controls(ModelControls {
            default_max_tokens: NonZeroU32::new(3072),
            budget_range: Some(budget..=budget),
            budget_below_max_tokens: true,
            effort_with_budget: true,
            ..ModelControls::default()
        });
    let effect = Effect::Chat {
        binding: binding.with_catalog_info(info).with_invocation(
            ModelBindingOptions::new()
                .with_effort("highest")
                .with_thinking_budget(budget),
        ),
        messages: vec![SharedItem::user("review")].into(),
        after: None,
        tools: Vec::new(),
        round: InferenceRound {
            id: InferenceRoundId::new(4),
            origin: InferenceRoundOrigin::Infer,
        },
        frozen_tools: None,
    };
    let wire = effect.record();
    assert_eq!(wire, round_trip(&effect.to_record()).record());
    let chat = &wire["Chat"];
    assert_eq!(chat["effort"], "highest");
    assert_eq!(chat["thinking_budget"], 1024);
    assert_eq!(chat["max_tokens"], json!(null));
    assert_eq!(chat["thinking"], json!(null));
    assert_eq!(
        chat["effective"],
        json!({
            "max_tokens": 3072, "thinking": {"type": "enabled"},
            "effort": "high", "thinking_budget": 1024
        })
    );
}

#[test]
fn a_chat_record_serializes_its_round_and_its_alias_and_no_model() {
    let record = EffectRecord::Chat {
        round: InferenceRoundId::new(3),
        alias: "writer".to_owned(),
        after: None,
        keep: 0,
        messages: Vec::new(),
        tools: Vec::new(),
        requested: ModelBindingOptions::new(),
        effective: Box::default(),
    };
    let wire = record.record();
    assert_eq!(
        wire["Chat"]["round"],
        json!(3),
        "the round is a bare number"
    );
    assert_eq!(wire["Chat"]["alias"], json!("writer"));
    assert_eq!(
        wire["Chat"].get("after"),
        Some(&json!(null)),
        "no earlier round is written as null, not skipped: {wire}"
    );
    assert_eq!(wire["Chat"]["keep"], json!(0));
    assert!(
        wire["Chat"].get("model").is_none(),
        "the record names its slot by alias, not by a model: {wire}"
    );
    assert_eq!(round_trip(&record), record);
}

fn model_origin() -> ToolCallOrigin {
    ToolCallOrigin::new("Only", ToolCaller::Model)
}

#[test]
fn a_tool_call_record_keeps_the_identity_alias_args_and_origin_but_no_stop_flag() {
    let effect = Effect::ToolCall(ToolCallRequest {
        tool: ToolId::parse("tools/echo").expect("a valid id"),
        alias: "echo".to_owned(),
        args: json!({ "value": "hi" }),
        origin: model_origin(),
        model: None,
        survives_stop: true,
    });
    let record = effect.to_record();
    assert_eq!(
        record,
        EffectRecord::ToolCall {
            tool: ToolId::parse("tools/echo").expect("a valid id"),
            alias: "echo".to_owned(),
            args: json!({ "value": "hi" }),
            origin: model_origin(),
        }
    );
    let text = serde_json::to_string(&record.record()).expect("a record serializes");
    assert!(
        !text.contains("survives_stop"),
        "the tool call record holds no stop flag: {text}"
    );
    assert_eq!(round_trip(&record), record);
}

#[test]
fn a_tool_call_record_serializes_its_origin_in_snake_case() {
    let record = EffectRecord::ToolCall {
        tool: ToolId::parse("tools/echo").expect("a valid id"),
        alias: "echo".to_owned(),
        args: json!({}),
        origin: ToolCallOrigin::new("Only", ToolCaller::Script),
    };
    let wire = record.record();
    assert_eq!(
        wire["ToolCall"]["origin"],
        json!({ "section": "Only", "caller": "script" })
    );
    assert_eq!(round_trip(&record), record);
}

#[test]
fn a_store_effect_records_its_store_and_operation_and_drops_the_access_handle() {
    let access = Arc::new(
        runvil_vfs::VfsRef::default()
            .acquire(runvil_vfs::Origin::new("run test fixture"))
            .expect("the stock backend acquires"),
    );
    let effect = Effect::Vfs(VfsRequest {
        asker: VfsAsker::Lua {
            store: ChainId::root().child(2),
        },
        access,
        op: VfsOp::Read {
            path: "notes.md".to_owned(),
            start: Some(1),
            end: None,
        },
    });
    let record = effect.to_record();
    assert_eq!(
        record,
        EffectRecord::Vfs {
            asker: VfsAsker::Lua {
                store: ChainId::root().child(2),
            },
            op: VfsOp::Read {
                path: "notes.md".to_owned(),
                start: Some(1),
                end: None,
            },
        }
    );
    assert_eq!(
        effect.record(),
        json!({
            "Vfs": {
                "store": "0.2",
                "op": { "Read": { "path": "notes.md", "start": 1, "end": null } },
            },
        }),
        "the store is named by the id of the chain it was made for, as text"
    );
    assert_eq!(round_trip(&record), record);
}

#[test]
fn a_timer_effect_records_its_duration_in_seconds() {
    let effect = Effect::Timer {
        duration: std::time::Duration::from_millis(250),
    };
    let record = effect.to_record();
    assert_eq!(record, EffectRecord::Timer { seconds: 0.25 });
    assert_eq!(round_trip(&record), record);
}

const fn assert_send<T: Send>() {}

#[test]
fn a_run_is_send() {
    assert_send::<Run>();
}

#[test]
fn done_is_withheld_while_a_store_effect_is_outstanding_and_delivered_after_dropped() {
    let cancel = CancelHandle::new();
    let mut run = run_of(
        "store.write('notes.md', 'kept')\nreturn 'unreachable'",
        run_params().with_cancel(cancel.clone()),
    );
    let (id, effect) = only_effect(run.step());
    assert!(!run.canceled_in_step());
    assert!(
        matches!(effect, Effect::Vfs(_)),
        "the store call is one store effect: {effect:?}"
    );
    cancel.cancel();
    let step = run.step();
    assert!(run.canceled_in_step());
    let Step::Pending {
        effects, events, ..
    } = step
    else {
        panic!("Done is withheld while the store effect is unanswered, got {step:?}");
    };
    assert!(effects.is_empty(), "a torn-down run issues nothing");
    assert!(
        ended(&events),
        "the run's end boundary is reported: {events:?}"
    );
    run.resume(id, EffectAnswer::Dropped);
    let step = run.step();
    assert!(!run.canceled_in_step());
    let Step::Done { result, .. } = step else {
        panic!("Done follows the last answer, got {step:?}");
    };
    assert!(
        matches!(&result, Err(error) if error.is_canceled()),
        "the canceled run reports as canceled: {result:?}"
    );
}

#[test]
fn a_dropped_answer_resumes_a_waiting_chain_with_the_canceled_error() {
    let mut run = run_of("return store.exists('x')", run_params());
    let (id, effect) = only_effect(run.step());
    assert!(matches!(effect, Effect::Vfs(_)));
    run.resume(id, EffectAnswer::Dropped);
    let step = run.step();
    assert!(!run.canceled_in_step());
    let Step::Done { result, .. } = step else {
        panic!("the dropped store operation ends the run, got {step:?}");
    };
    assert!(
        matches!(&result, Err(error) if error.is_canceled()),
        "the chain resumed with the canceled error and the run reports it: {result:?}"
    );
}

#[test]
fn an_orphaned_effects_real_answer_is_discarded_and_still_counts_as_the_answer() {
    let cancel = CancelHandle::new();
    let mut run = run_of(
        "store.write('notes.md', 'kept')\nreturn 'unreachable'",
        run_params().with_cancel(cancel.clone()),
    );
    let (id, _) = only_effect(run.step());
    cancel.cancel();
    assert!(matches!(run.step(), Step::Pending { .. }));
    run.resume(id, EffectAnswer::Vfs(Ok(VfsOutcome::Unit)));
    assert!(
        matches!(
            run.step(),
            Step::Done { result: Err(error), .. } if error.is_canceled()
        ),
        "Done follows the orphan's answer"
    );
}

#[test]
fn an_answer_for_an_unissued_effect_is_an_internal_error() {
    let mut run = run_of("return store.exists('x')", run_params());
    let (id, _) = only_effect(run.step());
    run.resume(EffectId(id.0 + 99), EffectAnswer::Timer);
    let Step::Pending { events, .. } = run.step() else {
        panic!("the run waits for the orphan's answer");
    };
    assert!(ended(&events));
    run.resume(id, EffectAnswer::Dropped);
    let Step::Done { result, .. } = run.step() else {
        panic!("Done follows the orphan's answer");
    };
    let error = result.expect_err("an unknown id fails the run");
    assert_eq!(error.code, ErrorCode::Internal, "{error:?}");
    let message = error.located_message();
    assert!(
        message.contains("did not issue"),
        "the failure names the unknown id: {message}"
    );
}

#[test]
fn an_answer_of_the_wrong_kind_for_a_pending_effect_fails_loudly() {
    let mut run = run_of("return store.exists('x')", run_params());
    let (id, _) = only_effect(run.step());
    run.resume(id, EffectAnswer::Timer);
    let Step::Done { result, .. } = run.step() else {
        panic!("the mismatch ends the run with nothing outstanding");
    };
    let error = result.expect_err("a wrong-kind answer fails the run");
    assert_eq!(error.code, ErrorCode::Internal, "{error:?}");
    let message = error.located_message();
    assert!(
        message.contains("effect's own kind"),
        "the mismatch is a loud invariant failure: {message}"
    );
}

#[test]
fn a_child_cancel_handles_cancel_is_observed_by_the_instruction_hook() {
    let parent = CancelHandle::new();
    let child = parent.child();
    let mut state = None;
    let source = one_section(
        "local n = 0\nwhile true do\n  n = n + 1\n  if n == 1 then log('looping') end\nend",
    );
    let prompt = Arc::new(
        Prompt::parse(&|_: &str| Ok(source.clone()), "prompt").expect("the run test prompt parses"),
    );
    let mut run = Run::new_for_test(prompt, "{}", run_params().with_cancel(child), |fresh| {
        state = Some(fresh.clone());
        fresh
    });
    let state = state.expect("the run starts over the state it was handed");
    let canceller = std::thread::spawn(move || {
        let mut read = Vec::new();
        while !read
            .iter()
            .any(|event| matches!(event, Event::Lua { message, .. } if message == "looping"))
        {
            read.extend(state.take_events());
            std::thread::yield_now();
        }
        parent.cancel();
    });
    let step = run.step();
    canceller.join().expect("the canceller thread finishes");
    let Step::Done { result, events, .. } = step else {
        panic!("the hook aborts the loop and nothing is outstanding, got {step:?}");
    };
    assert!(
        matches!(&result, Err(error) if error.is_canceled()),
        "{result:?}"
    );
    assert!(ended(&events), "the end boundary is on the final step");
}

#[test]
fn params_without_a_caller_handle_share_their_one_flag_with_the_run() {
    let ctx = run_params();
    let params_flag = ctx.cancel.clone();
    let mut run = run_of("return 'x'", ctx);
    params_flag.cancel();
    let Step::Done { result, .. } = run.step() else {
        panic!("the canceled run has nothing outstanding");
    };
    assert!(
        matches!(&result, Err(error) if error.is_canceled()),
        "the run polls the flag the params minted: {result:?}"
    );
}

#[test]
fn the_step_that_decides_the_run_withdraws_its_outstanding_effect_while_done_is_withheld() {
    let cancel = CancelHandle::new();
    let mut run = run_of(
        "store.write('notes.md', 'kept')\nreturn 'unreachable'",
        run_params().with_cancel(cancel.clone()),
    );
    assert!(!run.decided_for_test(), "a fresh run is undecided");
    let Step::Pending {
        effects, withdrawn, ..
    } = run.step()
    else {
        panic!("the run parks on its store effect");
    };
    let id = only_effect_id(&effects);
    assert!(withdrawn.is_empty(), "a live run withdraws nothing");
    assert!(
        !run.decided_for_test(),
        "a run waiting on an answer is undecided"
    );
    cancel.cancel();
    let Step::Pending {
        effects, withdrawn, ..
    } = run.step()
    else {
        panic!("Done waits on the store effect");
    };
    assert!(effects.is_empty(), "a torn-down run issues nothing");
    assert_eq!(
        withdrawn,
        [id],
        "the deciding step withdraws the store effect, so the caller drops it"
    );
    assert!(run.decided_for_test(), "the run is decided before Done");
    run.resume(id, EffectAnswer::Dropped);
    assert!(matches!(run.step(), Step::Done { .. }));
    assert!(run.decided_for_test(), "a finished run stays decided");
}
