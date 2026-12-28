# Runvil Journal

Record Host-defined UTF-8 facts in a stream, such as one chat. For prompt execution, replay and forks use [Runvil Harness Journal](../../crates-harness/runvil-harness-journal/README.md). The two formats are separate.

See [record a turn](examples/turn.rs), [reconnect](examples/reconnect.rs) and [the independent Host crash fixture](tests/consumer.rs). Async calls use Tokio's blocking pool. Use `Journal::open_or_create` for initialization, `open_existing` for recovery, `open_read_only` for inspection and `memory` for disposable work.

## Admission and recovery

1. Persist stable stream and submission keys before `begin`. The input and run are admitted together. A retry with identical input gives `Begin::Existing`, including after completion. Changed input conflicts. Another unfinished submission blocks new input on that stream. Different streams can proceed independently.
2. Commit an attempt identity and target revision before calling a Plugin. Commit each decision before releasing it. A storage failure blocks dispatch or approval. Keep previews, transient instructions and live grants outside durable state.
3. `Batch::new` takes a per-run key and a first fact. Group adjacent facts with `push` when the whole group can commit together. Optional private state replaces the run's previous private value. A snapshot represents the full public stream through the batch. A terminal outcome closes the run atomically with the other fields.
4. After cancellation or lost acknowledgment, use `status(stream, submission)` or `receipt(run, batch_id)`. Local handles opened on the same canonical path wait behind accepted operations. A different process sees only committed data and can race an outstanding operation. Acquire ownership before treating absence as final. Identical retries return the original receipt, even after later batches. A changed retry conflicts. Retrying storage never authorizes another external action.
5. `unfinished` includes live runs. `resume` reacquires recording for one unfinished run, returning `Busy` for an owner and `Ended` for a terminal run. Reread after acquisition. A dropped writer releases ownership once outstanding database work finishes. On `Stale`, drop the writer and reacquire. `recover` explicitly reads private input and state. An unresolved intent proves neither dispatch nor success. Expire open questions and reconcile with the Plugin or require a newly reviewed attempt.

## Subscribers

`reader()` restricts a clone to inspection. `read(stream, None, limit)` loads the latest snapshot and a bounded suffix. Follow `next` through `high_water`, then reuse the final cursor to poll. Persist tokens with Serde. Reload from the latest snapshot on `Gap`; repeated gaps indicate missing history or an unknown stream. Encode new fact types in Host payloads. Include unresolved attempts in snapshots or private recovery state if earlier facts are needed to reconcile them.

## Durability

Use a private directory on a local filesystem with SQLite WAL and OS locking support. Keep the database, WAL, shared memory and lock sidecars together. Use one canonical file identity and leave lock files in place during use. Public projection separates subscribers from private state in the API. The files contain both in plaintext.

File writers verify WAL and FULL synchronization. Acknowledgment follows SQLite commit and depends on the filesystem honoring sync. `checkpoint` copies WAL pages separately. A busy reader can delay that copy after a successful commit. Retry the checkpoint, never the action. The crash fixture exercises process termination. Tests inject SQLite's sync error at the transaction boundary for both rollback and committed-but-unacknowledged outcomes, and exercise disk exhaustion using SQLite's page limit. These checks cannot prove physical power-loss behavior.
