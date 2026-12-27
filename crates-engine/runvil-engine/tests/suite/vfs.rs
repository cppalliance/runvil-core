//! Guarding and watching the files a run's tool calls work in through
//! `Run::request_file` and `Access::perform`.

use std::sync::{Arc, Mutex};

use runvil_engine::vfs::{
    MemoryBackend, Mode, ModePolicy, Op, OpEvent, Origin, VfsError, VfsOp, VfsRef, VfsRefBuilder,
};

use super::support::{Scenario, TestResult, Tool, greeter};

const KEEP: &str = "example/note/keep";

fn keeps_hello() -> String {
    greeter("return tools.call('example/note/keep', { text = 'hello' })")
}

fn keep_note() -> Tool {
    Tool::trusted_with_ops(
        KEEP,
        vec![
            VfsOp::Write {
                path: "/note.md".to_owned(),
                contents: b"hello".to_vec(),
            },
            VfsOp::Read {
                path: "/note.md".to_owned(),
                start: None,
                end: None,
            },
        ],
        "hello",
    )
    .changes_files()
}

type Watched = Arc<Mutex<Vec<(Op, String, Origin)>>>;

fn watched() -> (VfsRefBuilder, Watched) {
    let log = Watched::default();
    let sink_log = Arc::clone(&log);
    let builder =
        VfsRef::builder()
            .mount("/", MemoryBackend::new())
            .on_op(move |event: OpEvent<'_>| {
                if let Ok(mut entries) = sink_log.lock() {
                    entries.push((event.op(), event.path().to_string(), event.origin().clone()));
                }
            });
    (builder, log)
}

#[test]
fn agent_mode_lets_a_tool_call_write_and_ask_mode_refuses_a_later_write() -> TestResult {
    let policy = ModePolicy::new(Mode::Agent);
    let mode = policy.handle();
    let vfs = VfsRef::builder()
        .mount("/", MemoryBackend::new())
        .policy(policy)
        .build();
    let run_vfs = vfs.clone();
    let trace = Scenario::tool(keep_note(), [])
        .params(move |ctx| ctx.with_vfs(run_vfs.clone()))
        .run(&keeps_hello())?;
    assert_eq!(trace.text()?, "hello");

    mode.set(Mode::Ask);
    let access = vfs.acquire(Origin::new("caller"))?;
    let refused = access.write("/note.md", b"later");
    assert!(
        matches!(&refused, Err(VfsError::ApprovalRequired { path, .. }) if path == "/note.md"),
        "{refused:?}"
    );
    assert_eq!(access.read_string("/note.md")?, "hello");
    Ok(())
}

#[test]
fn an_operation_watcher_sees_a_tool_calls_write_then_read_under_the_calls_origin() -> TestResult {
    let (builder, log) = watched();
    let vfs = builder.build();
    let trace = Scenario::tool(keep_note(), [])
        .params(move |ctx| ctx.with_vfs(vfs.clone()))
        .run(&keeps_hello())?;
    assert_eq!(trace.text()?, "hello");

    let entries = log.lock().map_err(|_| "the watcher panicked")?;
    let [(Op::Write, written, first), (Op::Read, read, second)] = entries.as_slice() else {
        return Err(format!("the watcher saw {entries:?}").into());
    };
    assert_eq!((written.as_str(), read.as_str()), ("/note.md", "/note.md"));
    assert_eq!(first, second, "one call's operations share its origin");
    assert_eq!(
        (first.label.as_str(), first.file.as_str(), first.line),
        (KEEP, "greeter", 10),
        "a tool call's origin holds the tool's id, the prompt's frontmatter `name`, and the \
         line the calling section's first chunk starts on"
    );
    Ok(())
}
