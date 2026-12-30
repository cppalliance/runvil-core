# Runvil Harness Journal

Import prompt recording and replay from `runvil_harness_journal`. File writers verify SQLite WAL and FULL synchronization before recording. For Host-defined streams use [Runvil Journal](../../crates/runvil-journal/README.md).

Inspect a finished run from its SQLite database alone. To execute it again, use the same trusted Plugins. Replay runs the prompt from the beginning, checks the recorded part of the run and supplies its answers. Work beyond that point runs live.

## Private Pack state

The Harness can deliver a completed historical tool call to the owning Pack when its catalog sets `observe_replay`. This notification occurs once after the answer matches, including a tool failure or drop. It cannot change the recorded answer. An observer failure prevents continuation. Read-only inspection never invokes observers.

For RAG, successful mutations rebuild a run-local index. Saved queries remain authoritative. Full input documents, receipts and returned passages remain in the journal after `rag.clear`. The index and its vectors have no separate persistent store.

## Inspect a run

`Journal::open_read_only(path).await?` opens an existing journal for inspection without the original files, a running Host, Plugins or credentials. All opens require journal format 2. For a format 1 file, use a matching binary to inspect it or a new path to record. The journal leaves incompatible files unchanged.

For a report on a running fork, use `journal.recording(id, RecordingOptions::default()).await?`. The run summary and records come from the same database snapshot. Set `end` to limit the records, or request `manifest` and `outputs` in the same read. Use the returned recording's `usage_report` to distinguish inherited answers from new ones.

- `runs` and `run_info` identify the parent, replay count, wall times, status, result or reason, and clean pause position.
- `manifest` includes the entry name, exact sources by finder name, setup readiness, limits, prepared Packs and a fork's requested and actual cutoffs. A failed startup can have sources but an incomplete setup. `Launch.model` is a display label.
- `stored_records` pairs compact records with request and answer details, including model bindings, tool definitions and available diagnostics. `usage_report` summarizes recorded calls and timing.
- `outputs` reads saved store files by chain and tool file evidence separately. A pause saves files at `paused_at_seq`, before cancellation cleanup. `materialize(run, Some(n))` reconstructs files from records `0..n`, even at a position unsuitable for execution. Unknown prior file contents can make a tool output unavailable (`vfs_unavailable` in the manifest).

For a `Chat` or `Render` effect, read `StoredRecord.answer` under `Chat.binding` or `Render.binding`. `requested_options` preserves the caller's selection, such as `effort: "highest"`. `required_thinking` records the role constraint separately. When known, `options` gives the effective settings, such as `effort: "high"` and a transport cap, and `render_info` describes the deployment. Replay checks the logical role, its requirements and the requested options. Replacing `highest` with `high` changes the request even when they resolve alike. A different provider label or effective cap alone does not.

After a model calls a tool, the next `Chat` effect stores its reply in `record.payload.Chat.messages`. Look for a message with role `tool` and a block with `type: "tool_reply"`. Its `call_id` matches the original call's `id`, and `is_error` distinguishes failure from success. Replay checks this conversation before reusing the saved model answer.

Protect the database, its side files and exports as user data. Agent configuration excludes credentials and resource values. A custom Host's `Session::set_metadata` stores its JSON verbatim. Source, arguments, messages, files and results can all contain secrets.

## Choose a session

`Journal::open` creates or opens a writable journal. `open_existing` requires an existing journal. Use `:memory:` for a temporary journal.

- `unfinished_runs().await?` lists every open row, including parents of finished forks. `unfinished()` selects a sole candidate and refuses ambiguity. Before `start(launch)`, resume or abandon each open row by ID. For automatic cleanup `abandon_if_only` rechecks the selection under the writer lease.
- `resume(id).await?` replays an unfinished row and appends to that same ID. It requires the original prompt graph. A persisted pause is an ended row.
- `fork(id, point, launch_override).await?` leaves the parent intact and records a child with its own sources, settings, result and output snapshot. `ForkPoint::PauseOrEnd` uses the clean pause or all records. `Record(n)` selects the first `n` records. Section cutoffs select a start or finish by name, optional task and one-based occurrence.
- `Record(0)` reuses the parent's seed and logical start but takes every action live. Earlier writes and other side effects can happen again.

A fork shares the records and stops before its cutoff and stores only new ones. At `Record(30)`, inspection and usage include records 0 through 29, and the first new record is 30. A full replay adds zero records. Positions stay absolute across nested forks, even if an ancestor later appends more work.

If `Record(10)` is safe on a 100,000-record run, preparation loads just 10 detailed records. It also reads setup, sources and metadata, follows ancestors and checks the boundary. Starting the fork reuses that history. Resume loads the entire history.

When setup depends on archived inputs, select `let fork = journal.prepare_fork(id, point).await?;` first. Read `fork.parent()`, `fork.sources()` and `fork.metadata()` from that selection, then call `fork.session(launch_override)`.

If an unfinished run changes during setup, `Harness::run` can return `RecorderFailed` with `JournalError::Changed` before creating a child or starting live work. Repeat `prepare_fork` or `resume` and rebuild setup. If resume reports `RunEnded`, fork the finished run instead.

For the original graph, `journal.prompt_sources(id).await?` returns the saved entry name and a `PromptSet` for `Host::parse_with`. For an edited fork, parse the replacement entry and all its links with its own finder. The replacement runs from the start. An edit to a Lua local can survive into new work if the prefix still matches. A changed request or event stops replay before new work. Divergence leaves a resume open and fails a started fork.

The journal commits the inherited count once the entire prefix and its stops match, before live work. If an interrupted child has a positive target cutoff but `replayed_records` is zero, inspect or abandon it and retry from the parent. Once the count commits, you can resume the unfinished child.

## Run through the Harness

```rust
let setup = session.setup(broker, timer);
let harness = Harness::new(host, prompt, setup);
let report = harness.run().await?;
```

`Session::setup` pairs the recorder and history for one execution. `Harness::run` binds control automatically. Take `harness.control()` before `run` if the application sends messages, stops a round or cancels. Drive journal replay on Tokio with timers enabled. `set_observer` sees replayed and live records; `set_stop_condition` matches only live ones. Check `session.breakpoint_hit()` for a pause and `report.result` for the prompt outcome.

If the Harness rejects a raw prompt's version before startup, `session.replayed().await` returns `false` for a pending replay. Correct the prompt and create a new session to retry. A rejected second attempt leaves an active replay alone.

A replayed prefix uses saved limits and effect answers. The Harness prepares current Packs and checks them against the archive. It runs preludes and Lua again, rebuilding private stores. Recorded model queries, renders, tool calls, nested tool file operations, model requests and sleeps use history.

The journal records the model answer the prompt received: validated output in order, including signed blocks, provider replay data, the stop reason, metrics and diagnostics. The Host handles live previews separately. Network debugging copies stay with the caller. If the stream fails, replay delivers the recorded failure.

Inspection and replay derive the compact summary from the saved model answer. Execution events keep their own positions in the run.

When `session.replay_ready()?` is true, `session.setup_deferred(services, timer)?` can start replay without opening a broker. A resume can be ready even before the first record if Pack preparation finished. Fresh runs, forks at record zero and runs interrupted before preparation need `Session::setup` with a ready broker for discovery.

Replay restores each recorded `models.available()` result in task order. New queries after the cutoff read the current local catalog from `LiveServices::local_models` or `InferenceBroker::local_catalog`. Both default to an empty catalog. Once the prefix and stops settle, the first live render or model round resolves the current broker through `LiveServices::resolve_broker()` unless the Host supplied a ready broker. Live rounds share that broker and its catalog. The Harness checks the requested settings against the current deployment before dispatch. A new request can send earlier conversation content to the current provider.

With the default private memory filesystem, replay also rebuilds successful tool writes for later calls. A caller-supplied filesystem stays untouched during replay. New work sees the current contents of that filesystem.

If a Pack depends on private state from skipped calls, use `LiveServices::prepare_tool` to restore it or refuse the affected live call. Check the entire batch in `LiveServices::prepare_render` before a new render uses that state. Deferred setup uses the same services for both hooks. `RunSetup::live_services` supplies these hooks independently for a ready broker or overrides them for a deferred one. A matching Plugin version alone cannot recreate private state.

Breakpoints wait for outstanding tool calls, file operations and stop groups across all tasks. Unsafe explicit cutoffs, including positions in a pause's cancellation tail, report nearby safe positions. A safe cutoff describes the record stream. New work sees the current mounts and services. Review external effects before retrying interrupted work or forking before a mutation.

## Copy or recover a file journal

1. Let the run finish. Completion, pause, failure, cancellation and abandonment commit the outcome and output snapshot before attempting to truncate SQLite's write-ahead log (WAL). A round stop continues the run. Memory journals skip the checkpoint.
2. Check `session.checkpoint_pending()` after finalization. A reader can pin the WAL until SQLite's five-second busy timeout expires. A busy or failed checkpoint leaves the committed run intact. End old read transactions and retry `journal.checkpoint().await?` on a writable journal. `true` confirms success, `false` means still busy, and an error reports a lock or checkpoint failure. Use the retry result for the copy decision.
3. Copy just the main file only after a successful checkpoint with writers idle through the copy. A daemon can start another writer between checkpoint and copy. For a live database use SQLite's backup API. Open the copy read-only and verify the expected run, sources and outputs before sharing it.

Desktop Hosts can let the run finish before closing the last connection. A daemon should finish each run while its connections stay open and keep read transactions short. A pinned WAL can keep growing as writes accumulate and exhaust disk space. A write failure before commit requires checking the stored status; retrying a checkpoint only flushes committed data.

After forced termination, keep the database, `-wal` and `-shm` together. Reopen the original normally for SQLite recovery, inspect the last committed state and retry the checkpoint. A process can exit before the terminal commit or between that commit and truncation.
