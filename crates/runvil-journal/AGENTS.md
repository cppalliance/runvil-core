# runvil-journal

This crate stores ordered Host records and private recovery state synchronously. It leaves effect execution and replay policy to callers. Publish inherited history only after the caller verifies the selected prefix. After uncertain commits, reconcile under ownership before dispatching more work.
