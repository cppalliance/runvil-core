# Engine verification

Goal — prove caller-visible behavior and bound avoidable copies across all eight Engine crates.

| Area | Checked so far | Next |
| --- | --- | --- |
| Engine façade and runtime | Run, effect history, finite handoff, admission, effect IDs, internal polls, store refusal and cleanup, sharing, prose, ad-hoc dispatch and schema checks | Full driver progress, schema traversal and diagnostic costs |
| Engine types | Stamps, unlock order, effect handoff, cancellation polls and wakes, task paths, catalog, origins, shared preludes and event coordinates and builder fidelity, seed text and model decisions | Name handling and serialized events |
| Prompt and Markdown | Pack lists, links, defaults, argument traversal, nulls, scalars, schema checks and name reuse, sibling uniqueness, line mapping, saturation, YAML budgets, source partitioning and tree assembly, fences, label costs, title retention, enum parsing, duplicate costs and formatting | Section resolution and output lowering |
| Lua and Plugin | VM setup, compaction, replay records, usage anchors, coroutines, walk budgets, dispatch ownership, scalar replies, offers, alias lookup and model attachment, descriptor sharing and registration costs | Protocol and remaining copy costs |
| VFS | Byte ranges, permissions, conflicts, clone cost, parent containment, removal, scope end, observer ordering, view copy costs, mount routing, glob grammar, matcher, memory results and real glob transitions, subtree overlap, session reuse and release | Claim retention, real traversal and backend operations |

Resume with the first open entry. Replace rows as work lands. Use the [synopsis](Synopsis.md) for
file coverage, the [findings](Findings.md) for defects and the [guide](README.md) for checks and trust limits.
