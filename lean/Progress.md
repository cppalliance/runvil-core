# Engine verification

Goal — prove caller-visible behavior and bound avoidable copies across all eight Engine crates.

| Area | Checked so far | Next |
| --- | --- | --- |
| Engine and runtime | Effect provenance, drain from first exhaustion and round bounds, admission, startup, roster, catalog consistency and frozen counter seeding, VM return handoff, chat and tool file permissions, spawn priority, conditional FIFO and responsive polling bounds, reply-clock handoff, separate timer ownership and priority, linear batch readiness and order independence, settlement, cancellation debt, store, schema traversal, paths, JSON kinds, numeric bounds and string probes | Callback contracts and remaining diagnostic costs |
| Engine types | Stamp exhaustion, cancellation and bounded-depth release, paths, catalog ownership and early refusal, shared preludes, replay keys, optional task seeds, event tags and decoder positions, tool-call and inference metrics, seed, decisions and names | Remaining nested codecs |
| Prompt and Markdown | Help index, arguments, schema, enum costs, source partition, tree assembly, line bounds, Unicode columns, error context, titles, event-to-render round trips, absolute and library-relative paths, escaped address round trips, ordered search, first missing step, alternatives, signed indices, level shifts and malformed paths, shared placeholder syntax | Traversal and diagnostic costs |
| Lua and Plugin | VM setup and cancellation, prelude and Pack identity, live tool arrays and bounded offer snapshots, reusable offer keys and borrowed Pack and statistics scans, views and handles, lazy prose and library cleanup, coroutine errors, task status, timed wait decoding and alias matching, content sequences and tool envelopes, message grouping and compaction, JSON cache ownership, stable key sorting, pairs snapshots and fanout list reuse, store and files | Nested conversion and remaining copy costs |
| VFS | In-memory I/O in lock order, session closure and reference balance, mode changes, literal descendant names and permissions and late refusals, conflicts, reply clocks, idempotent normalization and mount path reuse, metadata, range buffer reuse, glob retention, view sharing, containment, real reads, staging isolation, publication, parent rollback, append, removal, rename, OS, mounted and store errors | Independent mounts and external changes |

The build audits imported public theorems. Rust correspondence ranges from extraction to source-checked models. See the [file synopsis](Synopsis.md), [findings](Findings.md) and [trust limits](README.md).
