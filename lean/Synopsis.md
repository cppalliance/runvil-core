# File-by-file synopsis

Start with the [caller example and check commands](README.md). The Engine
publishes the API in `runvil-engine`. The verified implementations live in
five crates it uses. Each section below follows the corresponding source
directory. **Extracted** means Lean checked an adapted Rust definition.
**Model** means a handwritten specification. An **adapter** is part of the
trusted translation. Tests supply evidence for the examples they run.

## Rust entry points and tests

| File | What it does and what the evidence covers |
| --- | --- |
| [lib.rs](../crates-engine/runvil-engine/src/lib.rs) | Publishes the caller contract for effects, withdrawals and completion. Re-exports the run types from the runtime. |
| [run.rs](../crates-engine/runvil-runtime/src/execute/run.rs) | Defines the caller-facing run loop. `Run::step` and `Run::resume` delegate to the scheduler. The wrappers have no separate proof. |
| [scheduler.rs](../crates-engine/runvil-runtime/src/execute/scheduler.rs) | Drives scheduling, teardown and completion. `resume`, `issue` and `request_file` are extracted. The full `step` loop, error conversion and `end` are still outside extraction. |
| [effects.rs](../crates-engine/runvil-runtime/src/execute/scheduler/effects.rs) | Tracks issued effects and the continuations awaiting answers. Ten of eleven production `EffectTable` methods have extracted definitions. `has_awaited` remains open. The only Rust edit adds a unit test that reads the shared trace. |
| [tasks.rs](../crates-engine/runvil-runtime/src/execute/scheduler/tasks.rs) | Defines task status and outcome storage. Five read-only methods are extracted. The code that changes a task on delivery remains outside the proof. |
| [admission.rs](../crates-engine/runvil-runtime/src/execute/scheduler/admission.rs) | Plans resumptions and new tasks under ancestor limits. Four methods are extracted. The ancestor scan still uses a handwritten model. |
| [parallel_tool_calls-withdrawn.rs](../crates-engine/runvil-runtime/src/execute/tests/parallel_tool_calls-withdrawn.rs) | Extends a cancellation regression test. Answers two of three IDs out of order, checks for an empty pending step, then answers the last and checks the result. |
| [selector.rs](../crates-engine/runvil-markdown/src/selector.rs) | Converts a signed match number to a zero-based position. The proof concerns index arithmetic and bounds. |
| [traits.rs](../crates-engine/runvil-vfs/src/traits.rs) | Defines `copy_range`, used by the default range reader. The proof covers byte selection after data is available. |
| [memory.rs](../crates-engine/runvil-vfs/src/memory.rs) | The memory backend also calls `copy_range`. Its lookup and access checks remain outside the proof. |
| [inbox.rs](../crates-engine/runvil-runtime/src/execute/scheduler/inbox.rs) | Stores per-task messages. Six extracted queue operations cover consumption, restoration and teardown. Wake-up and routing logic remain outside the proof. |
| [emitter.rs](../crates-engine/runvil-engine-types/src/emitter.rs) | Assigns a per-task sequence to each event and effect. The proof tracks serialized allocations from an empty buffer. |
| [ids.rs](../crates-engine/runvil-engine-types/src/ids.rs) | Defines task paths and provenance. The emitter extraction includes the path clones and provenance constructor. |
| [handle.rs](../crates-engine/runvil-vfs/src/handle.rs) | Checks read permission on the source and write permission on the destination. The proof covers the inner two-path check. |
| [claims.rs](../crates-engine/runvil-vfs/src/handle/claims.rs) | Selects a conflict to report from candidate accesses. Candidate discovery and the clock test are inputs. |
| [compactors.rs](../crates-engine/runvil-lua/src/compactors.rs) | Decides whether a model call fits, merits compaction or must be refused. The estimate and compaction plan are supplied. |

## runvil-engine-types

| File | What it does and what the evidence covers |
| --- | --- |
| [Emitter.lean](Runvil/crates-engine/runvil-engine-types/src/Emitter.lean) | **Extracted.** Other tasks cannot change a task’s next replay key. From empty counters its number is the count of earlier stamps for that task, capped at `u32::MAX`. Two keys repeat precisely when the task matches and the earlier key already saturated. Reachability of that bound is open. |
| [extract_emitter.py](Runvil/crates-engine/runvil-engine-types/src/extract_emitter.py) | **Adapter.** Extracts `next_provenance`, the provenance constructor and task path clones, with standard map operations and saturating addition. |

## runvil-runtime

### execute/scheduler

| File | What it does and what the evidence covers |
| --- | --- |
| [RequestFile.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/RequestFile.lean) | **Extracted.** A tool file request queues its exact operation and access under the owning chain. A withdrawn request is ignored, an answered or invalid ID takes the error path and a finished run ignores every request. Assumes a valid chain and its next provenance value, and space for a new ID. |
| [extract_request_file.py](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/extract_request_file.py) | **Adapter.** Connects `Scheduler::request_file` and `Scheduler::issue` to extracted table operations. Models the emitter’s current stamp as input and leaves error handling opaque. |
| [Drain.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/Drain.lean) | **Extracted composition.** Connects teardown, both output polls, reply routing and completion. The first report contains each outstanding ID exactly once in order. The second has no new output. Each original ID still needs an answer, even if others arrive twice. Assumes an error cannot change an already decided result or state. |
| [Resume.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/Resume.lean) | **Extracted.** Proves the four routes through `Scheduler::resume`. A finished run ignores a reply, an orphan loses its entry, an unknown ID invokes the error path and a live ID invokes its handler. A failing handler passes its updated state to `end`. |
| [extract_resume.py](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/extract_resume.py) | **Adapter.** Selects `resume`, connects it to the extracted `arrive`, groups the remaining scheduler fields and exposes answer application, error creation and finishing as callbacks. |
| [Dispatch.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/Dispatch.lean) | **Model with an extraction link.** Relates arrival classification to dispatch. Proves how duplicates and failed applications end a running scheduler, and why later input cannot replace a decided result. |
| [Ending.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/Ending.lean) | **Model.** Follows a decided run to the first completion poll. Accounts for earlier withdrawals and requires an answer after each issue, assuming no further issuance. |
| [Admission.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/Admission.lean) | **Model.** Proves resumptions precede spawns, deeper spawns go first and ties follow queue order. A full ancestor explains each skipped candidate. Lowering a limit below current use cannot increase that overage. Assumes valid ancestor and holder lists. |
| [Tasks.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/Tasks.lean) | **Extracted.** Characterizes live, internal, idle and ready states and public phase. Compares waiting and delivered records with the same success bit. A live task loses readiness after delivery. |
| [extract_tasks.py](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/extract_tasks.py) | **Adapter.** Selects the five task queries and represents reply contents and unrelated fields abstractly while retaining state and outcome distinctions. |

### execute/scheduler/admission

| File | What it does and what the evidence covers |
| --- | --- |
| [Slots.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/admission/Slots.lean) | **Extracted with a model link.** A yielding task releases its slot and queues for readmission on wake. A timer alone retains the slot. Timing out removes the matching request without disturbing others. The modeled planner blocks a woken task under a full ancestor. |
| [extract_slots.py](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/admission/extract_slots.py) | **Adapter.** Extracts park, release, wake and timeout removal. Supplies a slot owner mapping and models the set of holders and the resumption queue. |

### execute/scheduler/inbox

| File | What it does and what the evidence covers |
| --- | --- |
| [Inbox.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/inbox/Inbox.lean) | **Extracted.** Between resets, consumed messages followed by pending messages reconstruct every input to the task in order. Other inboxes stay isolated. Restoring unread text places it ahead of later arrivals before completion. |
| [extract_inbox.py](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/inbox/extract_inbox.py) | **Adapter.** Extracts push, pop, drain, discard, unread retrieval and restoration including the reverse loop. Models queues as lists and the main path as `[0]`. |

### execute/scheduler/effects

| File | What it does and what the evidence covers |
| --- | --- |
| [History.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/effects/History.lean) | **Extracted composition.** For arbitrary successful table calls, the records returned by polls and the undrained tail reconstruct the original issues with consecutive IDs. Any later answer or file lookup sees only the original continuation or access, an orphan, or an absent ID according to the intervening calls. |
| [Model.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/effects/Model.lean) | **Model.** Tracks monotonically increasing natural-number IDs, outstanding replies, live continuations and report queues. Proves freshness, lifetime until reply, and the effect of duplicates and withdrawals over finite histories. |
| [Primitives.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/effects/Primitives.lean) | Defines the Lean representations and library contracts used by the translation, including 64-bit IDs, successful allocation, checked increments, maps, arrays and mutable writeback. A key with an empty value is still owed. |
| [EffectTypes.txt](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/effects/EffectTypes.txt) | Records the expected Rust extraction layout and signatures for the core methods. A mismatch requires reviewing the corresponding Lean representations. |
| [extract_effects.py](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/effects/extract_effects.py) | **Adapter.** Checks declarations and maps generated library calls to the local primitives. Preserves the extracted control flow and record updates. |
| [Extracted.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/effects/Extracted.lean) | Generated definitions of `issue`, `number_round`, `arrive`, `asking`, `orphan`, `all_answered` and `take_step`, plus the tool identity helper and withdrawal filter. |
| [Issue.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/effects/Issue.lean) | **Extracted.** Proves the returned ID, stored continuation, outgoing effect and counter updates. Freshness requires a reachable matching state and space for the increment. Also proves the checked and wrapping cases at the counter limit. |
| [Arrive.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/effects/Arrive.lean) | **Extracted.** Returns the exact continuation or classifies the answer as orphaned or unknown. Removes only the selected key. States the map-removal contract and proves Lean’s map can satisfy it. |
| [Orphan.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/effects/Orphan.lean) | **Extracted.** Only an open tool call yields its chain and file access. Withdrawal returns tool cleanup identity when applicable, preserves the unpaid key and leaves other entries alone. Repeating it has no effect. |
| [Awaited.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/effects/Awaited.lean) | **Extracted.** Proves `awaited_by` lists the live IDs of one chain in order. `awaited_round` returns a matching live chat if one exists. Multiple matches depend on traversal order. Also checks that callbacks preserve their captures. |
| [extract_awaited.py](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/effects/extract_awaited.py) | **Adapter.** Selects the two queries and their three closures. Maps iterator filtering, mapping, collecting and search to Lean operations. |
| [Teardown.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/effects/Teardown.lean) | **Extracted.** Proves the `orphan_all` loop clears each continuation, keeps every key and replaces the withdrawal queue with all outstanding IDs, including previous orphans. Models one legal mutable iteration order. |
| [extract_teardown.py](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/effects/extract_teardown.py) | **Adapter.** Translates the generated mutable iterator loop and its writeback functions, retaining the loop body and exit conditions. |
| [Report.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/effects/Report.lean) | **Extracted.** Proves `take_step` drains both queues, keeps issue order and sorts withdrawals after filtering paid IDs. Links `all_answered` to the model’s completion condition. |
| [Withdrawal.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/effects/Withdrawal.lean) | **Model.** Proves each reachable report has strictly increasing IDs, contains only outstanding orphans and is cleared by a step. A later teardown may report a still-unpaid ID again. |
| [traces.txt](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/effects/traces.txt) | Shared example covering 27 operations and expected observations. Rust and Lean read the same file independently. |

## runvil-lua

| File | What it does and what the evidence covers |
| --- | --- |
| [Compactors.lean](Runvil/crates-engine/runvil-lua/src/Compactors.lean) | **Extracted.** An estimate above the allowance always gives a hard refusal. Within budget, compaction requires strictly more than 85% usage and either a rewrite or at least 512 summarizable tokens. Covers exact fits and saturation across all 64-bit counts and 32-bit limits. |
| [extract_compactors.py](Runvil/crates-engine/runvil-lua/src/extract_compactors.py) | **Adapter.** Extracts admission, token checks, budget construction and threshold constants. Treats the token estimator and planner as inputs. Does not run the Lua VM. |

## runvil-markdown

| File | What it does and what the evidence covers |
| --- | --- |
| [Selector.lean](Runvil/crates-engine/runvil-markdown/src/Selector.lean) | **Extracted.** Proves the signed arithmetic stays in range for Rust inputs. Positive positions count from one and negative positions count back from the end. Zero, out-of-bounds positions and counts too large for `i64` yield no position. |
| [extract_selector.py](Runvil/crates-engine/runvil-markdown/src/extract_selector.py) | **Adapter.** Checks the generated position function and its bounds predicate, then maps integer conversions and optional results to Lean with 64-bit `usize`. |

## runvil-vfs

| File | What it does and what the evidence covers |
| --- | --- |
| [Handle.lean](Runvil/crates-engine/runvil-vfs/src/Handle.lean) | **Extracted.** A refused read stops before a destination check. An allowed read passes its updated policy state into the write check, which determines the result. Does not cover path resolution or backend I/O. |
| [extract_handle.py](Runvil/crates-engine/runvil-vfs/src/extract_handle.py) | **Adapter.** Extracts `gate_parts` and its callbacks, records each permission check and leaves policy and error conversion to the caller. |
| [Claims.lean](Runvil/crates-engine/runvil-vfs/src/handle/Claims.lean) | **Extracted.** For fixed conflict decisions the search accepts exactly when no candidate conflicts. The reported conflict is genuine and deterministic under reordering or repetition. |
| [extract_claims.py](Runvil/crates-engine/runvil-vfs/src/handle/extract_claims.py) | **Adapter.** Maps conflict search construction, comparison, candidate inspection and completion to Lean. The underlying overlap and clock decisions are supplied. |
| [Traits.lean](Runvil/crates-engine/runvil-vfs/src/Traits.lean) | **Extracted.** Proves `copy_range` drops the requested offset and takes at most the requested length. The exact length is the smaller of that length and the bytes remaining, including at EOF and when addition saturates. |
| [extract_traits.py](Runvil/crates-engine/runvil-vfs/src/extract_traits.py) | **Adapter.** Specializes range arithmetic, slice lookup, empty fallback and copying to 64-bit sizes and successful allocation. |

## Project and automation

| File | What it does and what the evidence covers |
| --- | --- |
| [README.md](README.md) | Walks through cancellation, running checks, interpreting results and adding another crate. |
| [Synopsis.md](Synopsis.md) | Maps files to guarantees, assumptions and unverified responsibilities. |
| [Runvil.lean](Runvil.lean) | Imports proof modules and checks each listed guarantee’s transitive dependencies against the three allowed Lean axioms. |
| [Trace.lean](Trace.lean) | Parses the shared operations, executes the handwritten effect model and fails on unexpected IDs, classifications, reports or completion flags. |
| [extract.py](extract.py) | Finds adapters under the mirrored crate tree, runs hax against the corresponding Rust crate in a temporary directory and compares or refreshes generated definitions. |
| [check-extraction.sh](check-extraction.sh) | Installs the pinned Rust nightly and components, downloads and checks cargo-hax, then invokes the adapter runner on Linux. |
| [lean-toolchain](lean-toolchain) | Pins Lean 4.36.0. |
| [lakefile.toml](lakefile.toml) | Builds the `Runvil` library, treats warnings as errors and sets the trace executable as the test driver. |
| [lake-manifest.json](lake-manifest.json) | Records Lake’s resolved package dependencies. The project currently needs only the bundled Lean libraries. |
| [ci.yml](../.github/workflows/ci.yml) | Adds a Linux job to regenerate and compare Rust extractions, build the proofs and replay the shared example. |
| [.gitignore](../.gitignore) | Excludes Lean build output, local verification tool installations and Python caches throughout the mirrored tree. |
