# Engine verification

Goal — prove caller-visible behavior and bound avoidable copies across all eight Engine crates.

| Area | Checked so far | Next |
| --- | --- | --- |
| Engine façade and runtime | Run, effects, scheduling, replies, cancellation, task cleanup, rendering, sharing, replay, prose scanning, lookup, schema diagnostics, numeric comparison, recursion bounds, branch probes and ad-hoc dispatch | Schema traversal, diagnostic formatting and driver invariants |
| Engine types | Stamps, unlock order, effect handoff, cancellation polls and wakes, task paths, catalog, origins and shared preludes | Event construction, live key uniqueness and registration |
| Prompt and Markdown | Pack lists, links, defaults, argument traversal, nulls, scalars, schema checks and name reuse, sibling uniqueness, line mapping, saturation, YAML budgets, source partitioning and tree assembly, fences, label costs, title retention and enum formatting | Enum parsing and section resolution |
| Lua and Plugin | VM setup, compaction, replay records, usage anchors, coroutines, walk budgets, dispatch ownership, offers, alias lookup and model attachment, descriptor sharing and registration costs | Protocol and remaining copy costs |
| VFS | Byte ranges, permissions, conflicts, clone cost, parent containment, removal, scope end, observer ordering, view copy costs, mount routing, glob grammar, matcher, memory results and real glob transitions, session reuse and release | Overlap enumeration and remaining backend operations |

Resume with the first open entry. Replace rows as work lands. Use the [synopsis](Synopsis.md) for
file coverage, the [findings](Findings.md) for defects and the [guide](README.md) for checks and trust limits.
