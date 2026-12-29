//! Performer traits for chat effects ([`runvil_context::InferenceBroker`]) and timer
//! effects ([`Timer`]), plus [`runvil_context::OfflineBroker`], the stock broker of a Host
//! that runs prompts without a model.
//!
//! The Engine issues an [`Effect`](runvil_engine::effect::Effect) as a
//! value and waits for its
//! [`EffectAnswer`](runvil_engine::effect::EffectAnswer); a performer is
//! the Harness code that turns the one into the other. Each trait takes the
//! effect's fields and returns the answer's payload for its kind, so a
//! performer never sees the run, the recorder, or another kind's effects. The
//! effect loop owns the correlation: it hands each result back to the run
//! under the effect's id and writes the answer's record.
//!
//! Each performer returns a boxed `'static` future that the loop polls
//! inside the run's own future, beside every other effect in flight, so a
//! performer must move what its future needs into it. A performer must not
//! block while polled: one that blocks stalls every other effect of the
//! run, and the run's stop and cancel with them. A performer with blocking
//! or CPU-heavy work hands it to the Host's own runtime and awaits the
//! result. A `Vfs` effect has no performer: it is one file operation, on
//! a store of the run or, for a tool call that asked through its files,
//! on the run's filesystem, and file operations are synchronous by
//! design, so the loop answers it inline.

use std::any::Any;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use runvil_types::{BoxFuture, Timestamp};

/// A panic payload's message, when it carries one.
pub(crate) fn panic_message(payload: &(dyn Any + Send)) -> &str {
    payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("a panic with no message")
}

/// The Host's clock, which performs each `Timer` effect as one sleep and
/// stamps each run's start.
///
/// The Harness polls each sleep inside the run's own future, so a timer
/// must not block while polled. It waits on the Host's own runtime.
pub trait Timer: Send + Sync {
    /// Resolves once `duration` has passed.
    ///
    /// The returned [`BoxFuture`] is `Send` and `'static`. It can move
    /// between threads, and it owns the data it uses.
    fn sleep(&self, duration: Duration) -> BoxFuture<'static, ()>;

    /// The time now. The Harness stamps each run's
    /// `started_at` with it. The default reads the
    /// system clock.
    fn now(&self) -> Timestamp {
        // A clock before the epoch or beyond `i64` milliseconds, neither
        // reachable on a real machine, saturates to the epoch rather than
        // refusing the run.
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()
            .and_then(|elapsed| i64::try_from(elapsed.as_millis()).ok())
            .map_or(Timestamp::UNIX_EPOCH, Timestamp::from_unix_millis)
    }
}

impl<Func, Fut> Timer for Func
where
    Func: Fn(Duration) -> Fut + Send + Sync,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    fn sleep(&self, duration: Duration) -> BoxFuture<'static, ()> {
        Box::pin(self(duration))
    }
}
