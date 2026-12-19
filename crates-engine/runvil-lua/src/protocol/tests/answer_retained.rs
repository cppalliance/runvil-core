//! The retained typed error: a block coroutine's failure becomes the
//! answer's own error only when the block raised that answer's error table,
//! placed on the line of the call the answer resumed.

use runvil_engine_types::error::SourceLoc;

use super::*;
use crate::test_vm::TestVm;
use crate::{CoroStep, LuaProgram};

/// The typed error every case answers the block's `models.infer` with.
fn quota() -> runvil_engine_types::error::Error {
    crate::make_lua_quota_error(crate::QuotaResource::LogEvent)
}

/// [`quota`] as it crossed into the block's VM, which names no file, at
/// the call on `line`: placed there, with the author prose of its message.
fn answered_quota(line: u32) -> runvil_engine_types::error::Error {
    let mut quota = quota();
    quota.prose = format!(
        "{}. {}",
        quota.message,
        runvil_engine_types::error::ErrorCode::LuaQuota.prose()
    );
    quota.at = NonZeroU32::new(line).map(|line| SourceLoc::line("prompt", line));
    quota
}

/// Runs `source` on a shim VM to its `models.infer` yield, answers the
/// yield with [`quota`], and returns the call line the yield recorded
/// beside how the block ended.
fn answered(
    source: &str,
) -> (
    Option<NonZeroU32>,
    std::result::Result<CoroStep, runvil_engine_types::error::Error>,
) {
    let vm = TestVm::new().shims().build();
    let program = LuaProgram::compile(source, "prompt", "test program", NonZeroU32::MIN)
        .expect("the block compiles");
    let CoroStep::Yielded(thread, _values) =
        vm.start_block_coro(&program).expect("the block suspends")
    else {
        panic!("the infer shim must suspend the block");
    };
    let call_line = vm.call_line();
    let ended = vm.resume_block_coro_answer(&program, &thread, Err(quota()));
    drop(thread);
    vm.teardown();
    (call_line, ended)
}

#[test]
fn a_block_raising_the_answered_error_table_surfaces_the_typed_error() {
    for source in [
        "models.infer('hi')",
        "local ok, err = pcall(models.infer, 'hi')\nerror(err, 0)",
    ] {
        match answered(source) {
            (_, Err(error)) if error == answered_quota(1) => {}
            other => panic!("block {source:?} must surface the typed quota error, got {other:?}"),
        }
    }
}

#[test]
fn a_block_raising_the_answered_errors_text_as_its_own_keeps_its_own_error() {
    // The raise carries the same text as the answered error, but it is the
    // block's own string, not the answer's table.
    match answered("local ok, err = pcall(models.infer, 'hi')\nerror(tostring(err), 0)") {
        (_, Err(error)) if error.code == runvil_engine_types::error::ErrorCode::LuaRuntime => {
            assert!(
                error.message.contains("lua log event quota exceeded"),
                "the block's own raise keeps its message: {}",
                error.message
            );
        }
        other => panic!("the block's own raise must stay its own error, got {other:?}"),
    }
}

#[test]
fn a_main_chunk_tail_call_keeps_its_line_for_the_call_and_its_answer() {
    let (call_line, ended) = answered("local prompt = 'hi'\nreturn models.infer(prompt)");
    assert_eq!(
        call_line,
        NonZeroU32::new(2),
        "the yield finds the returning line"
    );
    match ended {
        Err(error) => assert_eq!(error, answered_quota(2)),
        other => panic!("the block must fail with the answered error, got {other:?}"),
    }
}

#[test]
fn re_raising_a_retained_lua_kind_error_after_another_yield_preserves_its_code() {
    use runvil_engine_types::error::{Error, ErrorCode};
    use runvil_vfs::VfsOutcome;

    let errors = [
        quota(),
        Error::new(
            ErrorCode::CallDepthExceeded,
            "recursion exceeded cap of 8",
            "recursion exceeded cap of 8",
        ),
        Error::new(ErrorCode::ArgsInvalid, "invalid args", "invalid args"),
        Error::new(
            ErrorCode::Substitution,
            "missing {{ x }}",
            "missing {{ x }}",
        ),
    ];
    for expected in errors {
        let vm = TestVm::new().shims().build();
        let program = LuaProgram::compile(
            "local ok, err = pcall(models.infer, 'hi')\n\
             assert(not ok)\n\
             store.exists('after.txt')\n\
             error(err, 0)",
            "prompt",
            "test program",
            NonZeroU32::MIN,
        )
        .expect("block compiles");
        let CoroStep::Yielded(thread, _) = vm.start_block_coro(&program).expect("block starts")
        else {
            panic!("expected models.infer yield");
        };
        let CoroStep::Yielded(thread, _) = vm
            .resume_block_coro_answer(&program, &thread, Err(expected.clone()))
            .expect("block catches error and yields store.exists")
        else {
            panic!("expected store.exists yield");
        };
        let ended = vm
            .resume_block_coro_answer(
                &program,
                &thread,
                Ok(Answer::Store(VfsOutcome::Bool(false))),
            )
            .expect_err("block re-raises the caught error table");
        assert_eq!(
            ended.code, expected.code,
            "re-raising retained error table after another yield must preserve {:?}, got {:?}",
            expected.code, ended
        );
        drop(thread);
        vm.teardown();
    }
}
