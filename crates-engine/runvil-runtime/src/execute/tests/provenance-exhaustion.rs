//! Shift one task's sequence to the boundary, then drive the usual Run API.

use runvil_engine_types::cancel::CancelHandle;
use runvil_engine_types::ids::ChainId;
use runvil_prompt::test_support::one_section;

use super::*;
use crate::test_support::scenario::{MAIN_PROMPT, TEST_SEED};

fn run_at(source: &str, id: &str, next: u32) -> (Run, CancelHandle) {
    let prompt =
        Prompt::parse(&|_: &str| Ok(source.to_owned()), MAIN_PROMPT).expect("valid prompt");
    let cancel = CancelHandle::new();
    let run = Run::new_for_test(
        Arc::new(prompt),
        "{}",
        RunParams::new(TEST_SEED, runvil_types::Timestamp::UNIX_EPOCH).with_cancel(cancel.clone()),
        |state| {
            state.set_next_stamp(task(id), next);
            state
        },
    );
    (run, cancel)
}

/// The terminal event may arrive through deliver, a withdrawal step, or Done.
#[track_caller]
fn finish_at_limit(
    mut run: Run,
    cancel: &CancelHandle,
    mut events: Vec<Event>,
    expected_root_seq: u32,
    expected_unread: &[&str],
) -> Vec<Event> {
    let Step::Done {
        result,
        events: last,
        unread,
    } = run.step()
    else {
        panic!("exhaustion must leave no more work after all answers arrive");
    };
    assert_eq!(
        result.expect_err("stamp limit").code,
        ErrorCode::StampLimitExceeded
    );
    assert!(
        !run.canceled_in_step(),
        "stamp exhaustion is not caller cancellation"
    );
    assert!(!cancel.is_canceled(), "the caller's flag is independent");
    assert_eq!(unread, expected_unread);
    events.extend(last);
    let (terminal, before) = events.split_last().expect("one terminal report");
    assert!(
        matches!(terminal, Event::RunFailed { provenance, .. } if provenance.task == task("0"))
    );
    assert_eq!(terminal.provenance().seq, expected_root_seq);
    assert!(
        !before.iter().any(|event| matches!(
            event,
            Event::RunFailed { .. } | Event::RunSucceeded { .. } | Event::InboxMessage { .. }
        )),
        "{events:?}"
    );
    for stamps in seqs_by_task(&events).values() {
        assert!(
            stamps.windows(2).all(|pair| pair[0] < pair[1]),
            "{stamps:?}"
        );
    }
    events
}

#[test]
fn rejected_deliveries_before_start_report_one_failure_and_never_start_the_walk() {
    let (mut run, cancel) = run_at(&one_section("return 'done'"), "0", u32::MAX);
    let (mut events, message) = run.deliver("first".into());
    assert!(message.is_none());
    events.extend(message);
    let (more, message) = run.deliver("second".into());
    assert!(message.is_none());
    events.extend(more);
    let events = finish_at_limit(run, &cancel, events, u32::MAX, &["first", "second"]);
    assert_eq!(events.len(), 1, "{events:?}");
}

/// Locate the effect itself without assuming how many events precede it.
fn write_boundary() -> (String, u32) {
    let source = one_section("store.write('note.md', 'hello')\nreturn 'done'");
    let Step::Pending { effects, .. } = run_at(&source, "0", 0).0.step() else {
        panic!("the ordinary write must issue an effect");
    };
    assert_eq!(effects.len(), 1);
    (source, u32::MAX - effects[0].provenance.seq)
}

#[test]
fn an_effect_without_a_stamp_never_reaches_the_caller() {
    let (source, next) = write_boundary();
    let (run, cancel) = run_at(&source, "0", next);
    finish_at_limit(run, &cancel, Vec::new(), u32::MAX, &[]);
}

#[test]
fn a_store_view_error_precedes_a_refused_stamp() {
    let (source, next) = write_boundary();
    let (mut run, cancel) = run_at(&source, "0", next - 1);
    let Step::Pending { effects, .. } = run.step() else {
        panic!("the last ordinary stamp must issue the first store write");
    };
    assert_eq!(effects.len(), 1);
    assert_eq!(effects[0].provenance.seq, u32::MAX - 1);
    let Effect::Vfs { op, asker, .. } = &effects[0].effect else {
        panic!("expected a store effect");
    };
    assert!(matches!(asker, VfsAsker::Lua { store } if *store == ChainId::root()));
    let error = run
        .scheduler_for_test()
        .dispatch_store_past_the_scopes_end_for_test(op.clone())
        .expect_err("the view must fail before another stamp is requested");
    assert_eq!(error.code, ErrorCode::ScopeEnded);
    assert!(!cancel.is_canceled());
}

#[test]
fn a_rejected_delivery_withdraws_the_last_issued_effect_and_waits_for_its_answer() {
    let (source, next) = write_boundary();
    let (mut run, cancel) = run_at(&source, "0", next - 1);
    let Step::Pending {
        effects,
        mut events,
        withdrawn,
        ..
    } = run.step()
    else {
        panic!("one stamp remains for the write");
    };
    assert!(withdrawn.is_empty());
    assert_eq!(effects.len(), 1);
    assert_eq!(effects[0].provenance.seq, u32::MAX - 1);
    let id = effects[0].id;
    let (more, message) = run.deliver("rejected".into());
    assert!(message.is_none());
    events.extend(more);
    let Step::Pending {
        effects,
        events: more,
        withdrawn,
        waiting_for_input,
    } = run.step()
    else {
        panic!("the caller still owes the write's answer");
    };
    assert!(!waiting_for_input);
    assert!(effects.is_empty());
    assert_eq!(withdrawn, [id]);
    events.extend(more);
    run.resume(id, EffectAnswer::Dropped);
    finish_at_limit(run, &cancel, events, u32::MAX, &["rejected"]);
}

#[test]
fn a_success_that_cannot_be_reported_becomes_a_failure() {
    let source = one_section("return 'done'");
    let Step::Done {
        result: Ok(_),
        events,
        ..
    } = run_at(&source, "0", 0).0.step()
    else {
        panic!("the ordinary run succeeds");
    };
    let Some(Event::RunSucceeded { provenance, .. }) = events.last() else {
        panic!("success is the last report");
    };
    let next = u32::MAX - provenance.seq;
    let Step::Done {
        result: Ok(text),
        events: success,
        ..
    } = run_at(&source, "0", next - 1).0.step()
    else {
        panic!("the last ordinary stamp is available for success");
    };
    assert_eq!(text, "done");
    assert!(
        matches!(success.last(), Some(Event::RunSucceeded { provenance, .. }) if provenance.seq == u32::MAX - 1)
    );

    let (run, cancel) = run_at(&source, "0", next);
    let failed = finish_at_limit(run, &cancel, Vec::new(), u32::MAX, &[]);
    assert_eq!(failed.len(), events.len());
}

#[test]
fn a_child_log_can_exhaust_the_run_but_only_the_root_reports_failure() {
    let source = sections_prompt(&[
        (
            "Main",
            "local t = tasks.spawn('../Child')\ntasks.join_any({t})\nreturn 'done'",
        ),
        ("Child", "log('hello')\nreturn 'child'"),
    ]);
    let Step::Done {
        result: Ok(_),
        events,
        ..
    } = run_at(&source, "0", 0).0.step()
    else {
        panic!("the ordinary child logs and returns");
    };
    let log_index = events
        .iter()
        .position(|event| matches!(event, Event::Lua { .. }))
        .expect("child log");
    let log = &events[log_index];
    assert_eq!(log.provenance().task, task("0.0"));
    let root_seq = seqs_by_task(&events[..log_index])[&task("0")]
        .last()
        .expect("root spawned the child")
        + 1;
    let (run, cancel) = run_at(&source, "0.0", u32::MAX - log.provenance().seq);
    let events = finish_at_limit(run, &cancel, Vec::new(), root_seq, &[]);
    assert_eq!(events.len(), log_index + 1);
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, Event::Lua { .. }))
    );
}

#[test]
fn caller_cancellation_whose_teardown_exhausts_stamps_stays_canceled_in_step() {
    // Leave stamps for RunStarted, SectionStarted, and LuaChunkStarted so the
    // loop runs with an open sink, then hit u32::MAX during teardown.
    let prompt = Prompt::parse(&|_: &str| Ok(one_section("while true do end")), MAIN_PROMPT)
        .expect("valid prompt");
    let cancel = CancelHandle::new();
    let mut state = None;
    let mut run = Run::new_for_test(
        Arc::new(prompt),
        "{}",
        RunParams::new(TEST_SEED, runvil_types::Timestamp::UNIX_EPOCH).with_cancel(cancel.clone()),
        |fresh| {
            fresh.set_next_stamp(task("0"), u32::MAX - 3);
            state = Some(fresh.clone());
            fresh
        },
    );
    let state = state.expect("the run starts over the state it was handed");
    let stopper = std::thread::spawn({
        let cancel = cancel.clone();
        move || {
            let mut read = Vec::new();
            while !read
                .iter()
                .any(|event| matches!(event, Event::SectionStarted { .. }))
            {
                read.extend(state.take_events());
                std::thread::yield_now();
            }
            cancel.cancel();
        }
    });
    let Step::Done { result, .. } = run.step() else {
        panic!("the single-chain loop ends in one step");
    };
    stopper.join().unwrap();
    assert_eq!(result.unwrap_err().code, ErrorCode::StampLimitExceeded);
    assert!(
        run.canceled_in_step(),
        "teardown stamp exhaustion must not erase caller cancellation"
    );
}
