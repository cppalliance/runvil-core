# Engine verification

[Resume instructions and build workflow](../LEAN.md)

Prove caller-visible behavior and bound avoidable copying across the Engine, including the shared VFS and Plugin crates.
The [file synopsis](Synopsis.md) distinguishes extraction, models and tests. See [findings](Findings.md) and [trust limits](README.md).

| Area | Checked examples | Open work |
| --- | --- | --- |
| Engine and runtime | Stamp exhaustion, replay keys, FIFO, in-place resumption admission, permissions, task isolation, chat lookup, section lookup, label and reply costs, settlement, release, lineage, spawn reference counts, fresh IDs, index delivery, deferred requests across notifications, cancellation and earlier ready turns, slot exclusivity, sparse ancestor counters and parent wakeups on synchronous returns | Spawn ranking storage and other effect wakeups |
| Engine types | Waiter release, shared catalogs, borrowed replay keys, provenance copies, terminal event round trips, metrics, tool origins and decoder positions | Remaining nested codecs |
| Prompt and Markdown | Source ranges, YAML positions and body copy bounds, Unicode, placeholders, address round trips, ordered lookup, line report costs, linked failures and FIFO bounds | Traversal costs |
| Lua and Plugin | Prelude identity, timed waits, result slots, join and fanout reuse, sorting, hidden views, tool snapshots, nested JSON, numeric sizes, Lua publication and label sharing across callbacks, frames and the scheduler | Conversion accounting |
| VFS | In-memory operations, virtual directory listings, mount session isolation, descendant permissions, staging, rollback, publication, I/O errors and shared text edits | External changes |

In a temporary Rust copy, letting timers take resumption tickets from callers waiting for a child changed extraction and broke the [wait proof](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/tasks/Timers.lean). See [allocation results](Findings.md) and [next steps](../LEAN.md).
