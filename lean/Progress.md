# Engine verification

Goal — prove caller-visible behavior and bound avoidable copies across all eight Engine crates.

| Area | Checked so far | Next |
| --- | --- | --- |
| Engine façade and runtime | Run operations, effects, shutdown, task replies, inbox routing, construction, shared rosters, render grouping, status, child calls, round accounting, local jumps, interruption, slot release and replay input costs and substitution writes, extra-key costs | Prose scanning and lookup, schema validation and driver invariants |
| Engine types | Stamps, unlock order, effect handoff, cancellation polls and wakes, task paths, catalog, origins and shared preludes | Event construction, live key uniqueness and registration |
| Prompt and Markdown | Pack lists, links, defaults, argument traversal, nulls, scalars, schema checks, sibling uniqueness, line mapping, saturation, YAML budgets, source partitioning and tree assembly, fences, label and title costs | Parsing, enum formatting and section resolution |
| Lua and Plugin | VM setup, compaction, replay records, usage anchors, coroutines, walk budgets, offers, alias lookup and model attachment | Protocol and remaining copy costs |
| VFS | Byte ranges, permissions, conflicts, clone cost, parent containment, removal, scope end, observer ordering, view copy costs, mount routing, root and relative globs, session reuse and release | Overlap enumeration and remaining backend operations |

Resume with the first open entry. Replace rows as work lands. Use the [synopsis](Synopsis.md) for
file coverage, the [findings](Findings.md) for defects and the [guide](README.md) for checks and trust limits.
