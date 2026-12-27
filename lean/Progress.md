# Engine verification

Prove caller-visible behavior and bound avoidable copying in all eight Engine crates.
The [file synopsis](Synopsis.md) distinguishes extraction, models and tests. See [findings](Findings.md) and [trust limits](README.md).

| Area | Checked examples | Open work |
| --- | --- | --- |
| Engine and runtime | Stamp exhaustion and drain, admission, FIFO, permissions, task and timer isolation, wait priority, sends, replies, settlement and teardown clocks | Shutdown costs and diagnostic copies |
| Engine types | Waiter release, shared catalogs, replay keys, events, metrics and decoder positions | Nested codecs |
| Prompt and Markdown | Source ranges, Unicode, placeholders, address round trips, ordered lookup and linked failures | Traversal and diagnostic costs |
| Lua and Plugin | Prelude identity, timed waits, result slots, join and fanout reuse, sorting, hidden views, JSON key copies and output bounds and tool snapshots | Writer correspondence and remaining copy costs |
| VFS | In-memory operations, mounts, descendant permissions, staging, rollback, publication and I/O errors | Independent mounts and external changes |

After rebasing onto `8f00c6c6`, checkpoint `071fba75` passed 278 extraction checks, fresh kernel replay (1,617 registered claims), 27 effect trace entries and workspace nextest (4,835 passed, 52 skipped).
