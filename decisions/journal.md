# Journal recovery

## Share storage, let the caller interpret the facts

An independent Host might know only that a Plugin accepted an attempt. A prompt replay needs typed answers, effect identities and a safe cutoff. Both use [Runvil Journal](../crates/runvil-journal/README.md) for synchronous storage. The Host decides how to reconcile an attempt. The [Harness adapter](../crates-harness/runvil-harness-journal/README.md) interprets prompt history and checks the cutoff.

The minimum backend implements `Journal`, `RunWriter` and `RunView`. Starting a run saves its input and grants an exclusive writer. A commit publishes ordered entries, replacement private state and an optional terminal outcome together. Only entries advance the position. A terminal commit seals the run. Dropping the writer releases its lease and preserves the last committed state.

One privileged snapshot fixes the run's head and the range of entries the caller can read. Release it before invoking callbacks, replaying or doing external work. The Host chooses where blocking calls run. Memory and SQLite implement the same contract. File maintenance belongs to SQLite.

## Settle a stream under ownership

`StreamJournal` admits one unfinished turn per stream. An identical submission returns its run ID. An identical batch retry returns its original receipt even after later writes. Reusing a key with different content conflicts.

On `CommitUnknown`, stop dispatch and drop the writer. Look up the submission by its stable key. For an unfinished turn, reacquire the writer with `StreamJournal::resume`, then reread private state and receipts. A missing receipt while another writer can still commit is inconclusive. Reconcile an unresolved attempt with the Plugin or require fresh review. Retrying storage never authorizes another Plugin call.

The Host publishes display facts and an optional public snapshot in the same commit as private recovery state. Give subscribers a `StreamReader` scoped to one stream. They page to a fixed high-water mark, then poll for changes. This separates public and private data at the API. Anyone who can read the database can read both.

## Continue a prompt in a child

`ArchiveReader` gives a trusted inspector access to detailed recordings. `ForkJournal` adds writer access. Preparing a fork selects the parent revision, setup, sources and history in one snapshot. It reads the chosen prefix and what it needs to locate and check the cutoff. A missing section can require searching all events. An unsafe cut can require reading ahead to the next safe point or the clean end.

The Host releases the snapshot to prepare the prompt. Starting the child rechecks the parent version under the archive writer lease. Even a second stop at the same position or abandonment changes the revision. On `Changed`, select again and rebuild setup.

The child can save setup or failure before verification. The Harness adapter publishes the inherited range once the prefix matches, even for a full replay. A cut at position 30 inherits records 0 through 29 and notes strictly before 30. Notes at one position retain their order. If verification is interrupted, inspect the child and retry from the parent. See [replay and live dispatch](harness-and-host.md#replay-checks-the-prefix-before-live-dispatch).

A replayed call or render can affect sibling Packs of the same Plugin, even on failure. The Host decides whether the current implementation can reconstruct that state using winning Pack identities. Numeric installation positions only group Packs within one recording.

A child can finish while its parent remains interrupted. Starting a root requires every archive to be finished. The Host can abandon a named run. Automatic abandonment rechecks that it is the sole unfinished archive under the writer lease.

## Separate commit from checkpoint

SQLite acknowledges a file commit after synchronizing the write-ahead log at FULL. Group facts only when they can become visible together. Commit an intent before dispatch and its outcome separately so an interruption leaves evidence of the attempt. A busy checkpoint leaves the commit valid. Retry the checkpoint, not the action.
