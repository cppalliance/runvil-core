---
summary: Determine which headings run next and how relative section paths resolve.
---
# Sections

If the body starts with an H1 (`# Title`), Runvil ignores it as a title and rejects any further H1 with `structure_invalid`. The preamble (`""`) before the first section runs only if it contains a Lua block.

Top-level sections use the shallowest section headings and run in file order, skipping children. Each child is exactly one level deeper (`###` under `##`). Once entered, a child continues to the next sibling unless it returns or transfers control.

Section names use decoded heading text. In a multiline underlined (Setext) heading, each soft or hard line break becomes one space. For `Alpha` and `Beta` on separate lines above an underline, use `Alpha Beta` in paths. A sibling named `AlphaBeta` is distinct.

- Use `jump`, `call`, `tasks.spawn` or `tasks.fanout` with a relative path such as `"Child"` or `"../Sibling"`.
- Only `require`, `prompt.section` and `prompt.section_or` accept paths starting with `/`.

Each section entry starts a fresh Lua 5.5 VM. Use `var` (JSON) within a chain and `store` (in-memory files) across calls.
