# Engine verification

[Resume instructions and build workflow](../LEAN.md)

Prove caller-visible behavior and bound avoidable copying across the Engine, including the shared VFS and Plugin crates.
The [file synopsis](Synopsis.md) distinguishes extraction, models and tests. See [findings](Findings.md) and [trust limits](README.md).

| Area | Checked examples | Open work |
| --- | --- | --- |
| Engine and runtime | Stamp exhaustion, replay keys, FIFO, admission, permissions, task isolation, chat lookup, label and reply costs, settlement, release, lineage, registration, spawn reference counts, fresh IDs through frame installation, seed isolation and index delivery | Check deferred request ownership |
| Engine types | Waiter release, shared catalogs, borrowed replay keys, provenance copies, terminal event round trips, metrics, tool origins and decoder positions | Remaining nested codecs |
| Prompt and Markdown | Source ranges, YAML positions and body copy bounds, Unicode, placeholders, address round trips, ordered lookup, line report costs, linked failures and FIFO bounds | Traversal costs |
| Lua and Plugin | Prelude identity, timed waits, result slots, join and fanout reuse, sorting, hidden views, tool snapshots, nested JSON, numeric sizes, Lua publication and shared callback labels | Conversion accounting and scheduler label lifetime |
| VFS | In-memory operations, virtual directory listings, mount session isolation, descendant permissions, staging, rollback, publication, I/O errors and shared text edits | External changes |

Spawn context checkpoint. 323 extraction comparisons matched, 1,921 registered claims built, 27 trace entries passed and 4,893 Rust tests passed with 52 skipped. See [the handoff](../LEAN.md) for replay and assumptions.
