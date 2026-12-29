---
summary: Parse, select and render sections of a separate CommonMark document.
---
# `markdown`

Use `markdown` for a separate CommonMark document. To read the running prompt, see `reference/prompt`.

## Find a section or block

```lua
local blocks = markdown.parse(var.report)
local guide = markdown.section_or(blocks, "//Guide[-1]")
local body = guide and markdown.render(guide.blocks) or ""
local last = markdown.section_or(blocks, "//Guide[-1]", "fence", -1)
var.code = last and last.text or ""
```

`markdown.section(blocks, path [, selector [, n]])` returns the section table. A selector instead returns a matching direct child.

- Start paths with `/`. Use `/Top/Guide` for a direct child or `//Guide[-1]` for the last Guide at any depth in file order. Paths reject `..`.
- Select by block kind or `"*"`. The separate `n` picks a child among those matches. Both indices start at 1, count backward from -1 and reject zero.
- Missing matches raise. `markdown.section_or` returns `nil` on a miss. Both raise for ambiguous paths or selectors.
- `markdown.select(blocks, selector)` searches through all sections and returns a new marked list of the original block tables in file order. Fences inside block quotes or list items stay in the prose or item text. A fence search skips them.

## Parse and render

`markdown.parse(text)` accepts up to 1,048,576 bytes, removes a leading BOM and normalizes CRLF and CR to LF. Blank-only input gives an empty list. Each block in the marked list has `kind`, 1-based `line`, `source` and any fields below.

| Kind | Fields |
|---|---|
| `frontmatter` | `data` (decoded YAML map) |
| `section` | `level` (1 to 6), `title`, `blocks` |
| `prose` | `text` |
| `fence` | `lang` (first info token or `""`), `info`, `text` |
| `list` | `ordered` (boolean), `items` (strings) |
| `rule` | No extra fields |

Section titles use decoded text, with one space per soft or hard line break in an underlined heading. List items omit the marker and its indentation. Extra indentation stays in the item so indented code remains code when you parse the item again.

`markdown.render(blocks)` joins sources recursively. A section's `source` contains its heading and following spacing. Its `blocks` hold the body including subsections. Lookups return the original tables. To change rendered output, edit `source`, preserving separators such as blank lines. Editing `title` or `text` alone leaves the output unchanged.
