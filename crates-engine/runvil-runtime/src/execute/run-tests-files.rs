//! A tool's file requests at the run's boundary: `Run::request_file`
//! issues each one as a `Vfs` effect whose asker is the open tool call,
//! under the task that made the call and with the call's own access, and
//! the next step returns it ahead of the effects that step issues.

use runvil_engine_types::ids::Provenance;
use runvil_types::ToolOutput;
use runvil_vfs::{Access, Origin, VfsError, VfsRef};

use super::*;
use crate::execute::LiveWork;

#[track_caller]
fn files_run(sections: &[(&str, &str)], vfs: &VfsRef) -> StepRig {
    Scenario::sections(sections)
        .tool(echo_catalog_tool().changes_files())
        .vfs(vfs.clone())
        .into_rig()
}

#[track_caller]
fn one_call_run(vfs: &VfsRef) -> StepRig {
    files_run(&[("Only", "return tools.call('tools/echo', {})")], vfs)
}

#[track_caller]
fn worker_run(after: &str, vfs: &VfsRef) -> StepRig {
    let main = format!("local t = tasks.spawn('../Worker')\nstore.exists('one')\n{after}");
    files_run(
        &[
            ("Main", &main),
            ("Worker", "return tools.call('tools/echo', {})"),
        ],
        vfs,
    )
}

fn write(path: &str, text: &str) -> VfsOp {
    VfsOp::Write {
        path: path.to_owned(),
        contents: text.as_bytes().to_vec(),
    }
}

#[track_caller]
fn tool_call(effects: &[IssuedEffect]) -> (EffectId, Provenance) {
    effects
        .iter()
        .find_map(|issued| match &issued.effect {
            Effect::ToolCall(_) => Some((issued.id, issued.provenance.clone())),
            _ => None,
        })
        .unwrap_or_else(|| panic!("the step issued a tool call: {effects:?}"))
}

#[track_caller]
fn file_access(issued: &IssuedEffect) -> &Arc<Access> {
    match &issued.effect {
        Effect::Vfs(file) if matches!(file.asker, VfsAsker::Tool { .. }) => &file.access,
        other => panic!("the effect is a tool's file effect: {other:?}"),
    }
}

#[track_caller]
fn prepare_file(run: &Run, issued: IssuedEffect) -> (EffectId, VfsRequest) {
    let Effect::Vfs(file) = &issued.effect else {
        panic!("expected a file request: {issued:?}");
    };
    let asker = file.asker.clone();
    let op = file.op.clone();
    let access = Arc::clone(&file.access);
    let (id, _, work) = run.prepare_live(issued).unwrap().into_parts();
    let LiveWork::Vfs(file) = work else {
        panic!("expected live file work: {work:?}");
    };
    assert_eq!(file.asker, asker);
    assert_eq!(file.op, op);
    assert!(Arc::ptr_eq(&file.access, &access));
    (id, file)
}

#[track_caller]
fn store_call(effects: &[IssuedEffect]) -> EffectId {
    effects
        .iter()
        .find_map(|issued| match &issued.effect {
            Effect::Vfs(file) if matches!(file.asker, VfsAsker::Lua { .. }) => Some(issued.id),
            _ => None,
        })
        .unwrap_or_else(|| panic!("the step issued a store call: {effects:?}"))
}

fn echoed(text: &str) -> EffectAnswer {
    EffectAnswer::ToolCall(Ok(ToolOutput::trusted(text)))
}

fn absent() -> EffectAnswer {
    EffectAnswer::Vfs(Ok(VfsOutcome::Bool(false)))
}

#[track_caller]
fn assert_internal(error: &Error, phrase: &str) {
    assert_eq!(error.code, ErrorCode::Internal, "{error:?}");
    let message = error.located_message();
    assert!(message.contains(phrase), "{message}");
}

#[test]
fn preparing_a_store_request_rejects_a_tool_asker_or_a_different_operation_kind() {
    for change_asker in [true, false] {
        let mut run = rig_of("return store.exists('x')");
        let [mut issued]: [_; 1] = run.stepped().0.try_into().unwrap();
        let id = issued.id;
        let Effect::Vfs(file) = &mut issued.effect else {
            panic!("expected a store request");
        };
        if change_asker {
            file.asker = VfsAsker::Tool { call: id };
        } else {
            file.op = write("x", "changed");
        }
        let error = run.prepare_live(issued).unwrap_err();
        assert_eq!(error.code, ErrorCode::InvalidValue, "{error}");
        run.assert_still_waiting();
        run.resume(id, EffectAnswer::Dropped);
        assert!(run.finished().unwrap_err().is_canceled());
    }
}

#[test]
fn undeclared_mutations_leave_the_same_tool_call_open_for_reading() {
    let mut run = Scenario::one("return tools.call('tools/echo', {})")
        .tool(echo_catalog_tool())
        .into_rig();
    let (effects, ..) = run.stepped();
    let (call, ..) = tool_call(&effects);
    let source = "/δ.md";
    for op in [
        write(source, "x"),
        VfsOp::Rename {
            from: source.to_owned(),
            to: "/other.md".to_owned(),
        },
        VfsOp::Copy {
            from: source.to_owned(),
            to: "/copy.md".to_owned(),
        },
    ] {
        assert_eq!(
            run.request_file(call, op),
            Err(VfsError::PermissionDenied {
                path: source.to_owned(),
                reason: "tool does not declare changes_files".to_owned(),
            })
        );
    }

    let read = VfsOp::Exists {
        path: source.to_owned(),
    };
    let issued_id = run
        .request_file(call, read.clone())
        .expect("a read needs no changes_files declaration")
        .expect("an open call issues a file effect");
    let [issued]: [_; 1] = run.stepped().0.try_into().unwrap();
    let (id, file) = prepare_file(&run, issued);
    assert_eq!(id, issued_id);
    assert_eq!(file.asker, VfsAsker::Tool { call });
    assert_eq!(file.op, read);
    run.resume(id, EffectAnswer::Dropped);
    run.assert_still_waiting();
    run.resume(call, echoed("ok"));
    assert_eq!(run.finished().as_deref(), Ok("ok"));
}

#[test]
fn a_file_request_is_issued_as_a_vfs_effect_that_names_the_call_and_the_call_stays_open()
-> Result<(), VfsError> {
    let vfs = VfsRef::default();
    let mut run = one_call_run(&vfs);
    let (effects, ..) = run.stepped();
    let (call, made_by) = tool_call(&effects);

    let op = write("/note.md", "from the tool");
    let issued_id = run
        .request_file(call, op.clone())
        .expect("request accepted")
        .expect("open call returns its file effect id");
    let (effects, events, withdrawn) = run.stepped();
    let [issued]: [_; 1] = effects.try_into().unwrap();
    assert_eq!(
        issued.provenance.task, made_by.task,
        "the effect is stamped under the task that made the call"
    );
    assert!(issued.provenance.seq > made_by.seq, "{issued:?}");
    assert!(events.is_empty() && withdrawn.is_empty());

    let (id, file) = prepare_file(&run, issued);
    assert_eq!(id, issued_id);
    assert_eq!(file.asker, VfsAsker::Tool { call });
    assert_eq!(file.op, op);
    let outcome = file.access.perform(&file.op)?;
    assert_eq!(outcome, VfsOutcome::Unit);
    run.resume(id, EffectAnswer::VfsReceipt(Ok(VfsReceipt::of(&outcome))));
    run.assert_still_waiting();

    run.resume(call, echoed("echoed"));
    assert_eq!(run.finished().as_deref(), Ok("echoed"));
    let after = vfs.acquire(Origin::new("the caller's own access"))?;
    assert_eq!(after.read_string("/note.md")?, "from the tool");
    Ok(())
}

#[test]
fn the_answer_to_a_tools_file_effect_resumes_no_chain_whether_a_failure_or_a_drop() {
    let mut run = one_call_run(&VfsRef::default());
    let (effects, ..) = run.stepped();
    let (call, ..) = tool_call(&effects);
    for path in ["/a.md", "/b.md", "/c.md"] {
        run.request_file(call, write(path, "x"))
            .expect("request accepted");
    }
    let (effects, ..) = run.stepped();
    let [first, second, third] = effects.as_slice() else {
        panic!("each request is one effect, in request order: {effects:?}");
    };
    let identity = file_access(first).id();
    assert!(
        file_access(second).id() == identity && file_access(third).id() == identity,
        "every request of one call runs under the call's one identity"
    );
    let conflict = VfsError::Conflict {
        path: "/a.md".to_owned(),
        detail: "two identities claimed /a.md".to_owned(),
    };
    run.resume(first.id, EffectAnswer::VfsReceipt(Err(conflict)));
    run.assert_still_waiting();
    run.resume(second.id, EffectAnswer::Dropped);
    run.assert_still_waiting();
    let missing = VfsError::NotFound {
        path: "/c.md".to_owned(),
    };
    run.resume(third.id, EffectAnswer::VfsReceipt(Err(missing)));
    run.assert_still_waiting();

    run.resume(call, echoed("the call still answers"));
    assert_eq!(
        run.finished().as_deref(),
        Ok("the call still answers"),
        "no answer to a file effect ended or resumed the run"
    );
}

#[test]
fn a_file_effect_goes_out_ahead_of_the_effects_its_step_issues() {
    let mut run = worker_run(
        "store.exists('two')\n\
         local _task, _ok, result = tasks.join_any({ t })\n\
         return result",
        &VfsRef::default(),
    );
    let (effects, ..) = run.stepped();
    let (call, made_by) = tool_call(&effects);
    let first_store = store_call(&effects);

    run.request_file(call, write("/note.md", "x"))
        .expect("request accepted");
    run.resume(first_store, absent());
    let (effects, ..) = run.stepped();
    let [file, store]: [_; 2] = effects.try_into().unwrap();
    assert_eq!(file.provenance.task, made_by.task);
    assert_ne!(file.provenance.task, store.provenance.task);
    let (file_id, file) = prepare_file(&run, file);
    let (store_id, store) = prepare_file(&run, store);
    assert_eq!(file.asker, VfsAsker::Tool { call });
    assert!(matches!(store.asker, VfsAsker::Lua { .. }));

    run.resume(file_id, EffectAnswer::VfsReceipt(Ok(VfsReceipt::Done)));
    run.resume(store_id, absent());
    let (effects, _, withdrawn) = run.stepped();
    assert!(effects.is_empty() && withdrawn.is_empty());
    run.resume(call, echoed("echoed"));
    assert_eq!(run.finished().as_deref(), Ok("echoed"));
}

#[test]
fn a_file_request_for_a_call_whose_chain_stopped_waiting_is_discarded() {
    let mut run = worker_run(
        "tasks.cancel(t)\n\
         tasks.join_any({ t })\n\
         store.exists('two')\n\
         return 'main done'",
        &VfsRef::default(),
    );
    let (effects, ..) = run.stepped();
    let (call, ..) = tool_call(&effects);
    run.resume(store_call(&effects), absent());
    let (effects, _, withdrawn) = run.stepped();
    assert_eq!(withdrawn, [call]);
    let second_store = store_call(&effects);

    assert_eq!(
        run.request_file(call, write("/late.md", "x")),
        Ok(None),
        "a withdrawn call issues no file effect"
    );
    run.assert_still_waiting();

    run.resume(call, EffectAnswer::Dropped);
    run.resume(second_store, absent());
    assert_eq!(run.finished().as_deref(), Ok("main done"));
}

#[test]
fn a_file_request_that_names_a_withdrawn_effect_that_is_no_tool_call_is_discarded() {
    let mut run = worker_run(
        "tasks.cancel(t)\n\
         tasks.join_any({ t })\n\
         store.exists('two')\n\
         return 'main done'",
        &VfsRef::default(),
    );
    let (effects, ..) = run.stepped();
    let (call, ..) = tool_call(&effects);
    let store = store_call(&effects);
    run.request_file(call, write("/note.md", "x"))
        .expect("request accepted");
    let (file, _) = only_effect(run.step());
    run.resume(store, absent());
    let (effects, _, withdrawn) = run.stepped();
    assert_eq!(withdrawn, [call, file]);
    let second_store = store_call(&effects);

    assert_eq!(
        run.request_file(file, write("/late.md", "x")),
        Ok(None),
        "a withdrawn non-tool effect issues no file effect"
    );
    run.assert_still_waiting();

    run.resume(call, EffectAnswer::Dropped);
    run.resume(file, EffectAnswer::Dropped);
    run.resume(second_store, absent());
    assert_eq!(run.finished().as_deref(), Ok("main done"));
}

#[track_caller]
fn assert_ended_as_no_call(run: &mut StepRig, outstanding: EffectId) {
    let (effects, events, withdrawn) = run.stepped();
    assert!(effects.is_empty(), "no effect is issued: {effects:?}");
    assert!(ended(&events), "the request ended the run: {events:?}");
    assert_eq!(withdrawn, [outstanding]);
    run.resume(outstanding, EffectAnswer::Dropped);
    let error = run.finished().expect_err("the request fails the run");
    assert_internal(&error, "no outstanding tool call");
}

#[test]
fn a_file_request_for_an_id_that_names_no_open_tool_call_ends_the_run_with_an_internal_error() {
    let op = || write("/note.md", "x");

    let mut run = one_call_run(&VfsRef::default());
    let (effects, ..) = run.stepped();
    let (call, ..) = tool_call(&effects);
    assert_eq!(run.request_file(EffectId(call.0 + 99), op()), Ok(None));
    assert_ended_as_no_call(&mut run, call);

    let mut run = files_run(&[("Only", "return store.exists('x')")], &VfsRef::default());
    let (effects, ..) = run.stepped();
    let store = store_call(&effects);
    assert_eq!(run.request_file(store, op()), Ok(None));
    assert_ended_as_no_call(&mut run, store);

    let mut run = files_run(
        &[(
            "Only",
            "tools.call('tools/echo', {})\nreturn tools.call('tools/echo', {})",
        )],
        &VfsRef::default(),
    );
    let (effects, ..) = run.stepped();
    let (answered, ..) = tool_call(&effects);
    run.resume(answered, echoed("first"));
    let (effects, ..) = run.stepped();
    let (open, ..) = tool_call(&effects);
    assert_eq!(run.request_file(answered, op()), Ok(None));
    assert_ended_as_no_call(&mut run, open);
}

#[test]
fn a_vfs_answer_of_the_other_form_ends_the_run_with_an_internal_error() {
    let mut run = one_call_run(&VfsRef::default());
    let (effects, ..) = run.stepped();
    let (call, ..) = tool_call(&effects);
    run.request_file(call, write("/note.md", "x"))
        .expect("request accepted");
    let (file, _) = only_effect(run.step());
    run.resume(file, EffectAnswer::Vfs(Ok(VfsOutcome::Unit)));
    let (_, events, withdrawn) = run.stepped();
    assert!(ended(&events), "the mismatch ended the run: {events:?}");
    assert_eq!(withdrawn, [call]);
    run.resume(call, EffectAnswer::Dropped);
    let error = run.finished().expect_err("the mismatch fails the run");
    assert_internal(&error, "effect's own kind");

    let mut run = files_run(&[("Only", "return store.exists('x')")], &VfsRef::default());
    let (store, _) = only_effect(run.step());
    run.resume(store, EffectAnswer::VfsReceipt(Ok(VfsReceipt::Bool(false))));
    let error = run.finished().expect_err("the mismatch fails the run");
    assert_internal(&error, "effect's own kind");
}

#[test]
fn a_file_request_on_a_run_whose_result_is_decided_leaves_that_result() {
    let mut run = one_call_run(&VfsRef::default());
    let (effects, ..) = run.stepped();
    let (call, ..) = tool_call(&effects);
    run.request_file(call, write("/note.md", "x"))
        .expect("request accepted");
    let (file, _) = only_effect(run.step());
    run.resume(call, echoed("echoed"));
    let (_, events, withdrawn) = run.stepped();
    assert!(ended(&events), "the chain returned: {events:?}");
    assert_eq!(withdrawn, [file]);

    assert_eq!(
        run.request_file(EffectId(file.0 + 99), write("/late.md", "x")),
        Ok(None)
    );
    run.assert_still_waiting();

    run.resume(file, EffectAnswer::Dropped);
    assert_eq!(run.finished().as_deref(), Ok("echoed"));
}

#[test]
fn a_file_request_on_a_run_that_has_returned_done_does_nothing() {
    let mut run = files_run(&[("Only", "return 'x'")], &VfsRef::default());
    assert_eq!(run.finished().as_deref(), Ok("x"));
    assert_eq!(
        run.request_file(EffectId(0), write("/note.md", "x")),
        Ok(None)
    );
    let (result, events) = run.finish();
    assert!(
        events.is_empty(),
        "the request reported nothing: {events:?}"
    );
    assert_internal(
        &result.expect_err("a finished run cannot be stepped"),
        "cannot be stepped again",
    );
}

#[test]
fn a_chains_abort_withdraws_a_tools_file_effect_with_its_call_and_done_waits_for_both() {
    let mut run = worker_run(
        "tasks.cancel(t)\n\
         tasks.join_any({ t })\n\
         return 'main done'",
        &VfsRef::default(),
    );
    let (effects, ..) = run.stepped();
    let (call, ..) = tool_call(&effects);
    let store = store_call(&effects);
    run.request_file(call, write("/note.md", "x"))
        .expect("request accepted");
    let (file, _) = only_effect(run.step());

    run.resume(store, absent());
    let (effects, events, withdrawn) = run.stepped();
    assert!(effects.is_empty(), "{effects:?}");
    assert!(ended(&events), "the main chain returned: {events:?}");
    assert_eq!(withdrawn, [call, file]);
    run.resume(call, EffectAnswer::Dropped);
    run.assert_still_waiting();
    run.resume(file, EffectAnswer::Dropped);
    assert_eq!(run.finished().as_deref(), Ok("main done"));
}

#[test]
fn a_call_answered_before_its_file_effect_ends_its_access_and_leaves_the_effect_owed_an_answer() {
    let mut run = one_call_run(&VfsRef::default());
    let (effects, ..) = run.stepped();
    let (call, ..) = tool_call(&effects);
    run.request_file(call, write("/late.md", "x"))
        .expect("request accepted");
    let [issued]: [_; 1] = run.stepped().0.try_into().unwrap();
    let (file, request) = prepare_file(&run, issued);

    run.resume(call, echoed("echoed"));
    assert!(
        matches!(
            request.access.perform(&request.op),
            Err(VfsError::ScopeEnded { .. })
        ),
        "the call's access refuses the late operation"
    );
    let (effects, events, withdrawn) = run.stepped();
    assert!(effects.is_empty(), "{effects:?}");
    assert!(ended(&events), "the chain returned: {events:?}");
    assert_eq!(withdrawn, [file], "the run's end withdraws the file effect");
    run.resume(file, EffectAnswer::Dropped);
    assert_eq!(run.finished().as_deref(), Ok("echoed"));
}

#[test]
fn deliver_arriving_mid_file_receipt_queues_in_inbox_until_tool_call_completes() {
    let mut run = files_run(
        &[(
            "Only",
            "local out = tools.call('tools/echo', {})\nreturn out .. '|' .. tasks.receive()",
        )],
        &VfsRef::default(),
    );
    let (effects, ..) = run.stepped();
    let (call, ..) = tool_call(&effects);
    run.request_file(call, write("/note.md", "x"))
        .expect("request accepted");
    let (file, _) = only_effect(run.step());
    let (prior, delivered) = run.deliver("while-file-open".to_owned());
    assert!(prior.is_empty());
    assert!(delivered.is_some());
    run.resume(file, EffectAnswer::VfsReceipt(Ok(VfsReceipt::Done)));
    run.assert_still_waiting();
    run.resume(call, echoed("done"));
    let (result, unread) = run.done();
    assert_eq!(
        result.expect("the chain reads the queued message"),
        "done|while-file-open"
    );
    assert!(unread.is_empty());
}
