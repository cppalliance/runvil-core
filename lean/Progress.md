# Engine verification

Goal — prove caller-visible behavior and bound avoidable copies across all eight Engine crates.

| Area | Checked so far | Next |
| --- | --- | --- |
| Engine façade and runtime | Effects, reply routing, task delivery, inboxes, startup checks, navigation | Extract the step and shutdown decisions. Connect them to the queue and completion proofs. |
| Engine types | Stamp ordering, exhaustion and closure | Cancellation propagation and task identity |
| Prompt and Markdown | Linked names and selector bounds | Parsing, linking, arguments and section resolution |
| Lua and Plugin | Compaction budget | VM boundary, tool offers, Plugin contracts and copy costs |
| VFS | Byte ranges, permission routing, conflict selection | Path validation, live access and backend behavior |

Resume with the first open entry. Replace rows as work lands. Use the [synopsis](Synopsis.md) for
file coverage, the [findings](Findings.md) for defects and the [guide](README.md) for checks and trust limits.
