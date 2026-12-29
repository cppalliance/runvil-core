---
summary: Read pending Markdown with placeholders evaluated when Lua first requests it.
---
# `prose`

Each Lua block gets the trimmed Markdown immediately above it as the read-only global `prose` (`""` if empty). A thematic break (`---`, `***` or `___`) clears earlier text. Text after the last Lua block in a section is commentary. Put model instructions and templates here rather than in Lua strings; tool schema descriptions stay in Lua.

## When placeholders are filled

The first read of `prose` uses the current values. After a successful read, later reads in that block return the same text even if `var` changes. Unread placeholders never evaluate.

Lua locals are invisible to placeholders. Copy a computed value to `var` before reading `prose`. This block returns `Guests: Ada, Lin`.

````markdown
Guests: {{var.names}}

```lua
local guests = {"Ada", "Lin"}
var.names = table.concat(guests, ", ")
return prose
```
````

To add the rendered text to the conversation, use `context:user(prose)`.

## Placeholder paths

Placeholders must not contain whitespace inside `{{...}}`. Invalid syntax (unclosed `{{`, whitespace inside delimiters, empty segments, bare `{{var}}` or `{{sys}}`, and `{{prose}}`) fails when the prompt is parsed.

- `{{args}}` and `{{item}}` read the whole value. Use `{{args.k}}` or `{{item.k}}` for a field. A missing `item` raises `NilItem`.
- `{{var.k}}` and `{{sys.k}}` require a field. Bare `{{var}}` or `{{sys}}` fails with `BadPath`.
- `{{name}}` reads the Lua global `_G[name]`. Dotted paths follow object keys and convert only the final value to JSON, so `{{math.pi}}` works.
- `{{prose}}` fails with `Serialize` because it refers to itself.

## Rendering

Strings appear verbatim, booleans as `true` or `false`, numbers as decimal text and arrays or objects as compact JSON with sorted keys. Arrays and objects keep any nulls inside them.

A missing field raises `MissingKey`. A placeholder that resolves to JSON null raises `NullValue`, except for bare `{{item}}`, which renders a null item as `null`. For example, if `args` contains `{"k":null}`, the error for `{{args.k}}` begins with `{{args.k}} resolves to JSON null`.

Outside placeholders, `\\`, `\{` and `\}` become `\`, `{` and `}` in one pass.
