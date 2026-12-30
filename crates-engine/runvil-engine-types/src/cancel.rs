//! A synchronous, tree-structured cancellation flag that the Engine polls
//! and callers can also await.
//!
//! Because the Engine is a pure state machine, it checks a flag between
//! chain steps and from the Lua instruction hook rather than awaiting a
//! cancellation future. [`CancelHandle`] is that flag: the caller cancels
//! it from any thread, arranges handles in a parent-child tree to cancel
//! runs together or individually, and awaits [`CancelHandle::canceled`]
//! when async code needs to wait on the same signal instead of polling on
//! a timer.
//!
//! Reach for this module when canceling an entire run or a group of runs
//! (for example, passing a handle to `RunParams::with_cancel` and keeping
//! a clone to trigger it). Pick something else for finer-grained stops:
//!
//! - To stop a single task inside a run, use `tasks.cancel` in Lua; every
//!   task in a run shares that run's handle.
//! - To abort one non-withdrawn awaited effect without tearing down the
//!   run, answer it with `EffectAnswer::Dropped`, which resumes its chain
//!   with `ErrorCode::Canceled` while leaving the handle clear (except
//!   `VfsAsker::Tool`, which leaves the tool call open). See `Run::resume`
//!   for the full rule.
//!
//! A caller that already cancels through another async token bridges it
//! by calling [`CancelHandle::cancel`] when that token fires.

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll, Waker};

#[cfg(test)]
#[path = "cancel-tests.rs"]
mod tests;

/// The source of each [`Canceled`]'s registration key.
static NEXT_WAITER: AtomicU64 = AtomicU64::new(0);

/// A cloneable handle to one cancellation flag in a parent-child tree.
///
/// Use a `CancelHandle` to signal cancellation from any thread, poll it
/// cheaply in synchronous loops (such as the Engine's step loop and Lua
/// instruction hook), or hand out scoped child handles for individual runs.
///
/// # Behavior
///
/// - **Shared state.** [`Clone`] returns another handle to the same flag,
///   so canceling any clone cancels every clone of that node.
/// - **Downward propagation.** [`child`](Self::child) creates a handle that
///   reports canceled when its own flag or any ancestor's flag is set.
///   Canceling a child affects only that child and its descendants, leaving
///   parents and siblings active. Children nest to any depth, and a child
///   created after its parent is canceled starts canceled.
/// - **One-way and repeatable.** Calling [`cancel`](Self::cancel) multiple
///   times has the effect of one call. Once
///   [`is_canceled`](Self::is_canceled) returns `true`, it returns `true`
///   on every later call.
/// - **Awaitable.** [`canceled`](Self::canceled) returns a [`Canceled`]
///   future that wakes directly on cancel so async callers can select over
///   it alongside other event sources.
/// - **Ownership and cleanup.** Each child retains its parent link, and
///   dropping a handle releases its reference. Deep chains drop iteratively
///   so releasing a long branch stays within the caller's stack.
///
/// # Performance and caller duties
///
/// Checking cancellation is lock-free and performs up to one atomic acquire
/// load per level from this handle up to the root, stopping at the first
/// canceled node. Keep the tree shallow when polling from hot paths such
/// as a Lua instruction hook.
///
/// The handle manages thread safety, downward propagation, waker cleanup,
/// and iterative drops automatically. The caller keeps its own clone to
/// trigger cancellation and bridges any external cancellation token by
/// calling [`cancel`](Self::cancel).
///
/// [`Default`] returns an uncanceled root handle equivalent to
/// [`new`](Self::new). [`fmt::Debug`] formats `canceled` (the effective
/// state, including ancestors) and `depth` (hops to the root).
#[derive(Clone, Default)]
pub struct CancelHandle {
    inner: Arc<Node>,
}

/// One flag in the tree. `parent` is `None` at the root.
#[derive(Default)]
struct Node {
    canceled: AtomicBool,
    parent: Option<Arc<Node>>,
    /// The wakers of the [`Canceled`] futures waiting on this node or on
    /// a descendant, one per waiter key: a waiter registers on every node
    /// up its chain, since a cancel anywhere on the chain completes it,
    /// and a waker may itself own a handle. A cancel drains this node; a waiter
    /// dropped first removes its own entries.
    wakers: Mutex<Vec<(u64, Waker)>>,
}

impl Drop for Node {
    fn drop(&mut self) {
        // Detach each unique parent before dropping it. Otherwise the last
        // leaf can recursively drop the entire chain on its caller's stack.
        let mut next = self.parent.take();
        while let Some(parent) = next {
            let Some(mut node) = Arc::into_inner(parent) else {
                break;
            };
            next = node.parent.take();
        }
    }
}

impl Node {
    /// This node and each of its ancestors, nearest first.
    fn chain(&self) -> impl Iterator<Item = &Node> {
        std::iter::successors(Some(self), |node| node.parent.as_deref())
    }

    fn is_canceled(&self) -> bool {
        let mut node = self;
        loop {
            if node.canceled.load(Ordering::Acquire) {
                return true;
            }
            match &node.parent {
                Some(parent) => node = parent,
                None => return false,
            }
        }
    }

    /// Registers the latest `waker` for waiter `key`.
    ///
    /// Entries are keyed by waiter rather than deduplicated by
    /// `will_wake`: two waiters polled by one task hand in equivalent
    /// wakers, and dropping one must not remove the entry the other needs.
    fn register(&self, key: u64, waker: &Waker) {
        // Clone and drop can reenter this node. Declare the spare first
        // so the guard drops before the waker we swap out.
        let mut spare = waker.clone();
        let mut wakers = self.wakers.lock().unwrap_or_else(PoisonError::into_inner);
        match wakers.iter_mut().find(|(known, _)| *known == key) {
            Some((_, known)) => std::mem::swap(known, &mut spare),
            None => wakers.push((key, spare)),
        }
    }

    /// Removes waiter `key`'s entry; a no-op once a cancel drained it.
    fn deregister(&self, key: u64) {
        let mut wakers = self.wakers.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(index) = wakers.iter().position(|(known, _)| *known == key) {
            let removed = wakers.remove(index);
            drop(wakers);
            drop(removed);
        }
    }
}

/// A future that completes when its [`CancelHandle`] (or any ancestor) is
/// canceled.
///
/// Created by [`CancelHandle::canceled`]. Use it in async code to await or
/// select over cancellation alongside other event sources instead of
/// polling on a timer.
///
/// A `Canceled` owns a clone of the handle it came from and is [`Unpin`],
/// so the caller can hold it across awaits or poll it directly. While
/// incomplete, each poll registers the latest waker on every node up the
/// handle's chain before checking cancellation; once the handle reports
/// canceled, it drops both its registrations and its cloned handle before
/// returning `Poll::Ready(())`. Each `Canceled` uses its own registration
/// key, so dropping one of two waiters polled by the same task leaves the
/// other registered.
///
/// Dropping an incomplete future automatically removes its registrations
/// from every node. Letting it complete does the same, even while the
/// caller keeps holding the completed future afterward. Polling it again
/// after `Poll::Ready(())` keeps returning `Poll::Ready(())`. Because each
/// ancestor node wakes waiters independently, canceling both a child and an
/// ancestor before the next poll can wake the task more than once.
#[derive(Debug)]
#[must_use = "futures do nothing unless polled"]
pub struct Canceled {
    waiter: Option<Waiter>,
}

/// A [`Canceled`]'s handle and registration key. Dropping it removes the
/// key's entries from every node up the chain.
///
/// The `Drop` sits here rather than on `Canceled` because a `Drop` impl
/// on `Canceled` would enter the facade's public API listing.
#[derive(Debug)]
struct Waiter {
    handle: CancelHandle,
    key: u64,
}

impl Drop for Waiter {
    fn drop(&mut self) {
        for node in self.handle.inner.chain() {
            node.deregister(self.key);
        }
    }
}

impl Future for Canceled {
    type Output = ();

    /// While incomplete, registers `cx.waker()` on every node up the chain
    /// before checking cancellation. When canceled, drops its registrations
    /// and handle clone before returning `Poll::Ready(())`, and keeps
    /// returning `Poll::Ready(())` on every later poll.
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let state = self.get_mut();
        let Some(waiter) = &state.waiter else {
            return Poll::Ready(());
        };
        // Register before reading the flag, so a cancel landing between
        // the two is observed by the read rather than lost.
        for node in waiter.handle.inner.chain() {
            node.register(waiter.key, cx.waker());
        }
        if waiter.handle.is_canceled() {
            // Drop the registrations now, before returning to the caller.
            state.waiter = None;
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    }
}

impl CancelHandle {
    /// Creates an uncanceled root handle independent of every other handle.
    ///
    /// Equivalent to [`Default::default`]. Use `new` to start a fresh
    /// cancellation tree; use [`Clone`] to share an existing flag or
    /// [`child`](Self::child) to branch from one.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a child handle that reports canceled when this handle or any
    /// ancestor is canceled.
    ///
    /// Canceling the returned child affects only that child and its
    /// descendants, leaving this handle, its ancestors, and other children
    /// active. Choose
    /// `child` over [`Clone`] when a sub-operation or run needs its own
    /// stop switch under a shared parent. If this handle is already
    /// canceled, the new child starts canceled.
    ///
    /// In typical Engine usage, each run receives a child of one shared
    /// parent so canceling the parent stops them all; every task inside a
    /// run shares that run's handle, and `tasks.cancel` stops a single task.
    /// Because [`is_canceled`](Self::is_canceled) walks up to the root, keep
    /// nesting shallow on hot polling paths.
    #[must_use]
    pub fn child(&self) -> CancelHandle {
        CancelHandle {
            inner: Arc::new(Node {
                canceled: AtomicBool::new(false),
                parent: Some(Arc::clone(&self.inner)),
                wakers: Mutex::new(Vec::new()),
            }),
        }
    }

    /// Permanently marks this handle (along with all clones and descendants)
    /// canceled and wakes every [`Canceled`] future waiting on this node or
    /// on a descendant.
    ///
    /// Safe to call from any thread and safe to repeat: later calls have
    /// the effect of the first, and ancestors and siblings stay active.
    /// Registered wakers are drained under the node's lock and invoked after
    /// releasing it, so a waker can safely touch this handle without
    /// deadlocking.
    ///
    /// Calling `cancel` only flips the flag and wakes waiters. For an
    /// Engine run, teardown happens on subsequent steps once the Engine
    /// observes the flag.
    pub fn cancel(&self) {
        self.inner.canceled.store(true, Ordering::Release);
        let wakers = std::mem::take(
            &mut *self
                .inner
                .wakers
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        );
        for (_, waker) in wakers {
            waker.wake();
        }
    }

    /// Returns a [`Canceled`] future that completes when this handle reports
    /// canceled.
    ///
    /// Choose `canceled` in async code that waits on cancellation alongside
    /// other futures; choose [`is_canceled`](Self::is_canceled) for
    /// synchronous loops and hooks that only need an immediate snapshot.
    ///
    /// The returned future owns a clone of this handle and registers before
    /// reading the flag on each poll, preventing lost wakeups when
    /// [`cancel`](Self::cancel) races with polling. It resolves to `()` on
    /// its first poll if this handle is already canceled, and cleans up its
    /// registrations automatically on completion or drop.
    pub fn canceled(&self) -> Canceled {
        Canceled {
            waiter: Some(Waiter {
                handle: self.clone(),
                key: NEXT_WAITER.fetch_add(1, Ordering::Relaxed),
            }),
        }
    }

    /// Returns `true` if [`cancel`](Self::cancel) has been called on this
    /// handle, any clone, or any ancestor.
    ///
    /// Choose `is_canceled` for cheap, lock-free checks in synchronous code
    /// such as the Engine's step loop or Lua instruction hook; choose
    /// [`canceled`](Self::canceled) when async code needs to wait for a
    /// change. It performs up to one atomic acquire load per level from
    /// this handle up to the root, stopping at the first canceled node.
    /// Once it returns `true`, every later call returns `true`.
    #[must_use]
    pub fn is_canceled(&self) -> bool {
        self.inner.is_canceled()
    }
}

impl fmt::Debug for CancelHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut depth = 0_usize;
        let mut node = &*self.inner;
        while let Some(parent) = &node.parent {
            depth += 1;
            node = parent;
        }
        f.debug_struct("CancelHandle")
            .field("canceled", &self.is_canceled())
            .field("depth", &depth)
            .finish()
    }
}
