# Engine verification

Goal — prove caller-visible behavior and bound avoidable copies across all eight Engine crates.

| Area | Checked so far | Next |
| --- | --- | --- |
| Engine façade and runtime | Run operations, effects, shutdown, task replies, inbox routing, construction, status, child calls, conditional ID bounds | Stamp handoff, dispatch accounting and slot ownership |
| Engine types | Stamps, cancellation polls, waiter races, task paths, catalog and origins | Event construction, live key uniqueness and wake completion |
| Prompt and Markdown | Finite links, defaults, argument entry points, schema checks, selection, fences and label costs | Parsing, recursive arguments and section resolution |
| Lua and Plugin | VM setup, compaction, usage anchors, coroutines, walk budgets, Pack IDs and model attachment | Tool offers and remaining copy costs |
| VFS | Byte ranges, permissions, conflicts, clone cost, parent containment, removal, scope end and view copy costs | Path validation, live access and remaining backend operations |

Resume with the first open entry. Replace rows as work lands. Use the [synopsis](Synopsis.md) for
file coverage, the [findings](Findings.md) for defects and the [guide](README.md) for checks and trust limits.
