# Runvil Journal

Use `Journal` to admit a run and atomically publish ordered entries, private state and an optional final outcome. All operations are synchronous. The Host chooses the thread and owns effect execution, encoding, disclosure and recovery decisions. [Runvil Harness Journal](../../crates-harness/runvil-harness-journal/README.md) defines prompt replay and safe cutoffs.

`start(input)` returns an exclusive writer. `commit(&batch)` returns the number of committed entries. State-only commits keep the same position. A terminal commit seals the run. Drop a writer to release its lease. `snapshot(run)` fixes private input, state, terminal outcome and the readable range together. Drop views before replay, callbacks or external work.

An independent backend can implement just `Journal`, `RunWriter` and `RunView`. See [the external implementation](tests/external.rs). Disable default features to omit SQLite. The default SQLite backend provides `SqliteJournal::open_or_create` for initialization, `open_existing` for recovery, `open_read_only` for trusted archive inspection and `memory` for disposable SQLite storage. SQLite journals use `user_version` 3. Opening an incompatible journal fails before writing to it.

Use `MemoryJournal::new()` for a temporary journal in pure Rust, including with default features disabled. Clones share runs, streams and archives within the process. Each new journal starts empty. The [shared contract tests](tests/memory.rs) exercise the same operations on both backends.

## Chat admission and recovery

See [record a turn](examples/turn.rs), [reconnect](examples/reconnect.rs) and [the independent Host crash fixture](tests/consumer.rs).

1. Persist stable stream and submission keys before `admit`. The input and run are admitted together. A retry with identical input gives `Admission::Existing`, including after completion. Changed input conflicts. Another unfinished submission blocks new input on that stream. Different streams can proceed independently.
2. Commit an attempt identity and target revision before calling a Plugin. Commit each decision before releasing it. A storage failure blocks dispatch or approval. Keep previews, transient instructions and live grants outside durable state.
3. `StreamBatch::new` takes a per-run key and a first fact. Group adjacent facts with `push` when the whole group can commit together. Optional private state replaces the run's previous private value. A snapshot represents the full public stream through the batch. A terminal outcome closes the run atomically with the other fields.
4. `CommitUnknown` means the operation might have committed. During admission it reports `run: None` because SQLite can reuse a rolled-back ID. Stop dispatch, drop the writer and look up `status(&stream, &submission)`. `unfinished(&stream)` includes live owners. `resume(run)` reacquires an unfinished run, returning `Busy` for an owner and `Ended` for a terminal run. On `Changed`, release the stale writer and reacquire.
5. After acquisition reread `snapshot(run)?.head()` and `receipt(run, &batch_id)`. A competing write can still publish a missing receipt. Identical retries return the original receipt, even after later batches. Changed retries conflict. Retrying storage never authorizes another external action. Reconcile unresolved attempts with the Plugin or require a newly reviewed attempt.

## Subscribers

Give a subscriber `reader(&stream)`. Its only operation, `read(None, limit)`, loads the latest public snapshot and a bounded suffix. Pass `Some(&page.next)` through `high_water`, then reuse the final cursor to poll. Persist opaque tokens with Serde. Reload from the latest snapshot on `Gap`; repeated gaps indicate missing history or an unknown stream.

## Trusted archives and forks

`ArchiveReader` lists archive summaries and pins one version for detailed inspection. `ForkJournal` grants one archive writer across the database. `begin_archive(Origin::Root, input)` checks under that lease that all archives are finished, then starts at zero with the input as summary. If it returns `Error::Unfinished(run)`, the Host can fork the interrupted archive or abandon it. Independent core and chat runs do not block archive creation.

Every update changes the revision, including notes, attachment updates, setup and terminal commits. Attachments are local to one archive and keyed by group and name.

Select a `Prefix` from `archive(run)?.info()`, release the view and pass `Origin::Fork(prefix)` to `begin_archive`. Admission rechecks the parent version and length under ownership. On `Changed` select again. The child can publish setup or a failure immediately. Only `publish_prefix()` exposes verified history. The SQLite file stores the parent reference and cut once, then reads just the selected ranges across ancestors.

Notes attach before a batch's entries in order, including across batches at the same position. Read notes through `Position(end.0 + 1)` for full inspection. A fork through `end` inherits entries and notes strictly before that position. `abandon` seals an interrupted archive with the supplied outcome as both summary and terminal. `OnlyUnfinished` rechecks uniqueness under the lease.

## Durability

Use a private directory on a local filesystem with SQLite WAL and OS locking support. Keep the database, WAL, shared memory and lock sidecars together. Use one canonical file identity and leave lock files in place during use. Public projection separates subscribers from private state in the API. The files contain both in plaintext.

File writers verify WAL and FULL synchronization. Acknowledgment follows SQLite commit and depends on the filesystem honoring sync. `checkpoint` copies WAL pages separately. A pinned view can return `Busy(None)` after a successful commit. Retry the checkpoint, never the action. Standalone inspection holds a file guard and uses immutable reads. Incomplete WAL sidecars or a rollback journal require writable recovery first.

The crash fixture exercises process termination. Tests inject SQLite's sync error at the transaction boundary for rollback and committed-but-unacknowledged outcomes and exercise disk exhaustion using SQLite's page limit. These checks cannot prove physical power-loss behavior.
