//! Cooperative cancellation: the cancellation hook aborts a canceled block,
//! and the coroutine shim's `pcall` and `xpcall` neither swallow
//! cancellation nor change an uncanceled failure.

use std::sync::atomic::AtomicBool;

use mlua::{HookTriggers, VmState};

use super::*;
use crate::error::root_text;

#[test]
fn long_running_lua_block_cancels_cooperatively() {
    use runvil_engine_types::cancel::CancelHandle;

    // An unbounded loop that, without cooperative cancellation, would run
    // forever: no instruction ceiling ends it. With the cancel flag set, the
    // very first instruction-hook firing aborts it; the hook's error is the
    // raw cancellation message, which the VM classifies as a
    // `Canceled` failure once the flag is observed set.
    let program = LuaProgram::compile(
        "local n = 0\nwhile true do n = n + 1 end",
        "prompt",
        "cancel loop",
        NonZeroU32::MIN,
    )
    .expect("an infinite loop still compiles");

    let handle = CancelHandle::new();
    handle.cancel();

    let lua = Lua::new();
    let hook = install_cancel_hook(&lua).expect("hook installs on a fresh VM");
    hook.set_cancel(handle);
    let func = program
        .load(&lua)
        .expect("compiled bytecode loads into a fresh VM");
    let outcome = func.call::<()>(());

    assert!(
        hook.is_canceled(),
        "the hook reports the installed flag as set"
    );
    let raw = outcome
        .expect_err("a canceled loop cannot finish")
        .to_string();
    assert!(
        raw.contains("lua execution canceled"),
        "the hook aborts the chunk under the cancel flag, got {raw}"
    );
}

#[test]
fn native_callbacks_use_the_first_cancel_handle() {
    use crate::prelude::native::{LuaHost, LuaStatus};
    use runvil_engine_types::cancel::CancelHandle;

    for cancel_first in [true, false] {
        let vm = TestVm::new().build();
        let first = CancelHandle::new();
        let second = CancelHandle::new();
        vm.set_cancel(first.clone());
        vm.set_cancel(second.clone());
        if cancel_first {
            first.cancel();
        } else {
            second.cancel();
        }
        let result = LuaHost::run_open(vm.lua(), &vm.lua().globals(), |host, _| {
            let expected = if cancel_first {
                LuaStatus::ErrFatal
            } else {
                LuaStatus::Ok
            };
            assert_eq!(host.check_cancel(), expected);
            Ok(())
        });
        assert_eq!(
            result.map_err(|err| err.code),
            if cancel_first {
                Err(ErrorCode::Canceled)
            } else {
                Ok(())
            }
        );
        vm.teardown();
    }
}

#[test]
fn a_pre_canceled_run_aborts_a_tight_loop_promptly() {
    use runvil_engine_types::cancel::CancelHandle;

    // No instruction ceiling aborts a runaway block; the cancel flag,
    // polled by the instruction hook, is the kill switch. With the flag set
    // before the chunk starts, the first hook firing inside a tight
    // `while true do end` aborts it.
    let handle = CancelHandle::new();
    handle.cancel();

    let vm = TestVm::new().build();
    vm.set_cancel(handle);
    let outcome = run_scalar(&vm, &program("while true do end"), &null_emitter(), "Loop");

    vm.teardown();
    assert!(
        outcome.as_ref().err() == Some(&Error::canceled()),
        "expected Canceled, got {outcome:?}"
    );
}

/// Starts `source` as a block coroutine on a shim VM whose run is already
/// canceled.
#[track_caller]
fn start_canceled_block(source: &str) -> Result<CoroStep> {
    let handle = runvil_engine_types::cancel::CancelHandle::new();
    handle.cancel();
    let vm = TestVm::new().shims().build();
    vm.set_cancel(handle);
    vm.start_block_coro(&program(source))
}

#[test]
fn a_canceled_run_unwinds_through_an_author_pcall_loop() {
    let outcome = start_canceled_block("while true do pcall(function() while true do end end) end");
    assert!(
        outcome.as_ref().err() == Some(&Error::canceled()),
        "an author pcall must not swallow cancellation, got {outcome:?}"
    );

    // A loop suspended inside its pcall when the run is canceled: the
    // failed answer the pcall raises again is the answer's own error table,
    // and the block still ends canceled.
    let handle = runvil_engine_types::cancel::CancelHandle::new();
    let vm = TestVm::new().shims().build();
    vm.set_cancel(handle.clone());
    let waiting = program("while true do pcall(models.infer, 'hi') end");
    let CoroStep::Yielded(thread, _) = vm
        .start_block_coro(&waiting)
        .expect("the block suspends on its infer")
    else {
        panic!("the infer shim must suspend the block");
    };
    handle.cancel();
    let timeout = runvil_types::make_failure_error(ErrorCode::Timeout, "the model timed out");
    let outcome = vm.resume_block_coro_answer(&waiting, &thread, Err(timeout));
    assert!(
        outcome.as_ref().err() == Some(&Error::canceled()),
        "a failed answer must not replace cancellation, got {outcome:?}"
    );
}

#[test]
fn a_canceled_run_unwinds_through_an_author_xpcall_loop() {
    let outcome = start_canceled_block(
        "while true do xpcall(function() while true do end end, function(e) return e end) end",
    );
    assert!(
        outcome.as_ref().err() == Some(&Error::canceled()),
        "an author xpcall with a message handler must not swallow cancellation, got {outcome:?}"
    );
}

#[test]
fn a_pcall_failure_without_a_cancel_flag_still_returns_false_and_the_error() {
    let step = TestVm::new()
        .shims()
        .build()
        .start_block_coro(&program(
            "local ok, err = pcall(error, 'boom')\nreturn tostring(ok) .. '|' .. tostring(err)",
        ))
        .expect("a caught failure must not fail the block");
    let CoroStep::Done(LuaBlockResult::Returned(returned)) = step else {
        panic!("the block must return, got {step:?}");
    };
    assert_eq!(returned.as_deref(), Some("false|boom"));
}

#[test]
fn a_canceled_run_skips_a_looping_xpcall_message_handler() {
    let outcome = start_canceled_block(
        "xpcall(function() while true do end end, function() while true do end end)",
    );
    assert!(
        outcome.as_ref().err() == Some(&Error::canceled()),
        "a message handler must not run under cancellation, got {outcome:?}"
    );
}

#[test]
fn an_xpcall_message_handler_without_a_cancel_flag_still_receives_the_failure() {
    let step = TestVm::new()
        .shims()
        .build()
        .start_block_coro(&program(
            "local ok, handled = xpcall(error, function(e) return 'handled ' .. tostring(e) end, 'boom')\n\
             return tostring(ok) .. '|' .. tostring(handled)",
        ))
        .expect("a handled failure must not fail the block");
    let CoroStep::Done(LuaBlockResult::Returned(returned)) = step else {
        panic!("the block must return, got {step:?}");
    };
    assert_eq!(returned.as_deref(), Some("false|handled boom"));
}

#[test]
fn table_concat_raises_an_abort_inside_its_stock_call_as_it_is() {
    // The strings of a list go to the stock `table.concat` under `pcall`,
    // in a list of the replacement's own. The hook aborts once, inside
    // that call. The abort is no string, and a replacement that read it
    // as the text of the stock function's refusal would fail with other
    // words.
    let vm = TestVm::new().build();
    let aborted = Arc::new(AtomicBool::new(false));
    vm.lua()
        .set_hook(
            HookTriggers::new().every_nth_instruction(1),
            move |_lua, debug| {
                let in_stock_chunk = debug
                    .source()
                    .source
                    .is_some_and(|source| source.ends_with("__impl_stdlib_stock.lua"));
                if in_stock_chunk && !aborted.swap(true, Ordering::Relaxed) {
                    return Err(mlua::Error::runtime("aborted"));
                }
                Ok(VmState::Continue)
            },
        )
        .expect("the hook installs");
    let raised = vm.eval_err("return table.concat({ 'a', 'b' })");
    assert_eq!(root_text(&raised), "aborted");
}

#[test]
fn a_canceled_run_ends_a_sort_inside_the_copy_of_its_list() {
    // The list is made by one call, so the block reaches the sort before
    // the hook runs. The sort copies the list one item at a time, which
    // is more instructions than lie between two runs of the hook, so it
    // ends in the copy and makes no comparison. A copy in one call of
    // `table.move` runs no instruction, and the sort would go on to its
    // first comparison.
    let handle = runvil_engine_types::cancel::CancelHandle::new();
    handle.cancel();
    let vm = TestVm::new().shims().build();
    vm.set_cancel(handle);
    let compared = Arc::new(AtomicBool::new(false));
    let compare = vm
        .lua()
        .create_function({
            let compared = compared.clone();
            move |_, ()| {
                compared.store(true, Ordering::Relaxed);
                Ok(false)
            }
        })
        .expect("the function builds");
    vm.lua()
        .globals()
        .raw_set("compare", compare)
        .expect("the global is set");
    let outcome = vm.start_block_coro(&program(
        "local list = { string.byte(string.rep('x', 20000), 1, -1) }\n\
         table.sort(list, compare)",
    ));
    assert_eq!(outcome.as_ref().err(), Some(&Error::canceled()));
    assert!(
        !compared.load(Ordering::Relaxed),
        "the copy of the list of a sort must not hold a cancel"
    );
}

#[test]
fn table_sort_writes_its_result_back_one_item_at_a_time() {
    // The hook counts the instructions of one sort of numbers alone and
    // aborts a second sort of an equal list that many instructions in,
    // less one for each item. The write of the result is the last work
    // of a sort and takes more instructions than the list has items, so
    // the abort leaves a list that is written in part. A write in one
    // call of `table.move` is one instruction: the abort would come
    // before it and leave the list as it was.
    const ITEMS: usize = 64;
    let vm = TestVm::new().build();
    let run = Arc::new(AtomicUsize::new(0));
    let stop = Arc::new(AtomicUsize::new(usize::MAX));
    vm.lua()
        .set_hook(HookTriggers::new().every_nth_instruction(1), {
            let (run, stop) = (run.clone(), stop.clone());
            move |_lua, _debug| {
                if run.fetch_add(1, Ordering::Relaxed) == stop.load(Ordering::Relaxed) {
                    return Err(mlua::Error::runtime("aborted"));
                }
                Ok(VmState::Continue)
            }
        })
        .expect("the hook installs");
    vm.exec(&format!(
        "whole, part = {{}}, {{}}\n\
         for k = 1, {ITEMS} do whole[k], part[k] = {ITEMS} + 1 - k, {ITEMS} + 1 - k end"
    ));
    run.store(0, Ordering::Relaxed);
    vm.exec("table.sort(whole)");
    let instructions = run.swap(0, Ordering::Relaxed);
    stop.store(instructions - ITEMS, Ordering::Relaxed);
    let raised = vm.eval_err("table.sort(part)");
    assert_eq!(root_text(&raised), "aborted");
    stop.store(usize::MAX, Ordering::Relaxed);
    let part = vm.eval::<Vec<usize>>("return part");
    let written = part
        .iter()
        .zip(1..)
        .take_while(|(item, place)| *item == place)
        .count();
    let unwritten = (written + 1..=ITEMS)
        .map(|place| ITEMS + 1 - place)
        .collect::<Vec<_>>();
    assert_eq!(part[written..], unwritten);
    assert_ne!(written, 0, "the abort came before the first write");
    assert_ne!(written, ITEMS, "the abort came after the last write");
}
