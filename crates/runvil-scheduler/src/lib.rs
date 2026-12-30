//! Drive keyed futures in the caller's task. Submit work, then promptly poll
//! [`Scheduler::poll_next`] (for example with [`std::future::poll_fn`]).
//! [`Scheduler::try_next`] can drain ready results before handling another
//! input. Both operations poll jobs inline, so each job must yield promptly.
//!
//! The caller chooses which keys to cancel and how to handle a panic.
//! Dropping the scheduler drops all remaining futures.

use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;
use std::num::NonZeroUsize;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll, Wake, Waker, ready};

use futures_util::future::{AbortHandle, Abortable, BoxFuture, FutureExt as _};
use futures_util::stream::{FuturesUnordered, StreamExt as _};
use futures_util::task::AtomicWaker;

/// Admission policy for one job.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Lane {
    /// Admit immediately, independently of the cap.
    Immediate,
    /// Use a slot or wait for one. Waiting jobs enter in ascending key order.
    Capped,
}

/// A submitted key already identifies an outstanding job.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DuplicateKey;

impl fmt::Display for DuplicateKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the job key is already outstanding")
    }
}

impl std::error::Error for DuplicateKey {}

/// The submitted key and either its output or the panic caught while polling.
pub type Completion<K, T> = (K, std::thread::Result<T>);

/// A collection of futures polled by one caller, with a shared cap for
/// [`Lane::Capped`] jobs. Keys may be reused after completion or cancellation.
pub struct Scheduler<K, T> {
    inner: State<K, T>,
    signal: Arc<Signal>,
    waker: Waker,
}

type Job<K, T> = BoxFuture<'static, Completion<K, T>>;

struct State<K, T> {
    cap: NonZeroUsize,
    running_capped: usize,
    waiting: BTreeMap<K, Job<K, T>>,
    active: BTreeMap<K, (Lane, AbortHandle)>,
    futures: FuturesUnordered<Abortable<Job<K, T>>>,
}

impl<K, T> fmt::Debug for Scheduler<K, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Scheduler")
            .field("cap", &self.inner.cap)
            .field("active", &self.inner.active.len())
            .field("waiting", &self.inner.waiting.len())
            .finish_non_exhaustive()
    }
}

impl<K, T> Scheduler<K, T>
where
    K: Copy + Ord + Send + 'static,
    T: Send + 'static,
{
    /// Create an empty scheduler with room for `cap` concurrent capped jobs.
    #[must_use]
    pub fn new(cap: NonZeroUsize) -> Self {
        let signal = Arc::new(Signal::default());
        Self {
            inner: State {
                cap,
                running_capped: 0,
                waiting: BTreeMap::new(),
                active: BTreeMap::new(),
                futures: FuturesUnordered::new(),
            },
            waker: Waker::from(Arc::clone(&signal)),
            signal,
        }
    }

    /// Register a job without polling it. Poll promptly after submitting.
    ///
    /// # Errors
    ///
    /// Returns [`DuplicateKey`] if `key` is active or waiting. The original
    /// job stays in place and the new future is dropped unpolled.
    pub fn submit(
        &mut self,
        key: K,
        lane: Lane,
        job: impl Future<Output = T> + Send + 'static,
    ) -> Result<(), DuplicateKey> {
        let state = &mut self.inner;
        if state.active.contains_key(&key) || state.waiting.contains_key(&key) {
            return Err(DuplicateKey);
        }
        let job = AssertUnwindSafe(job)
            .catch_unwind()
            .map(move |result| (key, result))
            .boxed();
        if lane == Lane::Capped && state.running_capped == state.cap.get() {
            state.waiting.insert(key, job);
        } else {
            state.admit(key, lane, job);
        }
        Ok(())
    }

    /// Cancel a group before refilling any slots. Returns each removed key
    /// once, in caller order. Waiting jobs are dropped unpolled. Active jobs
    /// are aborted and reclaimed on a subsequent poll or drop.
    ///
    /// Canceled jobs never produce a completion. A remote action may already
    /// have happened when local waiting ends.
    pub fn cancel(&mut self, keys: &[K]) -> Vec<K> {
        let state = &mut self.inner;
        let mut removed = Vec::new();
        for &key in keys {
            if let Some((lane, handle)) = state.active.remove(&key) {
                handle.abort();
                state.release(lane);
            } else if state.waiting.remove(&key).is_none() {
                continue;
            }
            removed.push(key);
        }
        state.refill();
        removed
    }

    /// Return one completion, `Ready(None)` when empty, or `Pending` with
    /// the caller's waker registered for progress. Poll again after a
    /// completion to drive any newly admitted job.
    pub fn poll_next(&mut self, cx: &mut Context<'_>) -> Poll<Option<Completion<K, T>>> {
        self.signal.caller.register(cx.waker());
        let result = self.inner.poll(&mut Context::from_waker(&self.waker));
        if result.is_ready() {
            self.signal.caller.take();
        }
        result
    }

    /// Make a bounded, nonblocking attempt to obtain one completion. This
    /// may advance jobs. `None` means this probe found no completion; use
    /// [`Self::is_empty`] to check whether work remains.
    pub fn try_next(&mut self) -> Option<Completion<K, T>> {
        // FuturesUnordered can yield after two self-waking jobs. Give the
        // ready queue a full turn plus a few retries for concurrent wakes,
        // but never spin forever on a job that wakes on every poll.
        let passes = self.inner.futures.len().div_ceil(2).saturating_add(4);
        let mut cx = Context::from_waker(&self.waker);
        for _ in 0..passes {
            self.signal.woken.store(false, Ordering::Relaxed);
            if let Poll::Ready(result) = self.inner.poll(&mut cx) {
                return result;
            }
            if !self.signal.woken.load(Ordering::Acquire) {
                break;
            }
        }
        None
    }

    /// Count outstanding jobs, including those waiting for a slot.
    #[must_use]
    pub fn len(&self) -> usize {
        self.inner.active.len() + self.inner.waiting.len()
    }

    /// Whether all submitted jobs have completed or been canceled.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl<K: Copy + Ord, T> State<K, T> {
    fn admit(&mut self, key: K, lane: Lane, job: Job<K, T>) {
        let (handle, registration) = AbortHandle::new_pair();
        self.active.insert(key, (lane, handle));
        self.futures.push(Abortable::new(job, registration));
        if lane == Lane::Capped {
            self.running_capped += 1;
        }
    }

    fn release(&mut self, lane: Lane) {
        if lane == Lane::Capped {
            self.running_capped -= 1;
        }
    }

    fn refill(&mut self) {
        while self.running_capped < self.cap.get() {
            let Some((key, job)) = self.waiting.pop_first() else {
                break;
            };
            self.admit(key, Lane::Capped, job);
        }
    }

    fn poll(&mut self, cx: &mut Context<'_>) -> Poll<Option<Completion<K, T>>> {
        if self.active.is_empty() {
            // Only aborted futures may remain. Their wakes can still race
            // with this poll, but an empty scheduler must return immediately.
            if !self.futures.is_empty() {
                self.futures.clear();
            }
            return Poll::Ready(None);
        }
        loop {
            // The key is inside Abortable. An old cancellation can only
            // yield Err, so it cannot remove a newer job with the same key.
            let Some(result) = ready!(self.futures.poll_next_unpin(cx)) else {
                unreachable!("every active job has a future")
            };
            let Ok((key, output)) = result else {
                continue;
            };
            let Some((lane, _)) = self.active.remove(&key) else {
                unreachable!("only active jobs produce completions")
            };
            self.release(lane);
            self.refill();
            return Poll::Ready(Some((key, output)));
        }
    }
}

// Use one waker for both paths. A probe can see cooperative yields without
// replacing the caller waiting for progress after a pending poll.
#[derive(Default)]
struct Signal {
    woken: AtomicBool,
    caller: AtomicWaker,
}

impl Wake for Signal {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.woken.store(true, Ordering::Release);
        self.caller.wake();
    }
}
