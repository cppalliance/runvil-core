# runvil-scheduler

Drive concurrent jobs from the task you already have. Give each job a unique key while it is outstanding. Use the immediate lane for work that should bypass the cap. Capped jobs fill available slots on submission, then wait in ascending key order.

```rust
use std::future::poll_fn;
use std::num::NonZeroUsize;
use runvil_scheduler::{DuplicateKey, Lane, Scheduler};

async fn reports() -> Result<(), DuplicateKey> {
    let mut jobs = Scheduler::new(NonZeroUsize::MIN);
    jobs.submit(10, Lane::Capped, async { "report" })?;
    jobs.submit(20, Lane::Immediate, async { "status" })?;
    while let Some((key, result)) = poll_fn(|cx| jobs.poll_next(cx)).await {
        match result {
            Ok(text) => println!("{key}: {text}"),
            Err(_) => eprintln!("job {key} panicked"),
        }
    }
    Ok(())
}
```

Submission registers work. Poll promptly to start it. Each poll can return one completion. A duplicate submission leaves the original job intact. A panic that unwinds during polling returns its payload with the job key.

When another input arrives, `try_next` can drain ready results before you decide which jobs to withdraw. It may advance jobs. A probe that returns `None` can still leave work pending. Use `poll_next` to wait for progress.

Pass the entire withdrawal group to `cancel` so a waiting job in that group stays unpolled. The result lists the keys removed once each in caller order. You can reuse them immediately. Cancellation stops local waiting, but a remote service may already have acted.

Run the [standalone example](examples/keyed-jobs.rs) to try cancellation and key reuse with ordinary Rust futures.
