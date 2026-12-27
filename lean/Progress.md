# Engine verification

Goal — prove caller-visible behavior and bound avoidable copies across all eight Engine crates.

| Area | Checked so far | Next |
| --- | --- | --- |
| Engine and runtime | Effect history, admission, startup, finite queue draining, delivery, settlement, store and schema checks | Worker progress, task backings, schema traversal |
| Engine types | Stamp exhaustion, cancellation, paths, catalog, shared preludes, event construction, seed and decisions | Name handling and event serialization |
| Prompt and Markdown | Arguments, schema, enum costs, source partition, tree assembly, line bounds, titles, normalized rendering | Level shifts and section resolution |
| Lua and Plugin | VM setup, replay, coroutines, budgets, yield routing, scalar replies and registration | Field decoding, call validation and copy costs |
| VFS | Permissions, conflicts, mounts, ranges, glob matching, view sharing and cleanup | Claim retention and real backend operations |

See the [file synopsis](Synopsis.md), [findings](Findings.md) and [checks and trust limits](README.md).
