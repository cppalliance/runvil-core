//! Drive a small batch of immediately ready jobs without a runtime.

use std::future::ready;
use std::num::NonZeroUsize;
use std::task::{Context, Poll, Waker};

use runvil_scheduler::{Completion, DuplicateKey, Lane, Scheduler};

fn main() -> Result<(), DuplicateKey> {
    let mut jobs = Scheduler::new(NonZeroUsize::MIN);
    jobs.submit(1, Lane::Capped, async { "first report" })?;
    jobs.submit(2, Lane::Capped, ready("old report"))?;
    jobs.submit(3, Lane::Immediate, ready("status"))?;
    assert_eq!(jobs.cancel(&[2]), [2]);
    jobs.submit(2, Lane::Capped, ready("revised report"))?;
    assert_eq!(jobs.len(), 3);

    let mut reports = Vec::new();
    while let Some((key, result)) = jobs.try_next() {
        reports.push((
            key,
            result.unwrap_or_else(|panic| std::panic::resume_unwind(panic)),
        ));
    }
    reports.sort_unstable();
    assert_eq!(
        reports,
        [(1, "first report"), (2, "revised report"), (3, "status")]
    );
    assert!(jobs.is_empty());
    let mut cx = Context::from_waker(Waker::noop());
    let done: Poll<Option<Completion<u32, &str>>> = jobs.poll_next(&mut cx);
    assert!(matches!(done, Poll::Ready(None)));
    Ok(())
}
