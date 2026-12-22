# `markdown`

Pure CommonMark block parser, selector, and source-preserving renderer (input cap 1,048,576 bytes).

- **`markdown.parse(text) -> blocks`:** Parses `text` (stripping leading BOM and normalizing `\r\n`/`\r` to `\n`) into a marked list of block tables. Common fields: `kind`, `line` (1-based), `source`. Kind-specific fields:
  - `"frontmatter"`: `data` (YAML map decoded to JSON)
  - `"section"`: `level` (`1..6`), `title`, `blocks`
  - `"prose"`: `text`
  - `"fence"`: `lang` (first info token or `""`), `info`, `text`
  - `"list"`: `ordered` (bool), `items` (`string[]`)
  - `"rule"`: common fields only
- **`markdown.section(blocks, path [, selector [, n]])` / `markdown.section_or(...)`:** `path` starts with `/` (forbids `..`, supports `//` any depth and `[n]` nonzero indexing, negative from end). Optional `selector` checks direct child `section.blocks` (`"frontmatter"`, `"section"`, `"prose"`, `"fence"`, `"list"`, `"rule"`, or `"*"`); `n` picks the `n`th match. Ambiguous matches without `n` raise from both; misses raise from `section` and return `nil` from `section_or`.
- **`markdown.select(blocks, selector) -> blocks`:** Collects every block matching `selector` at any depth in file order into a new marked list.
- **`markdown.render(blocks) -> string`:** Joins each block's `source` back into Markdown text.

## Example

```lua
local blocks = markdown.parse(var.report)
local fences = markdown.select(blocks, "fence")
var.code = fences[1] and fences[1].text or ""
```
