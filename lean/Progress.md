# Engine verification

Goal — prove caller-visible behavior and bound avoidable copies across all eight Engine crates.

| Area | Checked so far | Next |
| --- | --- | --- |
| Engine façade and runtime | Run operations, effects, shutdown, task replies, inbox routing, startup, chain steps, dispatch and store answers | Task status projection, call and execute, slot ownership |
| Engine types | Stamps, cancellation polls, waiter races, task paths, catalog and origins | Event construction, live key uniqueness and wake completion |
| Prompt and Markdown | Finite links, defaults, schema checks, selection, fences and label costs | Parsing, recursive arguments and section resolution |
| Lua and Plugin | VM setup, compaction, usage anchors, walk budgets, Pack IDs and model attachment | Coroutine boundary, tool offers and remaining copy costs |
| VFS | Byte ranges, permissions, conflicts, clone cost, parent containment and removal | Path validation, live access and remaining backend operations |

Resume with the first open entry. Replace rows as work lands. Use the [synopsis](Synopsis.md) for
file coverage, the [findings](Findings.md) for defects and the [guide](README.md) for checks and trust limits.
