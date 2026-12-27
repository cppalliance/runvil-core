//! The synchronous cancellation handle the Engine observes.
//!
//! The Engine is a pure state machine, so it polls a flag between chain
//! steps and from the Lua instruction hook rather than awaiting a
//! cancellation; the caller sets that flag from whichever thread it likes.
//! [`CancelHandle`] is that flag, arranged as a tree so a caller that runs
//! several runs can give each one a child of a shared parent, and cancel
//! them together or one at a time. Every task of a run shares the run's
//! handle; `tasks.cancel` stops a single task.
//!
//! This is the handle the Engine's `RunParams` holds. A caller that must
//! wait on the flag itself awaits [`CancelHandle::canceled`], a std-only
//! future the cancel itself wakes, in place of a timer that polls the flag.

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

/// A cloneable cancellation flag in a parent-child tree.
///
/// # Semantics
///
/// - **Shared state.** [`Clone`] produces another handle over the *same*
///   flag. Canceling any clone cancels every clone.
/// - **Downward propagation.** [`child`](Self::child) mints a handle that
///   reports canceled when its own flag is set *or* any ancestor's is. A
///   child's cancel reaches only that child and its descendants. Children
///   nest to any depth. A child minted after its parent is canceled starts
///   canceled.
/// - **Idempotent and permanent.** Repeated calls to
///   [`cancel`](Self::cancel) have the effect of one, and once
///   [`is_canceled`](Self::is_canceled) returns `true`, it always returns
///   `true`.
/// - **Upward links.** A child holds its parent, and every link points
///   upward. The links form a tree, and dropping a handle just releases its
///   reference.
/// - **Awaitable.** [`canceled`](Self::canceled) returns a future that
///   the cancel wakes, for a caller that waits on the flag alongside other
///   event sources. Checking the flag stays a plain read. Each waiter
///   stores one waker on every node up its chain. A cancel drops the
///   wakers it fires, and a waiter removes its own when it is dropped.
///
/// Reading walks the ancestor chain, one atomic load per level. The chain is
/// as deep as the caller built it with [`CancelHandle::child`], so a check
/// from the Engine's Lua instruction hook stays a handful of loads.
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

/// A future that completes when the handle it came from reports canceled.
///
/// Returned by [`CancelHandle::canceled`]. The future is `Unpin` and owns
/// its handle, so the caller can hold it across awaits or select over it
/// alongside other event sources. Each registered node can wake the waiter:
/// canceling a child and its parent can wake it twice before the next poll.
/// Completion releases the registrations even if the future stays alive.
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
    /// Creates a root handle with its flag clear.
    ///
    /// The returned handle is independent of any other until it is cloned
    /// or given children.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns a new child handle that reports canceled when this handle or
    /// any ancestor is canceled. A cancel on the child reaches only the
    /// child and its descendants.
    ///
    /// The usual pattern gives each of several runs a child of one parent
    /// handle, so canceling the parent stops them all. Every task of a run
    /// shares that run's handle; `tasks.cancel` stops a single task.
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

    /// Marks this handle (and every clone and descendant) canceled and
    /// wakes every [`canceled`](Self::canceled) future waiting on it or
    /// on a descendant.
    ///
    /// Idempotent and permanent.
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

    /// Returns a future that completes when this handle reports canceled.
    ///
    /// The future is ready on its first poll if the handle is already
    /// canceled. Otherwise it completes when a cancel lands on this handle
    /// or on an ancestor, and that cancel wakes it.
    pub fn canceled(&self) -> Canceled {
        Canceled {
            waiter: Some(Waiter {
                handle: self.clone(),
                key: NEXT_WAITER.fetch_add(1, Ordering::Relaxed),
            }),
        }
    }

    /// Returns whether [`cancel`](Self::cancel) has been called on this
    /// handle, any clone, or any ancestor.
    ///
    /// Monotonic: once it returns `true`, it returns `true` on every later
    /// call.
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
