# Engine verification

[Resume instructions and build workflow](../LEAN.md)

Prove caller-visible behavior and bound avoidable copying in all eight Engine crates.
The [file synopsis](Synopsis.md) distinguishes extraction, models and tests. See [findings](Findings.md) and [trust limits](README.md).

| Area | Checked examples | Open work |
| --- | --- | --- |
| Engine and runtime | Stamp exhaustion, replay keys, FIFO, admission, permissions, task isolation, chat lookup, label and reply costs, settlement, release, live lineage depth, timer and worker registration, call and execute costs, fresh section IDs | Connect reserved IDs to the installed frame and Lua environment |
| Engine types | Waiter release, shared catalogs, borrowed replay keys, provenance copies, terminal event round trips, metrics, tool origins and decoder positions | Remaining nested codecs |
| Prompt and Markdown | Source ranges, YAML positions and body copy bounds, Unicode, placeholders, address round trips, ordered lookup, line report costs, linked failures and FIFO bounds | Traversal costs |
| Lua and Plugin | Prelude identity, timed waits, result slots, join and fanout reuse, sorting, hidden views, tool snapshots, nested JSON, numeric sizes and Lua publication | Conversion accounting |
| VFS | In-memory operations, virtual directory listings, mount session isolation, descendant permissions, staging, rollback, publication, I/O errors and shared text edits | External changes |

On `716ad6f3` plus registration proofs, 1,897 claims built and 27 effect trace entries passed. Workspace nextest passed 4,870 tests with 52 skipped. See [the handoff](../LEAN.md) for extraction and replay scope.
