//! Tests for the access a tool call's file requests run on: the call's
//! own identity, forked from the calling chain when the call is issued
//! and ended when its answer is applied or the call is aborted, and
//! rooted at `/` of the handle the caller gave the run.

use std::fmt;

use runvil_prompt::test_support::{one_section, prompt};
use runvil_vfs::{ExecId, Origin, Store, VfsRef};

use super::models_loop::loop_models;
use super::*;
use crate::VfsRequest;
use crate::test_support::perform_locally;
use crate::test_support::scenario::{sections_prompt, text_of};

const FILES: &str = "test/tools/files";

#[track_caller]
fn files_tool() -> FnTool {
    FnTool::new(FILES, json!({ "type": "object" }), |_| {
        Err(Error::from_text(
            ErrorCode::ToolOther,
            "the suite's driver performs this tool",
        ))
    })
    .description("reads, writes, or lists the run's files")
    .changes_files()
}

fn asked_op(args: &Value) -> VfsOp {
    if let Some(path) = args["read"].as_str() {
        return VfsOp::Read {
            path: path.to_owned(),
            start: None,
            end: None,
        };
    }
    if let Some(pattern) = args["list"].as_str() {
        return VfsOp::Glob {
            pattern: pattern.to_owned(),
        };
    }
    let path = args["write"]
        .as_str()
        .expect("a files call names a file to read or write, or a pattern to list");
    VfsOp::Write {
        path: path.to_owned(),
        contents: args["text"]
            .as_str()
            .unwrap_or_default()
            .as_bytes()
            .to_vec(),
    }
}

struct Asked<'a> {
    access: &'a Arc<Access>,
    op: &'a VfsOp,
}

type Performed = (std::result::Result<VfsOutcome, VfsError>, EffectAnswer);

fn call_answer(outcome: &std::result::Result<VfsOutcome, VfsError>) -> EffectAnswer {
    EffectAnswer::ToolCall(match outcome {
        Ok(VfsOutcome::Text(text)) => Ok(ToolOutput::trusted(text.clone())),
        Ok(VfsOutcome::Paths(paths)) => Ok(ToolOutput::trusted(format!("[{}]", paths.join(",")))),
        Ok(_) => Ok(ToolOutput::trusted("written")),
        Err(error) => Err(Error::from_text(ErrorCode::ToolOther, error.to_string())),
    })
}

fn use_access(asked: &Asked<'_>) -> Performed {
    let outcome = asked.access.perform(asked.op);
    let answer = call_answer(&outcome);
    (outcome, answer)
}

fn note_in(ledger: &Store, asked: &Asked<'_>) -> std::result::Result<(), VfsError> {
    let view = ledger.view(asked.access)?;
    let name = |path: &str| path.trim_start_matches('/').to_owned();
    match asked.op {
        VfsOp::Write { path, .. } => view.write(&name(path), b"noted"),
        VfsOp::Read { path, .. } => view.exists(&name(path)).map(drop),
        _ => Ok(()),
    }
}

fn use_noted(ledger: &Store, asked: &Asked<'_>) -> Performed {
    match note_in(ledger, asked) {
        Ok(()) => use_access(asked),
        Err(conflict) => {
            let outcome = Err(conflict);
            let answer = call_answer(&outcome);
            (outcome, answer)
        }
    }
}

fn receipt(outcome: std::result::Result<VfsOutcome, VfsError>) -> EffectAnswer {
    EffectAnswer::VfsReceipt(outcome.map(|outcome| VfsReceipt::of(&outcome)))
}

struct Driven {
    result: std::result::Result<String, runvil_types::Error>,
    stores: Vec<ExecId>,
}

fn each_call_is_its_own(tools: &[ExecId], stores: &[ExecId]) -> bool {
    tools
        .iter()
        .enumerate()
        .all(|(index, tool)| !stores.contains(tool) && !tools[index + 1..].contains(tool))
}

fn drive_files(mut run: Run, mut perform: impl FnMut(Asked<'_>) -> Performed) -> Driven {
    let mut stores = Vec::new();
    loop {
        let effects = match run.step() {
            Step::Done { result, .. } => return Driven { result, stores },
            Step::Pending { effects, .. } => effects,
        };
        assert!(
            !effects.is_empty(),
            "the driver answers every effect, so a pending step issues one"
        );
        for IssuedEffect { id, effect, .. } in effects {
            match &effect {
                Effect::ToolCall(call) => {
                    let _ = run
                        .request_file(id, asked_op(&call.args))
                        .expect("fixture tool declares changes_files")
                        .expect("fixture tool call is open");
                }
                Effect::Vfs(VfsRequest {
                    asker: VfsAsker::Tool { call },
                    access,
                    op,
                }) => {
                    let (outcome, answer) = perform(Asked { access, op });
                    run.resume(id, receipt(outcome));
                    run.resume(*call, answer);
                }
                other => {
                    if let Effect::Vfs(file) = other {
                        stores.push(file.access.id());
                    }
                    run.resume(id, perform_store(other));
                }
            }
        }
    }
}

#[track_caller]
fn files_run(md: impl Into<String>, vfs: &VfsRef) -> Run {
    Scenario::new(md)
        .models(loop_models())
        .offering(Vec::new())
        .tool(files_tool())
        .vfs(vfs.clone())
        .into_run()
}

fn files_in(vfs: &VfsRef) -> std::result::Result<Vec<(String, String)>, VfsError> {
    let access = vfs.acquire(Origin::new("the caller's own access"))?;
    access
        .glob("/**")?
        .into_iter()
        .map(|path| {
            let text = access.read_string(&path)?;
            Ok((path, text))
        })
        .collect()
}

fn one_file(path: &str, text: &str) -> Vec<(String, String)> {
    vec![(path.to_owned(), text.to_owned())]
}

fn perform_store(effect: &Effect) -> EffectAnswer {
    perform_locally(effect, &mut |round| {
        panic!("no model round is issued: {round:?}")
    })
}

fn every_operation(
    access: &Access,
    file: &str,
) -> Vec<(&'static str, std::result::Result<(), VfsError>)> {
    vec![
        ("read", access.read(file).map(drop)),
        ("write", access.write("late.txt", b"after the call ended")),
        ("exists", access.exists(file).map(drop)),
        ("glob", access.glob("**").map(drop)),
        ("remove", access.remove(file, false).map(drop)),
    ]
}

#[track_caller]
fn assert_all_refused_as_ended<T: fmt::Debug>(
    tried: Vec<(&'static str, std::result::Result<T, VfsError>)>,
) {
    assert!(!tried.is_empty(), "an operation was tried");
    for (operation, result) in tried {
        match result {
            Err(VfsError::ScopeEnded { .. }) => {}
            other => panic!("expected the ended-call refusal of the {operation}, got {other:?}"),
        }
    }
}

fn ordered(tools: &mut Vec<ExecId>) -> impl FnMut(Asked<'_>) -> Performed + '_ {
    let ledger = Store::new();
    move |asked| {
        tools.push(asked.access.id());
        use_noted(&ledger, &asked)
    }
}

fn unordered(tools: &mut Vec<ExecId>) -> impl FnMut(Asked<'_>) -> Performed + '_ {
    move |asked| {
        tools.push(asked.access.id());
        use_access(&asked)
    }
}

#[test]
fn one_tool_call_hands_a_file_to_a_later_tool_call() -> std::result::Result<(), VfsError> {
    let md = one_section(
        "tools.call('test/tools/files', { write = 'handoff.txt', text = 'first call wrote this' })\n\
         return tools.call('test/tools/files', { read = '/handoff.txt' })",
    );
    let vfs = VfsRef::default();
    let driven = drive_files(files_run(md, &vfs), ordered(&mut Vec::new()));
    assert_eq!(text_of(driven.result), "first call wrote this");
    assert_eq!(
        files_in(&vfs)?,
        one_file("/handoff.txt", "first call wrote this")
    );
    Ok(())
}

#[test]
fn a_tool_call_of_an_executed_prompt_and_one_of_its_caller_hand_files_to_each_other()
-> std::result::Result<(), VfsError> {
    let md = prompt(
        "prompts: [child.md]",
        &[(
            "Only",
            "tools.call('test/tools/files', { write = 'down.txt', text = 'the caller wrote this' })\n\
             local seen = execute('child.md')\n\
             return seen .. ' | ' .. tools.call('test/tools/files', { read = '/up.txt' })",
        )],
    );
    let child = one_section(
        "local seen = tools.call('test/tools/files', { read = '/down.txt' })\n\
         tools.call('test/tools/files', { write = 'up.txt', text = 'the child wrote this' })\n\
         return seen",
    );
    let vfs = VfsRef::default();
    let run = Scenario::new(md)
        .prompt("child.md", child)
        .models(loop_models())
        .offering(Vec::new())
        .tool(files_tool())
        .vfs(vfs.clone())
        .into_run();
    let mut tools = Vec::new();
    let driven = drive_files(run, ordered(&mut tools));
    assert_eq!(
        text_of(driven.result),
        "the caller wrote this | the child wrote this"
    );
    assert_eq!(tools.len(), 4, "two calls of each prompt, none refused");
    assert!(
        each_call_is_its_own(&tools, &driven.stores),
        "each call ran under an identity of its own"
    );
    assert_eq!(
        files_in(&vfs)?,
        vec![
            ("/down.txt".to_owned(), "the caller wrote this".to_owned()),
            ("/up.txt".to_owned(), "the child wrote this".to_owned()),
        ]
    );
    Ok(())
}

#[test]
fn a_tool_calls_work_is_ordered_after_its_chains_earlier_work_and_before_its_chains_next_step() {
    let md = one_section(
        "tools.call('test/tools/files', { write = 'turn.txt', text = 'first call' })\n\
         tools.call('test/tools/files', { write = 'turn.txt', text = 'second call' })\n\
         return tools.call('test/tools/files', { read = 'turn.txt' })",
    );
    let driven = drive_files(files_run(md, &VfsRef::default()), ordered(&mut Vec::new()));
    assert_eq!(text_of(driven.result), "second call");
}

#[test]
fn the_tool_calls_of_two_tasks_are_unordered_and_both_reach_the_runs_files()
-> std::result::Result<(), VfsError> {
    let md = sections_prompt(&[
        (
            "Main",
            "local left = tasks.spawn('../Left')\n\
             local right = tasks.spawn('../Right')\n\
             local done = tasks.join({ left, right })\n\
             return done[1].result .. '|' .. done[2].result",
        ),
        (
            "Left",
            "return tostring(pcall(tools.call, 'test/tools/files', { write = 'same.txt', text = 'left' }))",
        ),
        (
            "Right",
            "return tostring(pcall(tools.call, 'test/tools/files', { write = 'same.txt', text = 'right' }))",
        ),
    ]);
    let vfs = VfsRef::default();
    let driven = drive_files(files_run(&md, &vfs), ordered(&mut Vec::new()));
    assert_eq!(text_of(driven.result), "true|false");
    assert_eq!(files_in(&vfs)?, one_file("/same.txt", "left"));

    let vfs = VfsRef::default();
    let driven = drive_files(files_run(&md, &vfs), unordered(&mut Vec::new()));
    assert_eq!(text_of(driven.result), "true|true");
    assert_eq!(files_in(&vfs)?, one_file("/same.txt", "right"));
    Ok(())
}

#[test]
fn each_tool_call_has_an_identity_of_its_own() {
    let md = one_section(
        "store.exists('before.txt')\n\
         tools.call('test/tools/files', { write = 'a.txt', text = 'first call' })\n\
         store.exists('between.txt')\n\
         tools.call('test/tools/files', { read = 'a.txt' })\n\
         store.exists('after.txt')\n\
         return 'done'",
    );
    let mut tools = Vec::new();
    let driven = drive_files(files_run(md, &VfsRef::default()), unordered(&mut tools));
    assert_eq!(text_of(driven.result), "done");
    assert_eq!(tools.len(), 2, "two calls were issued");
    assert_eq!(
        driven.stores, [driven.stores[0]; 3],
        "the chain keeps one identity across its calls"
    );
    assert!(
        each_call_is_its_own(&tools, &driven.stores),
        "each call ran under an identity forked from the chain, not the chain's own"
    );
}

#[test]
fn a_tasks_tool_calls_fork_from_the_task_and_the_owners_call_reads_their_file_after_the_join() {
    let md = sections_prompt(&[
        (
            "Main",
            "local t = tasks.spawn('../Worker')\n\
             tasks.join({ t })\n\
             return tools.call('test/tools/files', { read = 'out.txt' })",
        ),
        (
            "Worker",
            "tools.call('test/tools/files', { write = 'in.txt', text = 'task call wrote this' })\n\
             local seen = tools.call('test/tools/files', { read = 'in.txt' })\n\
             tools.call('test/tools/files', { write = 'out.txt', text = 'later call saw: ' .. seen })\n\
             return 'done'",
        ),
    ]);
    let mut tools = Vec::new();
    let driven = drive_files(files_run(md, &VfsRef::default()), ordered(&mut tools));
    assert_eq!(
        text_of(driven.result),
        "later call saw: task call wrote this"
    );
    assert_eq!(
        tools.len(),
        4,
        "the task issued three calls and its owner one"
    );
    assert!(
        each_call_is_its_own(&tools, &driven.stores),
        "each call ran under its own identity"
    );
}

#[test]
fn a_tool_call_answered_dropped_is_still_joined_and_its_access_refuses_every_operation()
-> std::result::Result<(), VfsError> {
    let md = one_section(
        "local ok, err = pcall(tools.call, 'test/tools/files', { write = 'dropped.txt', text = 'tool wrote this' })\n\
         return tostring(ok) .. ':' .. err.kind .. '|' .. tools.call('test/tools/files', { read = 'dropped.txt' })",
    );
    let vfs = VfsRef::default();
    let ledger = Store::new();
    let mut dropped: Option<Arc<Access>> = None;
    let mut late = None;
    let driven = drive_files(files_run(md, &vfs), |asked| {
        let (outcome, answer) = use_noted(&ledger, &asked);
        if let Some(earlier) = &dropped {
            late = Some(every_operation(earlier, "dropped.txt"));
            (outcome, answer)
        } else {
            dropped = Some(Arc::clone(asked.access));
            (outcome, EffectAnswer::Dropped)
        }
    });
    assert_eq!(text_of(driven.result), "false:canceled|tool wrote this");
    assert_all_refused_as_ended(late.expect("the second call tried the dropped call's access"));
    assert_eq!(
        files_in(&vfs)?,
        one_file("/dropped.txt", "tool wrote this"),
        "the refused operations left the files as they were"
    );
    Ok(())
}

#[test]
fn an_access_kept_past_its_calls_answer_refuses_every_operation_and_changes_nothing()
-> std::result::Result<(), VfsError> {
    let md = one_section(
        "tools.call('test/tools/files', { write = 'first.txt', text = 'first call' })\n\
         return tools.call('test/tools/files', { read = 'first.txt' })",
    );
    let vfs = VfsRef::default();
    let mut kept: Option<Arc<Access>> = None;
    let mut late = None;
    let driven = drive_files(files_run(md, &vfs), |asked| {
        if let Some(earlier) = &kept {
            late = Some(every_operation(earlier, "first.txt"));
        }
        kept = Some(Arc::clone(asked.access));
        use_access(&asked)
    });
    assert_eq!(text_of(driven.result), "first call");
    assert_all_refused_as_ended(late.expect("the second call tried the first call's access"));
    assert_eq!(
        files_in(&vfs)?,
        one_file("/first.txt", "first call"),
        "the refused operations left the files as they were"
    );
    Ok(())
}

#[test]
fn a_canceled_tasks_tool_call_is_joined_and_its_access_refuses_every_later_operation()
-> std::result::Result<(), VfsError> {
    let md = sections_prompt(&[
        (
            "Main",
            "local a = tasks.spawn('../Task')\n\
             store.exists('p1')\n\
             store.exists('p2')\n\
             tasks.cancel(a)\n\
             tasks.join_any({ a })\n\
             return tools.call('test/tools/files', { read = 'tool.txt' })",
        ),
        (
            "Task",
            "return tools.call('test/tools/files', { write = 'tool.txt', text = 'tool wrote this' })",
        ),
    ]);
    let vfs = VfsRef::default();
    let ledger = Store::new();
    let mut run = files_run(md, &vfs);
    let mut held: Option<(EffectId, Arc<Access>, EffectAnswer)> = None;
    let mut late = None;
    let result = loop {
        let (effects, withdrawn) = match run.step() {
            Step::Done { result, .. } => break result,
            Step::Pending {
                effects, withdrawn, ..
            } => (effects, withdrawn),
        };
        if effects.is_empty() {
            let (id, access, answer) = held
                .take()
                .expect("the decided run waits on the held call's answer");
            assert_eq!(
                withdrawn,
                [id],
                "only the step that decides the run waits on nothing new, and it withdraws the held call"
            );
            late = Some(every_operation(&access, "tool.txt"));
            run.resume(id, answer);
            continue;
        }
        for IssuedEffect { id, effect, .. } in effects {
            match &effect {
                Effect::ToolCall(call) => {
                    let _ = run
                        .request_file(id, asked_op(&call.args))
                        .expect("fixture tool declares changes_files")
                        .expect("fixture tool call is open");
                }
                Effect::Vfs(VfsRequest {
                    asker: VfsAsker::Tool { call },
                    access,
                    op,
                }) => {
                    let (outcome, answer) = use_noted(&ledger, &Asked { access, op });
                    run.resume(id, receipt(outcome));
                    if matches!(op, VfsOp::Write { .. }) {
                        held = Some((*call, Arc::clone(access), answer));
                    } else {
                        run.resume(*call, answer);
                    }
                }
                _ => run.resume(id, perform_store(&effect)),
            }
        }
    };
    assert_eq!(text_of(result), "tool wrote this");
    assert_all_refused_as_ended(late.expect("the driver tried the canceled call's access"));
    assert_eq!(
        files_in(&vfs)?,
        one_file("/tool.txt", "tool wrote this"),
        "the refused operations left the files as they were"
    );
    Ok(())
}

#[test]
fn a_tool_call_sees_no_file_the_chain_wrote_with_store_write() -> std::result::Result<(), VfsError>
{
    let md = one_section(
        "store.write('note.txt', 'the chain wrote this')\n\
         local listed = tools.call('test/tools/files', { list = '**' })\n\
         local ok, err = pcall(tools.call, 'test/tools/files', { read = 'note.txt' })\n\
         return listed .. '|' .. tostring(ok) .. '|' .. tostring(err) .. '|' .. store.read('note.txt')",
    );
    let vfs = VfsRef::default();
    let driven = drive_files(files_run(md, &vfs), unordered(&mut Vec::new()));
    assert_eq!(
        text_of(driven.result),
        "[]|false|prompt:12: not found: /note.txt|the chain wrote this"
    );
    assert_eq!(
        files_in(&vfs)?,
        Vec::new(),
        "the run's handle holds no file the chain wrote to its store"
    );
    Ok(())
}

#[test]
fn store_read_sees_no_file_a_tool_call_wrote() -> std::result::Result<(), VfsError> {
    let md = one_section(
        "tools.call('test/tools/files', { write = 'tool.txt', text = 'a tool call wrote this' })\n\
         local ok, err = pcall(store.read, 'tool.txt')\n\
         return tostring(ok) .. '|' .. err.reason .. '|' .. tostring(store.exists('tool.txt')) .. '|' .. #store.glob('**')",
    );
    let vfs = VfsRef::default();
    let driven = drive_files(files_run(md, &vfs), unordered(&mut Vec::new()));
    assert_eq!(text_of(driven.result), "false|not_found|false|0");
    assert_eq!(
        files_in(&vfs)?,
        one_file("/tool.txt", "a tool call wrote this"),
        "the call's file is in the run's handle"
    );
    Ok(())
}
