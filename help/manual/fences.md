---
summary: Separate executable Lua from prose and distinguish returning from falling through.
---
# Lua Fences and Prose

Open a Lua block with three backticks followed by lowercase `lua`. Close it with three backticks. Both lines must start in the first column and contain nothing else.

- Runvil rejects any other label beginning with `lua` in any letter case. For example, `Lua` and `lua extra` both raise `fence_invalid`.
- Fences with unrelated labels such as `json` stay in the Markdown the next Lua block reads as `prose`. The one exception is a column-0 `yaml` fence as the final element of the file, which parses as frontmatter (see `manual/frontmatter`).

To keep a note out of `prose`, follow it with a blank line and a thematic break (`---`, `***` or `___`). Without the blank line, `---` can turn the note into a heading. See `reference/prose` for a computed placeholder example.

A top-level `return` ends the chain. Only the first value counts. Strings, numbers and booleans become text. Tables, functions and userdata raise errors.

A block starts with zero arguments, so `return ...` ends the chain just like a bare `return`. Both give `done` on the main run, as does `return nil`. In a chain started by `call` or `execute`, the caller gets `nil`. Use `return ""` for empty text. To continue to the next block, let execution reach the end of this one.
