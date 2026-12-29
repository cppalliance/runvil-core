# runvil-journal

This crate stores durable, ordered Host facts with idempotent submission and batch commits. It refuses to own effect execution, payload encoding, disclosure policy, or reconciliation. SQLite commits are the publication boundary, and a lease must outlive all queued work. After ambiguous I/O, check the submission or receipt first since storage retries never authorize a Plugin call.
