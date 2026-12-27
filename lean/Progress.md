# Engine verification

[Resume instructions and build workflow](../LEAN.md)

Prove caller-visible behavior and bound avoidable copying in all eight Engine crates.
The [file synopsis](Synopsis.md) distinguishes extraction, models and tests. See [findings](Findings.md) and [trust limits](README.md).

| Area | Checked examples | Open work |
| --- | --- | --- |
| Engine and runtime | Stamp exhaustion, replay keys across arena growth, FIFO, admission, permissions, task isolation, one-pass chat lookup, label and reply costs, child contexts, settlement, recursive release, parent order, key freshness and timer costs | Connect timer and spawn registration to the reservation history |
| Engine types | Waiter release, shared catalogs, borrowed replay keys, provenance copies, terminal event round trips, metrics, tool origins and decoder positions | Remaining nested codecs |
| Prompt and Markdown | Source ranges, YAML positions and body copy bounds, Unicode, placeholders, address round trips, ordered lookup, line report costs, linked failures and FIFO bounds | Traversal costs |
| Lua and Plugin | Prelude identity, timed waits, result slots, join and fanout reuse, sorting, hidden views, tool snapshots, nested JSON, numeric sizes and Lua publication | Conversion accounting |
| VFS | In-memory operations, virtual directory listings, mount session isolation, descendant permissions, staging, rollback, publication, I/O errors and shared text edits | External changes |

At `b05b8a9b` on `8f00c6c6`, all 316 extraction checks passed across the sweep and targeted reruns. Fresh kernel replay covered 1,881 registered claims. All 27 effect trace entries passed. Workspace nextest passed 4,866 tests with 52 skipped.
