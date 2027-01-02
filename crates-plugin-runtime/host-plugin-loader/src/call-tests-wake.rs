//! Tests for when a tool call parks and what each wake of its Plugin
//! does: a wake during a step, a wake while the call is parked, on the
//! loader's thread and on another, a wake while a file request waits, a
//! wake inside RV_TOOL_CANCEL and inside RV_PLUGIN_UNLOAD, and a wake
//! after the call ended. They also show that one call holds a slot at a
//! time, that a slot is taken again once its call gave it back, and that
//! a call nothing wakes fails its test and does not hang it.

use std::ffi::c_void;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Weak};
use std::thread;
use std::time::Duration;

use runvil_plugin::VfsOutcome;
use serde_json::json;

use crate::call::Parked;
use crate::fakes::*;
use crate::plugin::HostResources;

/// A weak handle on the slot behind `ctx`, the `ctx` of a waker a step
/// was lent.
fn slot_behind(ctx: *mut c_void) -> Weak<Parked> {
    let slot = ctx.cast::<Parked>().cast_const();
    // SAFETY: `ctx` is `Arc::as_ptr` of a live slot owned by the Plugin.
    let held = unsafe {
        Arc::increment_strong_count(slot);
        Arc::from_raw(slot)
    };
    Arc::downgrade(&held)
}

#[test]
fn a_wake_during_a_step_is_seen_as_the_call_parks_and_wakes_its_task_once() {
    pack_fake!(
        plug,
        {
            pub(super) static STEPS: AtomicUsize = AtomicUsize::new(0);
        },
        new: |call| {
            set_pack_run(call, instance(PACK_TAG));
            add_tool(call, "tool")
        },
        step: |call| {
            if STEPS.fetch_add(1, Ordering::SeqCst) < 2 {
                wake_call(call);
                wake_call(call);
                return RV_PENDING;
            }
            finish(call, RV_RESULT_TRUSTED, "done")
        }
    );
    unblocked("a step that wakes its own call", || {
        let pack = made(plug::entry);
        let call = test_call("tool");
        let mut poller = CallPoller::new(&*pack, &call);

        poller.poll_pending();
        assert_eq!(poller.wakes(), 1);
        poller.poll_pending();
        assert_eq!(poller.wakes(), 2);
        let result = poller.poll_ready();
        assert_eq!(result.expect("the call succeeds").text(), "done");
        assert_eq!(poller.wakes(), 2);
        assert_eq!(plug::STEPS.load(Ordering::SeqCst), 3);
        assert_eq!(plug::CANCELS.load(Ordering::SeqCst), 0);
    });
}

#[test]
fn a_step_that_returns_pending_and_wakes_nothing_parks_its_call() {
    let steps = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen = Arc::clone(&steps);
    let pack = made(script_step(move |_call| {
        seen.fetch_add(1, Ordering::SeqCst);
        RV_PENDING
    }));
    let call = test_call("tool");
    let mut poller = CallPoller::new(&*pack, &call);

    poller.poll_pending();
    assert_eq!(poller.wakes(), 0);
    assert_eq!(steps.load(Ordering::SeqCst), 1);

    poller.poll_pending();
    assert_eq!(steps.load(Ordering::SeqCst), 2);
    assert_eq!(poller.wakes(), 0);
}

#[test]
#[should_panic(expected = "nothing woke its task within 50ms")]
fn a_call_that_parks_and_is_never_woken_fails_its_test_at_the_limit() {
    let steps = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen = Arc::clone(&steps);
    let pack = made(script_step(move |call| {
        if seen.fetch_add(1, Ordering::SeqCst) < 99 {
            return RV_PENDING;
        }
        finish(call, RV_RESULT_TRUSTED, "stepped though nothing woke it")
    }));
    let call = test_call("tool");
    let _never = block_on_within(
        pack.call(call.context(), json!({})),
        Duration::from_millis(50),
    );
}

#[test]
fn a_wake_while_a_call_is_parked_wakes_its_task_and_the_step_it_asked_for_forgets_it() {
    pack_fake!(
        plug,
        {
            pub(super) static KEPT: Kept = Kept::new();
            pub(super) static STEPS: AtomicUsize = AtomicUsize::new(0);
        },
        new: |call| {
            set_pack_run(call, instance(PACK_TAG));
            add_tool(call, "tool")
        },
        step: |call| {
            KEPT.keep(call);
            if STEPS.fetch_add(1, Ordering::SeqCst) < 2 {
                return RV_PENDING;
            }
            finish(call, RV_RESULT_TRUSTED, "done")
        }
    );
    let pack = made(plug::entry);
    let call = test_call("tool");
    let mut poller = CallPoller::new(&*pack, &call);

    poller.poll_pending();
    assert_eq!(poller.wakes(), 0);
    assert!(plug::KEPT.wake());
    assert_eq!(poller.wakes(), 1);
    assert!(plug::KEPT.wake());
    assert_eq!(poller.wakes(), 1);
    assert_eq!(plug::STEPS.load(Ordering::SeqCst), 1);

    poller.poll_pending();
    assert_eq!(plug::STEPS.load(Ordering::SeqCst), 2);
    assert_eq!(poller.wakes(), 1);

    assert!(plug::KEPT.wake());
    assert_eq!(poller.wakes(), 2);
    let result = poller.poll_ready();
    assert_eq!(result.expect("the call succeeds").text(), "done");
}

#[test]
fn a_parked_call_gets_its_next_step_when_another_thread_wakes_it() {
    pack_fake!(
        plug,
        {
            pub(super) static KEPT: Kept = Kept::new();
            pub(super) static STEPS: AtomicUsize = AtomicUsize::new(0);
        },
        new: |call| {
            set_pack_run(call, instance(PACK_TAG));
            add_tool(call, "tool")
        },
        step: |call| {
            if STEPS.fetch_add(1, Ordering::SeqCst) == 0 {
                KEPT.keep(call);
                return RV_PENDING;
            }
            finish(call, RV_RESULT_TRUSTED, "done")
        }
    );
    let pack = made(plug::entry);
    let call = test_call("tool");
    let mut poller = CallPoller::new(&*pack, &call);

    poller.poll_pending();
    assert_eq!(poller.wakes(), 0);
    let woke = thread::spawn(|| plug::KEPT.wake())
        .join()
        .expect("the waking thread finishes");
    assert!(woke);
    assert_eq!(poller.wakes(), 1);
    assert_eq!(plug::STEPS.load(Ordering::SeqCst), 1);
    let result = poller.poll_ready();
    assert_eq!(result.expect("the call succeeds").text(), "done");
    assert_eq!(plug::STEPS.load(Ordering::SeqCst), 2);
}

#[test]
fn a_call_stays_parked_until_a_thread_of_its_plugin_wakes_it() {
    pack_fake!(
        plug,
        {
            pub(super) static KEPT: Kept = Kept::new();
            pub(super) static RELEASED: AtomicUsize = AtomicUsize::new(0);
            pub(super) static WAKING: Mutex<Option<std::thread::JoinHandle<()>>> =
                Mutex::new(None);
        },
        new: |call| {
            set_pack_run(call, instance(PACK_TAG));
            add_tool(call, "tool")
        },
        step: |call| {
            if tool_call(call).is_null() {
                set_tool_call(call, instance(0x300));
                KEPT.keep(call);
                let waking = std::thread::spawn(|| {
                    std::thread::sleep(std::time::Duration::from_millis(50));
                    RELEASED.store(1, Ordering::SeqCst);
                    KEPT.wake();
                });
                if let Ok(mut handle) = WAKING.lock() {
                    *handle = Some(waking);
                }
                return RV_PENDING;
            }
            let said = if RELEASED.load(Ordering::SeqCst) == 1 {
                "woken"
            } else {
                "stepped before the wake"
            };
            finish(call, RV_RESULT_TRUSTED, said)
        }
    );
    let pack = made(plug::entry);
    let output = call_tool(&*pack, "tool", json!({})).expect("the call succeeds");
    assert_eq!(output.text(), "woken");
    let waking = plug::WAKING.lock().expect("the lock holds").take();
    waking
        .expect("the first step started the thread")
        .join()
        .expect("the waking thread finishes");
}

#[test]
fn a_wake_while_a_file_request_waits_sends_no_step_and_the_answer_brings_the_next_one() {
    pack_fake!(
        plug,
        {
            pub(super) static KEPT: Kept = Kept::new();
            pub(super) static STEPS: AtomicUsize = AtomicUsize::new(0);
        },
        new: |call| {
            set_pack_run(call, instance(PACK_TAG));
            add_tool(call, "tool")
        },
        step: |call| {
            if STEPS.fetch_add(1, Ordering::SeqCst) == 0 {
                KEPT.keep(call);
                wake_call(call);
                ask_file(call, FileReq::Read("/notes/a.md", 2, 3));
                return RV_PENDING;
            }
            let ans = file_answer(call, FileReq::Read("/notes/a.md", 2, 3));
            finish(call, RV_RESULT_UNTRUSTED, &format!("{ans:?}"))
        }
    );
    let pack = made(plug::entry);
    let call = test_call("tool");
    let files = HeldFiles::default();
    let mut poller = CallPoller::over_files(&*pack, &call, &files);

    poller.poll_pending();
    assert_eq!(files.asked().len(), 1);
    assert_eq!(poller.wakes(), 0);

    assert!(plug::KEPT.wake());
    let woke = thread::spawn(|| plug::KEPT.wake())
        .join()
        .expect("the waking thread finishes");
    assert!(woke);
    assert_eq!(poller.wakes(), 0);
    poller.poll_pending();
    assert_eq!(plug::STEPS.load(Ordering::SeqCst), 1);

    files.answer(0, Ok(VfsOutcome::Bytes(b"llo".to_vec())));
    assert_eq!(poller.wakes(), 1);
    let result = poller.poll_ready();
    assert_eq!(
        result.expect("the call succeeds").text(),
        format!("Some(Ok(Bytes({:?})))", b"llo")
    );
    assert_eq!(plug::STEPS.load(Ordering::SeqCst), 2);
    assert_eq!(files.asked().len(), 1);
}

#[test]
fn a_wake_inside_the_cancel_returns_and_wakes_no_task() {
    pack_fake!(
        plug,
        {
            pub(super) static KEPT: Kept = Kept::new();
            pub(super) static WOKE_IN_CANCEL: AtomicUsize = AtomicUsize::new(0);
        },
        new: |call| {
            set_pack_run(call, instance(PACK_TAG));
            add_tool(call, "tool")
        },
        step: |call| {
            KEPT.keep(call);
            set_tool_call(call, instance(0x300));
            RV_PENDING
        },
        cancel: |_call| WOKE_IN_CANCEL.store(usize::from(KEPT.wake()), Ordering::SeqCst)
    );
    unblocked("the cancel of a call whose Plugin wakes it", || {
        let pack = made(plug::entry);
        let call = test_call("tool");
        let mut poller = CallPoller::new(&*pack, &call);
        poller.poll_pending();
        assert_eq!(poller.wakes(), 0);

        drop(poller);
        assert_eq!(plug::CANCELS.load(Ordering::SeqCst), 1);
        assert_eq!(plug::WOKE_IN_CANCEL.load(Ordering::SeqCst), 1);

        let next = test_call("tool");
        let mut next_poller = CallPoller::new(&*pack, &next);
        next_poller.poll_pending();
        assert_eq!(next_poller.wakes(), 0);
    });
}

#[test]
fn the_slots_outlive_the_unload_so_a_wake_inside_it_reaches_live_memory() {
    pack_fake!(
        plug,
        {
            pub(super) static KEPT: Kept = Kept::new();
            pub(super) static SLOT: Mutex<Option<std::sync::Weak<crate::call::Parked>>> =
                Mutex::new(None);
            pub(super) static ALIVE_IN_UNLOAD: AtomicUsize = AtomicUsize::new(0);
        },
        new: |call| {
            set_pack_run(call, instance(PACK_TAG));
            add_tool(call, "tool")
        },
        step: |call| {
            KEPT.keep(call);
            if let Ok(mut slot) = SLOT.lock() {
                *slot = Some(super::slot_behind(step_args(call).waker.ctx));
            }
            finish(call, RV_RESULT_TRUSTED, "done")
        },
        unload: |_call| {
            let alive = SLOT
                .lock()
                .is_ok_and(|slot| slot.as_ref().is_some_and(|slot| slot.strong_count() > 0));
            ALIVE_IN_UNLOAD.store(if alive { 1 } else { 2 }, Ordering::SeqCst);
            if alive {
                KEPT.wake();
            }
        }
    );
    unblocked("the unload of a Plugin that wakes a call", || {
        let (plugin, pack) = made_with(plug::entry, &HostResources::new());
        call_tool(&*pack, "tool", json!({})).expect("the call succeeds");
        let slot = plug::SLOT
            .lock()
            .expect("the lock holds")
            .clone()
            .expect("the step kept a handle on its slot");

        drop(pack);
        assert_eq!(plug::DELETES.load(Ordering::SeqCst), 1);
        assert!(slot.strong_count() > 0);
        assert!(plug::KEPT.wake());

        drop(plugin);
        assert_eq!(plug::UNLOADS.load(Ordering::SeqCst), 1);
        assert_eq!(plug::ALIVE_IN_UNLOAD.load(Ordering::SeqCst), 1);
        assert_eq!(slot.strong_count(), 0);
    });
}

#[test]
fn a_wake_after_its_call_ended_is_harmless_and_costs_the_next_call_in_the_slot_one_step() {
    pack_fake!(
        plug,
        {
            pub(super) static KEPT: Kept = Kept::new();
            pub(super) static STEPS: AtomicUsize = AtomicUsize::new(0);
            pub(super) static PARKS_CTX: AtomicPtr<c_void> = AtomicPtr::new(ptr::null_mut());
        },
        new: |call| {
            set_pack_run(call, instance(PACK_TAG));
            add_tool(call, "keeps");
            add_tool(call, "parks")
        },
        step: |call| {
            if text(step_args(call).tool) == "keeps" {
                KEPT.keep(call);
                return finish(call, RV_RESULT_TRUSTED, "kept");
            }
            PARKS_CTX.store(step_args(call).waker.ctx, Ordering::SeqCst);
            if STEPS.fetch_add(1, Ordering::SeqCst) == 0 {
                return RV_PENDING;
            }
            finish(call, RV_RESULT_TRUSTED, "done")
        }
    );
    let (plugin, pack) = made_with(plug::entry, &HostResources::new());
    let output = call_tool(&*pack, "keeps", json!({})).expect("the first call succeeds");
    assert_eq!(output.text(), "kept");
    assert!(plug::KEPT.wake());

    let call = test_call("parks");
    let mut poller = CallPoller::new(&*pack, &call);
    poller.poll_pending();
    assert_eq!(plug::PARKS_CTX.load(Ordering::SeqCst), plug::KEPT.ctx());
    assert_eq!(poller.wakes(), 0);

    assert!(plug::KEPT.wake());
    assert_eq!(poller.wakes(), 1);
    let result = poller.poll_ready();
    assert_eq!(result.expect("the later call succeeds").text(), "done");
    assert_eq!(plug::STEPS.load(Ordering::SeqCst), 2);
    assert_eq!(plugin.slots.made(), 1);
}

#[test]
fn calls_in_a_row_take_one_slot_and_calls_in_flight_at_once_hold_one_each() {
    pack_fake!(
        plug,
        {
            pub(super) static CTXS: Mutex<Vec<usize>> = Mutex::new(Vec::new());
        },
        new: |call| {
            set_pack_run(call, instance(PACK_TAG));
            add_tool(call, "quick");
            add_tool(call, "parks")
        },
        step: |call| {
            if let Ok(mut ctxs) = CTXS.lock() {
                ctxs.push(step_args(call).waker.ctx.addr());
            }
            if text(step_args(call).tool) == "parks" {
                return RV_PENDING;
            }
            finish(call, RV_RESULT_TRUSTED, "done")
        }
    );
    fn last(count: usize) -> Vec<usize> {
        let ctxs = plug::CTXS.lock().expect("the lock holds");
        ctxs[ctxs.len() - count..].to_vec()
    }
    let (plugin, pack) = made_with(plug::entry, &HostResources::new());

    for _ in 0..100 {
        call_tool(&*pack, "quick", json!({})).expect("the call succeeds");
    }
    assert_eq!(plugin.slots.made(), 1);
    let one = last(100);
    assert!(one.iter().all(|ctx| *ctx == one[0]), "{one:?}");

    for round in 0..2 {
        let (first, second) = (test_call("parks"), test_call("parks"));
        let mut one_call = CallPoller::new(&*pack, &first);
        let mut other_call = CallPoller::new(&*pack, &second);
        one_call.poll_pending();
        other_call.poll_pending();
        let two = last(2);
        assert_ne!(two[0], two[1], "round {round}");
        assert_eq!(plugin.slots.made(), 2, "round {round}");
        drop((one_call, other_call));
        for _ in 0..10 {
            call_tool(&*pack, "quick", json!({})).expect("the call succeeds");
        }
        assert_eq!(plugin.slots.made(), 2, "round {round}");
    }
}
