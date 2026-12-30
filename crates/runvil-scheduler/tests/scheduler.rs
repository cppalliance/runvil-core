//! Exercise the collection through its public interface, without a runtime.

use std::future::{pending, poll_fn, ready};
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, Wake, Waker};

use runvil_scheduler::{DuplicateKey, Lane, Scheduler};

#[test]
fn admission_respects_the_cap_and_refills_by_key() {
    let mut jobs = Scheduler::new(NonZeroUsize::new(2).unwrap());
    let started = Arc::new(Mutex::new(Vec::new()));
    for key in [8, 9, 5, 3, 4] {
        let starts = Arc::clone(&started);
        jobs.submit(key, Lane::Capped, async move {
            starts.lock().unwrap().push(key);
            pending::<()>().await;
        })
        .unwrap();
    }
    jobs.submit(6, Lane::Immediate, ready(())).unwrap();
    assert!(started.lock().unwrap().is_empty());
    assert_eq!(jobs.len(), 6);
    assert!(matches!(jobs.try_next(), Some((6, Ok(())))));
    assert!(jobs.try_next().is_none());
    assert_eq!(*started.lock().unwrap(), [8, 9]);
    assert_eq!(jobs.cancel(&[9]), [9]);
    assert!(jobs.try_next().is_none());
    assert_eq!(*started.lock().unwrap(), [8, 9, 3]);
    assert_eq!(jobs.cancel(&[8, 3]), [8, 3]);
    assert!(jobs.try_next().is_none());
    assert_eq!(*started.lock().unwrap(), [8, 9, 3, 4, 5]);
}

#[test]
fn group_cancellation_removes_waiters_before_refill() {
    let mut jobs = Scheduler::new(NonZeroUsize::MIN);
    let waiting = Arc::new(());
    let held = Arc::clone(&waiting);
    jobs.submit(7, Lane::Capped, pending()).unwrap();
    jobs.submit(1, Lane::Capped, async move {
        drop(held);
        panic!("withdrawn waiter was polled")
    })
    .unwrap();
    jobs.submit(2, Lane::Capped, ready("survivor")).unwrap();
    jobs.submit(4, Lane::Immediate, pending()).unwrap();
    assert!(jobs.try_next().is_none());
    assert_eq!(jobs.cancel(&[7, 4, 7, 99, 1, 4]), [7, 4, 1]);
    // A prematurely admitted waiter would still be held by the abortable set.
    assert_eq!(Arc::strong_count(&waiting), 1);
    assert_eq!(jobs.len(), 1);
    assert!(matches!(jobs.try_next(), Some((2, Ok("survivor")))));
    assert!(jobs.is_empty());
    assert!(jobs.cancel(&[1, 2, 4, 7]).is_empty());
    assert!(matches!(
        jobs.poll_next(&mut Context::from_waker(Waker::noop())),
        Poll::Ready(None)
    ));
}

#[test]
fn duplicates_leave_active_and_waiting_jobs_in_place() {
    let mut jobs = Scheduler::new(NonZeroUsize::MIN);
    jobs.submit(1, Lane::Capped, ready("first")).unwrap();
    jobs.submit(2, Lane::Capped, ready("second")).unwrap();
    for key in [1, 2] {
        assert_eq!(
            jobs.submit(key, Lane::Immediate, ready("replacement")),
            Err(DuplicateKey)
        );
    }
    assert_eq!(jobs.len(), 2);
    assert!(matches!(jobs.try_next(), Some((1, Ok("first")))));
    jobs.submit(1, Lane::Capped, ready("third")).unwrap();
    assert!(matches!(jobs.try_next(), Some((2, Ok("second")))));
    assert!(matches!(jobs.try_next(), Some((1, Ok("third")))));
    assert!(jobs.try_next().is_none());
}

#[test]
fn panic_returns_its_payload_and_releases_a_slot() {
    let mut jobs = Scheduler::new(NonZeroUsize::MIN);
    jobs.submit(1, Lane::Capped, async { std::panic::panic_any(42_u32) })
        .unwrap();
    jobs.submit(2, Lane::Capped, ready(())).unwrap();
    let Some((1, Err(payload))) = jobs.try_next() else {
        panic!("expected a panic for the first job");
    };
    assert_eq!(payload.downcast_ref::<u32>(), Some(&42));
    assert!(matches!(jobs.try_next(), Some((2, Ok(())))));
    assert!(jobs.is_empty());
}

#[derive(Default)]
struct Gate {
    waker: Mutex<Option<Waker>>,
    open: AtomicBool,
}

impl Gate {
    fn waiter(&self) -> MutexGuard<'_, Option<Waker>> {
        self.waker.lock().unwrap_or_else(PoisonError::into_inner)
    }

    async fn wait(self: Arc<Self>) -> &'static str {
        poll_fn(|cx| {
            *self.waiter() = Some(cx.waker().clone());
            if self.open.load(Ordering::Acquire) {
                Poll::Ready("opened")
            } else {
                Poll::Pending
            }
        })
        .await
    }

    fn open(&self) {
        self.open.store(true, Ordering::Release);
        let Some(waiter) = self.waiter().take() else {
            panic!("gate opened before the first poll")
        };
        waiter.wake();
    }
}

#[test]
fn canceled_wakes_cannot_complete_or_remove_a_reused_key() {
    for before_cancel in [true, false] {
        let mut jobs = Scheduler::new(NonZeroUsize::MIN);
        let old = Arc::new(Gate::default());
        jobs.submit(1, Lane::Capped, Arc::clone(&old).wait())
            .unwrap();
        assert!(jobs.try_next().is_none());
        if before_cancel {
            old.open();
        }
        assert_eq!(jobs.cancel(&[1]), [1]);
        assert!(jobs.is_empty());
        jobs.submit(1, Lane::Capped, ready("new")).unwrap();
        if !before_cancel {
            old.open();
        }
        assert!(matches!(jobs.try_next(), Some((1, Ok("new")))));
        assert!(jobs.try_next().is_none());
        assert!(jobs.is_empty());
    }
}

#[derive(Default)]
struct Notified(AtomicBool);

impl Wake for Notified {
    fn wake(self: Arc<Self>) {
        self.0.store(true, Ordering::Release);
    }
}

#[test]
fn probing_preserves_the_last_pending_pollers_wakeup() {
    let mut jobs = Scheduler::new(NonZeroUsize::MIN);
    let gate = Arc::new(Gate::default());
    jobs.submit(1, Lane::Immediate, Arc::clone(&gate).wait())
        .unwrap();
    let first = Arc::new(Notified::default());
    let second = Arc::new(Notified::default());
    let first_waker = Waker::from(Arc::clone(&first));
    let second_waker = Waker::from(Arc::clone(&second));
    let mut cx = Context::from_waker(&second_waker);
    assert!(jobs.try_next().is_none());
    assert!(
        jobs.poll_next(&mut Context::from_waker(&first_waker))
            .is_pending()
    );
    assert!(jobs.try_next().is_none());
    assert!(jobs.poll_next(&mut cx).is_pending());
    assert!(jobs.try_next().is_none());
    gate.open();
    assert!(!first.0.load(Ordering::Acquire));
    assert!(second.0.load(Ordering::Acquire));
    assert!(matches!(
        jobs.poll_next(&mut cx),
        Poll::Ready(Some((1, Ok("opened"))))
    ));
    assert!(matches!(jobs.poll_next(&mut cx), Poll::Ready(None)));
}

#[test]
fn a_bounded_probe_finds_a_ready_job_behind_self_waking_jobs() {
    let mut jobs = Scheduler::new(NonZeroUsize::MIN);
    for key in 0..12 {
        let mut polls = 0;
        jobs.submit(
            key,
            Lane::Immediate,
            poll_fn(move |cx| {
                polls += 1;
                assert!(
                    polls < 100,
                    "a probe must yield even under continuous wakes"
                );
                cx.waker().wake_by_ref();
                Poll::Pending
            }),
        )
        .unwrap();
    }
    jobs.submit(12, Lane::Immediate, ready(())).unwrap();
    assert!(matches!(jobs.try_next(), Some((12, Ok(())))));
    assert!(jobs.try_next().is_none());
    assert_eq!(jobs.len(), 12);
}

#[test]
fn dropping_releases_active_waiting_and_aborted_jobs() {
    let mut jobs = Scheduler::new(NonZeroUsize::MIN);
    let resource = Arc::new(());
    for (key, lane) in [(1, Lane::Capped), (2, Lane::Capped), (3, Lane::Immediate)] {
        let held = Arc::clone(&resource);
        jobs.submit(key, lane, async move {
            pending::<()>().await;
            drop(held);
        })
        .unwrap();
    }
    assert!(jobs.try_next().is_none());
    assert_eq!(jobs.cancel(&[3]), [3]);
    drop(jobs);
    assert_eq!(Arc::strong_count(&resource), 1);
}
