---
summary: Read sections and blocks from the currently running prompt.
---
# `prompt`

Read sections or parsed Markdown blocks from the currently running prompt file.

- **`prompt.section(path [, selector [, n]]) -> string | block`**
- **`prompt.section_or(path [, selector [, n]]) -> string | block | nil`**

## Rules

- `path`: relative (`"Child"`, `"../Sibling"`) or from-top (`"/Top/Sub"`). No path names the preamble, though the preamble may call `prompt.section*`. Inside a `require` library, unqualified paths resolve relative to the library's own section.
- Without `selector`: returns the section's raw Markdown body (leading blank lines and trailing whitespace trimmed; excludes child subsections; no `{{ }}` substitution).
- With `selector`: parses the section body without frontmatter (refusing `section`/`frontmatter`) and returns the matching block table (`"prose"`, `"fence"`, `"list"`, `"rule"`, or `"*"`) with prompt-absolute `line` numbers. `n` is a nonzero whole integer (negative counts from the end).
- Passing `n` without `selector`, passing a bad path/selector, or matching multiple blocks when `n` is `nil` raises from **both** functions. A missing section or out-of-range match raises from `prompt.section` and returns `nil` from `prompt.section_or`.

## Example

```lua
local rubric = prompt.section("/Rubric")
local first_fence = prompt.section_or("/Examples", "fence", 1)
```
