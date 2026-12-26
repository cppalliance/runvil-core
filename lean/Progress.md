# Engine verification

Goal — prove caller-visible behavior and bound avoidable copies across all eight Engine crates.

| Area | Checked so far | Next |
| --- | --- | --- |
| Engine façade and runtime | Effects, replies, step, shutdown, task delivery, inbox buffer reuse, startup, navigation | Ready loop, admission, task cleanup and wake-up logic |
| Engine types | Stamp ordering, exhaustion and closure | Cancellation propagation and task identity |
| Prompt and Markdown | Linked names and selector bounds | Parsing, linking, arguments and section resolution |
| Lua and Plugin | Compaction budget and Pack ID ownership | Identifier parsing, VM boundary, tool offers and copy costs |
| VFS | Byte ranges, permissions, conflicts, copy and rename claims, exact file clone cost | Path validation, live access and backend behavior |

Resume with the first open entry. Replace rows as work lands. Use the [synopsis](Synopsis.md) for
file coverage, the [findings](Findings.md) for defects and the [guide](README.md) for checks and trust limits.
