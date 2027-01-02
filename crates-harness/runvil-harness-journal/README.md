# Runvil Harness Journal

Import prompt recording and replay from `runvil_harness_journal`. Journal operations run synchronously on the caller's thread. The Host chooses where to run blocking storage work. File writers verify SQLite WAL and FULL synchronization before recording. For Host-defined streams use [Runvil Journal](../../crates/runvil-journal/README.md).

Inspect a finished run from its SQLite database alone. To execute it again, use the same trusted Plugins. Replay runs the prompt from the beginning, checks the recorded part of the run and supplies its answers. Work beyond that point runs live.

## Private Pack state

The Harness can deliver a completed historical tool call to the owning Pack when its catalog sets `observe_replay`. This notification occurs once after the answer matches, including a tool failure or drop. It cannot change the recorded answer. An observer failure prevents continuation. Read-only inspection never invokes observers.

For RAG, successful mutations rebuild a run-local index. Saved queries remain authoritative. Full input documents, receipts and returned passages remain in the journal after `rag.clear`. The index and its vectors have no separate persistent store.

## Inspect a run

`Journal::open_read_only(path)?` returns `Some(journal)` for an existing compatible recording and `None` for a missing file. Inspection works without the original prompt files, a running Host, Plugins or credentials. The journal leaves incompatible files unchanged.

For a report on a running fork, use `journal.recording(id, RecordingOptions::default())?`. The run summary and records come from the same database snapshot. Set `end` to limit the records, or request `manifest` and `outputs` in the same read. Use the returned recording's `usage_report` to distinguish inherited answers from new ones.

- `runs` and `run_info` identify the parent, replay count, wall times, status, result or reason, and clean pause position.
- `manifest` includes the entry name, exact sources by finder name, setup readiness, limits, prepared Packs and a fork's requested and actual cutoffs. A failed startup can have sources but an incomplete setup. `Launch.model` is a display label.
- `stored_records` pairs compact records with request and answer details, including model bindings, tool definitions and available diagnostics. `usage_report` summarizes recorded calls and timing.
- `outputs` reads saved store files by chain and tool file evidence separately. A pause saves files at `paused_at_seq`, before cancellation cleanup. `materialize(run, Some(n))` reconstructs files from records `0..n`, even at a position unsuitable for execution. Unknown prior file contents can make a tool output unavailable (`vfs_unavailable` in the manifest).

For a `Chat` or `Render` effect, read `StoredRecord.answer` under `Chat.binding` or `Render.binding`. `requested_options` preserves the caller's selection, such as `effort: "highest"`. `required_thinking` records the role constraint separately. When known, `options` gives the effective settings, such as `effort: "high"` and a transport cap, and `render_info` describes the deployment. Replay checks the logical role, its requirements and the requested options. Replacing `highest` with `high` changes the request even when they resolve alike. A different provider label or effective cap alone does not.

After a model calls a tool, the next `Chat` effect stores its reply in `record.payload.Chat.messages`. Look for a message with role `tool` and a block with `type: "tool_reply"`. Its `call_id` matches the original call's `id`, and `is_error` distinguishes failure from success. Replay checks this conversation before reusing the saved model answer.

Protect the database, its side files and exports as user data. Agent configuration excludes credentials and resource values. A custom Host's `Session::set_metadata` stores its JSON verbatim. Source, arguments, messages, files and results can all contain secrets.

## Choose a session

`Journal::open` creates or opens a writable journal. `open_existing` requires an existing journal. Use `:memory:` for a temporary journal. A custom Host can pass an `Arc<dyn ForkJournal>` to `Journal::from_backend` or an `Arc<dyn ArchiveReader>` to `Journal::from_reader` for trusted inspection. The Host manages maintenance of injected backends.

- `unfinished_runs()?` lists every open run, including parents of finished forks. `unfinished()` selects a sole candidate and refuses ambiguity. Continue interrupted work by forking. Before `start(launch)`, abandon each remaining open run by ID. For automatic cleanup `abandon_if_only` rechecks the selection under the writer lease.
- `fork(id, point, launch_override)?` leaves the parent intact and records a child with its own sources, settings, result and output snapshot. `ForkPoint::PauseOrEnd` uses the clean pause or all records. `Record(n)` selects the first `n` records. Section cutoffs select a start or finish by name, optional task and one-based occurrence.
- `Record(0)` reuses the parent's seed and logical start but takes every action live. Earlier writes and other side effects can happen again.

A fork shares the records and stops before its cutoff and stores only new ones. At `Record(30)`, inspection and usage include records 0 through 29, and the first new record is 30. Stops after exactly 30 records fall outside this prefix. Positions stay absolute across nested forks.

On a canceled run, `PauseOrEnd` includes a between-step cancellation even when it follows the final record. An explicit cut at or before that checkpoint excludes both the cancellation and the read or message batch that woke the Harness.

A tool read accepted before cancellation can appear after cleanup events in the journal. Replay reproduces the request and drops without reading the file. A dropped tool write leaves its outcome uncertain. Replay rejects cuts across such a write or an interrupted Engine step.

If `Record(10)` is safe on a 100,000-record run, preparation loads just 10 detailed records. It also reads setup, sources and metadata, follows ancestors and checks the boundary. Starting the fork reuses that history.

When setup depends on archived inputs, select `let fork = journal.prepare_fork(id, point)?;` first. Read `fork.parent()`, `fork.sources()` and `fork.metadata()` from that selection, then call `fork.session(launch_override)`.

The backend rechecks the selected parent revision under the archive writer lease. A stop or abandonment can change that revision without adding a record. If the parent changed, `Harness::run` reports `RecorderFailed` before creating the child or starting live work. Repeat `prepare_fork` and rebuild setup.

For the original graph, `journal.prompt_sources(id)?` returns the saved entry name and a `PromptSet` for `Host::parse_with`. For an edited fork, parse the replacement entry and all its links with its own finder. The replacement runs from the start. An edit to a Lua local can survive into new work if the prefix still matches. A changed request or event stops replay before new work and fails the child.

The journal publishes the inherited prefix once all its records and controls match, even for a full replay. Each child saves the verified cancellation and its wake for subsequent forks. The Harness holds outstanding requests as data until publication succeeds. A cutoff can split one Engine step: the Harness keeps the IDs of inherited requests and records the rest of the step in the child. New Host messages wait for live execution.

Dropping the run releases the writer lease and leaves the interruption visible. If interrupted during comparison, inspect or abandon the child and retry from the parent. Once publication succeeds, you can fork the child itself.

## Run through the Harness

```rust
let setup = session.setup(broker, timer);
let harness = Harness::new(host, prompt, setup);
let report = harness.run().await?;
```

`Session::setup` pairs the recorder and history for one execution. `Harness::run` binds control automatically. Take `harness.control()` before `run` if the application sends messages, stops a round or cancels. `RunSetup::observe` sees accepted replayed and live records. `session.set_stop_condition` matches only live ones. Check `session.breakpoint_hit()` for a pause and `report.result` for the run outcome.

`RunControl::send` accepts text into memory. If cancellation wins after the Harness takes a batch but before delivery, the journal saves the texts and their release point separately from the cancellation checkpoint. Replay returns them once in `report.unread`, after unread Engine messages and before fresh Host messages. Text still in the Host queue at shutdown can appear in the parent's unread list without becoming replay input.

If the Harness rejects a raw prompt's version before startup, correct the prompt and create a new session to retry. A rejected second attempt leaves an active replay alone.

A replayed prefix uses saved limits and effect answers. The Harness prepares current Packs and checks them against the archive. It runs preludes and Lua again, rebuilding private stores. Recorded model queries, renders, tool calls, nested tool file operations, model requests and sleeps use history.

The journal records the model answer the prompt received: validated output in order, including signed blocks, provider replay data, the stop reason, metrics and diagnostics. The Host handles live previews separately. Network debugging copies stay with the caller. If the stream fails, replay delivers the recorded failure.

Inspection and replay derive the compact summary from the saved model answer. Execution events keep their own positions in the run.

Use `session.setup_offline(reason, timer)` to replay without credentials. Model-free work can continue. Live inference or rendering ends the run with `reason` outside Lua’s `pcall`.

Archive manifest version 2 requires a `models` attachment reference. The initial snapshot stores ordered descriptors and selection with ready metadata. Credentials and transport settings stay with the Host. Forks inherit replacement notes before the cut and resolve each snapshot from its owning run. Invalid manifests or missing snapshots fail replay.

After verification, the Harness commits a changed live snapshot and its control together before releasing pending work. Offline continuations retain the last snapshot. An unanswered request keeps its ID but can use a new role assignment. The new provider can receive earlier conversation content.

With the default private memory filesystem, replay also rebuilds successful tool writes for later calls. A caller-supplied filesystem stays untouched during replay. New work sees the current contents of that filesystem.

If a Pack depends on private state from skipped calls, use `LiveServices::prepare_tool` to restore it or refuse the affected live call. Check the entire batch in `LiveServices::prepare_render` before a new render uses that state. `RunSetup::live_services` supplies both hooks independently of model routing. A matching Plugin version alone cannot recreate private state.

Breakpoints wait for outstanding tool calls, file operations and stop groups across all tasks. Unsafe cutoffs, including positions in a pause's cancellation tail or across an interrupted Engine step, report nearby safe positions. A safe cutoff describes the record stream. New work sees the current mounts and services. Review external effects before retrying interrupted work or forking before a mutation.

## Copy or recover a file journal

1. Let the run finish. Completion, pause, failure and cancellation commit the outcome and output snapshot before attempting to truncate SQLite's write-ahead log (WAL). Abandonment seals the interrupted history and reconstructs outputs on inspection. A round stop continues the run. Memory journals skip the checkpoint.
2. Check `session.checkpoint_pending()` after finalization. A reader can pin the WAL until SQLite's five-second busy timeout expires. A busy or failed checkpoint leaves the committed run intact. End old read transactions and retry `journal.checkpoint()?` on a writable journal. `true` confirms success, `false` means still busy, and an error reports a lock or checkpoint failure. Use the retry result for the copy decision.
3. Copy just the main file only after a successful checkpoint with writers idle through the copy. A daemon can start another writer between checkpoint and copy. For a live database use SQLite's backup API. Open the copy read-only and verify the expected run, sources and outputs before sharing it.

Desktop Hosts can let the run finish before closing the last connection. A daemon should finish each run while its connections stay open and keep read transactions short. A pinned WAL can keep growing as writes accumulate and exhaust disk space. A write failure before commit requires checking the stored status; retrying a checkpoint only flushes committed data.

After forced termination, keep the database, `-wal` and `-shm` together. Reopen the original normally for SQLite recovery, inspect the last committed state and retry the checkpoint. A process can exit before the terminal commit or between that commit and truncation.
