# Engine verification

Prove caller-visible behavior and bound avoidable copying in all eight Engine crates.
The [file synopsis](Synopsis.md) distinguishes extraction, models and tests. See [findings](Findings.md) and [trust limits](README.md).

| Area | Checked examples | Open work |
| --- | --- | --- |
| Engine and runtime | Stamp exhaustion and drain, admission, FIFO, permissions, task and timer isolation, wait priority, sends, replies, settlement and teardown clocks | Shutdown costs and diagnostic copies |
| Engine types | Waiter release, shared catalogs, replay keys, events, metrics and decoder positions | Nested codecs |
| Prompt and Markdown | Source ranges, Unicode, placeholders, address round trips, ordered lookup, linked failures and FIFO bounds | Traversal and diagnostic costs |
| Lua and Plugin | Prelude identity, timed waits, result slots, join and fanout reuse, sorting, hidden views, tool snapshots and JSON costs | Writer correspondence and remaining copy costs |
| VFS | In-memory operations, mount session isolation, descendant permissions, staging, rollback, publication and I/O errors | Mount resolution and external changes |

At `530a4043` on `8f00c6c6`, all 292 extraction checks passed across the sweep and targeted reruns. Fresh kernel replay covered 1,702 registered claims. All 27 effect trace entries passed. Workspace nextest passed 4,845 tests with 52 skipped.
