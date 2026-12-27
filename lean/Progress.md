# Engine verification

Goal — prove caller-visible behavior and bound avoidable copies across all eight Engine crates.

| Area | Checked so far | Next |
| --- | --- | --- |
| Engine and runtime | Effect history, admission, startup, conditional FIFO service, delivery, settlement, cancellation debt, store and schema checks | Admission delay, VM and run termination, schema traversal |
| Engine types | Stamp exhaustion, cancellation, paths, catalog, shared preludes, events and wire fields, seed, decisions and names | Nested payloads and decoding |
| Prompt and Markdown | Arguments, schema, enum costs, source partition, tree assembly, line bounds, titles, rendering and level shifts | Section resolution |
| Lua and Plugin | VM setup, replay, coroutines, budgets, yield routing, calls, batches, store requests and registration | Payload conversion and remaining copy costs |
| VFS | Permissions, conflicts, mounts, ranges, glob matching, view sharing, pruning and cleanup | Live glob retention and real backend operations |

See the [file synopsis](Synopsis.md), [findings](Findings.md) and [checks and trust limits](README.md).
