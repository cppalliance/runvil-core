# Engine verification

Goal — prove caller-visible behavior and bound avoidable copies across all eight Engine crates.

| Area | Checked so far | Next |
| --- | --- | --- |
| Engine and runtime | Effect and round bounds, admission, startup, roster and catalog consistency, ordered spawns, conditional FIFO, drain and responsive polling bounds, reply-clock handoff, settlement, cancellation debt, store, schema traversal, paths and type lists | Spawn admission, VM return and callback assumptions, leaf checks |
| Engine types | Stamp exhaustion, cancellation, paths, catalog, shared preludes, event wire tags and decoder field positions, tool-call metrics, seed, decisions and names | Nested codecs and other metrics |
| Prompt and Markdown | Arguments, schema, enum costs, source partition, tree assembly, line bounds, Unicode columns, error context, titles, event-to-render round trips, absolute and library-relative paths, escaped address round trips, ordered search, first missing step, alternatives, signed indices and level shifts | Malformed paths and traversal costs |
| Lua and Plugin | VM setup, shared cancellation polls, prelude activation and collisions, native dispatch, arena and iterator lifetime, live walk order and key buffers, wrapper freshness, sealed view sharing, source lines, replay, lazy prose snapshots and retry, library cleanup and retry, coroutine failures, mirrored variable construction, model selection, diagnostic sizing, live counter views, budgets, yield routing, calls, record admission, turn boundaries and grouping cost, conversation-wide pairing, store requests, JSON depth, cycles and key ordering, borrowed estimates and discard, in-place pruning, argument elision, output clipping, summary filtering, excerpts and handover bounds, lists, lines and registration | Payload conversion and remaining copy costs |
| VFS | Dispatch, permissions, conflicts, reply clocks, mount path reuse, metadata, range buffer reuse, glob retention, view sharing, containment, real reads, staging, publication, parent rollback, append, removal, rename, OS, mounted and store errors | Backend contracts and session failures |

The build audits imported public theorems. Rust correspondence ranges from extraction to source-checked models. See the [file synopsis](Synopsis.md), [findings](Findings.md) and [trust limits](README.md).
