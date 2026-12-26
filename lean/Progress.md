# Engine verification

Goal — prove caller-visible behavior and bound avoidable copies across all eight Engine crates.

| Area | Checked so far | Next |
| --- | --- | --- |
| Engine façade and runtime | Public run operations, ready loop, effects, shutdown, task settlement, inbox wake, startup gates | Delivery routing, admission planner and chain execution |
| Engine types | Stamps, cancellation polls, task paths and costs | Waiter registration, wakeups and event construction |
| Prompt and Markdown | Linked names, selection, fence checks and label costs | Parsing, linking, arguments and section resolution |
| Lua and Plugin | Compaction, walk budgets and Pack IDs | VM boundary, tool offers and copy costs |
| VFS | Byte ranges, permissions, conflicts, copy and rename claims, exact file clone cost | Path validation, live access and backend behavior |

Resume with the first open entry. Replace rows as work lands. Use the [synopsis](Synopsis.md) for
file coverage, the [findings](Findings.md) for defects and the [guide](README.md) for checks and trust limits.
