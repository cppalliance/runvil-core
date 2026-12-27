# Engine verification

Prove caller-visible behavior and bound avoidable copying in all eight Engine crates.
The [file synopsis](Synopsis.md) distinguishes extraction, models and tests. See [findings](Findings.md) and [trust limits](README.md).

| Area | Checked examples | Open work |
| --- | --- | --- |
| Engine and runtime | Stamp exhaustion and drain, admission, FIFO, permissions, task and timer isolation, wait priority, sends, replies, settlement, shutdown arena copies and teardown clocks | Event costs and diagnostic copies |
| Engine types | Waiter release, shared catalogs, replay keys, events, metrics and decoder positions | Nested codecs |
| Prompt and Markdown | Source ranges, YAML positions and body copy bounds, Unicode, placeholders, address round trips, ordered lookup, linked failures and FIFO bounds | Traversal and diagnostic costs |
| Lua and Plugin | Prelude identity, timed waits, result slots, join and fanout reuse, sorting, hidden views, tool snapshots and JSON costs | Writer correspondence and remaining copy costs |
| VFS | In-memory operations, virtual directory listings, mount session isolation, descendant permissions, staging, rollback, publication and I/O errors | Shared storage and external changes |

At `d90690ee` on `8f00c6c6`, all 294 extraction checks passed across the sweep and targeted reruns. Fresh kernel replay covered 1,735 registered claims. All 27 effect trace entries passed. Workspace nextest passed 4,851 tests with 52 skipped.
