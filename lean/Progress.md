# Engine verification

Prove caller-visible behavior and bound avoidable copying in all eight Engine crates.
The [file synopsis](Synopsis.md) distinguishes extraction, models and tests. See [findings](Findings.md) and [trust limits](README.md).

| Area | Checked examples | Open work |
| --- | --- | --- |
| Engine and runtime | Stamp exhaustion and drain, admission, FIFO, permissions, task and timer isolation, wait priority, sends, reply copy bounds, inbox event labels, settlement, shutdown and diagnostic copies, teardown clocks | Chat selection costs and task paths |
| Engine types | Waiter release, shared catalogs, borrowed replay keys, provenance copies, events, metrics, tool origins and decoder positions | Remaining nested codecs |
| Prompt and Markdown | Source ranges, YAML positions and body copy bounds, Unicode, placeholders, address round trips, ordered lookup, linked failures and FIFO bounds | Traversal and diagnostic costs |
| Lua and Plugin | Prelude identity, timed waits, result slots, join and fanout reuse, sorting, hidden views, tool snapshots, nested JSON and numeric sizes | Conversion accounting and publication |
| VFS | In-memory operations, virtual directory listings, mount session isolation, descendant permissions, staging, rollback, publication, I/O errors and shared text edits | External changes |

At `65c7acc1` on `8f00c6c6`, all 307 extraction checks passed across the sweep and targeted reruns. Fresh kernel replay covered 1,807 registered claims. All 27 effect trace entries passed. Workspace nextest passed 4,863 tests with 52 skipped.
