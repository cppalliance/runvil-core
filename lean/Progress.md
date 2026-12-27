# Engine verification

Prove caller-visible behavior and bound avoidable copying in all eight Engine crates.
The [file synopsis](Synopsis.md) distinguishes extraction, models and tests. See [findings](Findings.md) and [trust limits](README.md).

| Area | Checked examples | Open work |
| --- | --- | --- |
| Engine and runtime | Stamp exhaustion and drain, admission, FIFO, permissions, task and timer isolation, wait priority, sends, replies, settlement, shutdown and diagnostic copies, teardown clocks | Traversal costs and task paths |
| Engine types | Waiter release, shared catalogs, replay keys, provenance copies, events, metrics, tool origins and decoder positions | Remaining nested codecs |
| Prompt and Markdown | Source ranges, YAML positions and body copy bounds, Unicode, placeholders, address round trips, ordered lookup, linked failures and FIFO bounds | Traversal and diagnostic costs |
| Lua and Plugin | Prelude identity, timed waits, result slots, join and fanout reuse, sorting, hidden views, tool snapshots, nested JSON writer and costs | Numeric tokens, conversion accounting and publication |
| VFS | In-memory operations, virtual directory listings, mount session isolation, descendant permissions, staging, rollback, publication, I/O errors and shared text edits | External changes |

At `eb6de8fb` on `8f00c6c6`, all 300 extraction checks passed across the sweep and targeted reruns. Fresh kernel replay covered 1,778 registered claims. All 27 effect trace entries passed. Workspace nextest passed 4,856 tests with 52 skipped.
