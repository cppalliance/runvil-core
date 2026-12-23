# `prose`

Read-only global holding the trimmed Markdown immediately above the current `lua` block (`""` if none). Text after the last `lua` block in a section is commentary, and thematic breaks (`---`, `***`, `___`) clear pending prose above them.

## Substitution (`{{ ... }}`)

- Evaluated lazily on first read of `prose` against live `var`, `sys`, `args`, `item`, and `_G` globals (memoized on success; unread `prose` never evaluates).
- Escapes outside placeholders: `\\` -> `\`, `\{` -> `{`, `\}` -> `}` (single pass, never rescanned).
- Supported roots:
  - `{{ args }}` / `{{ args.k }}`
  - `{{ item }}` / `{{ item.k }}` (raises `NilItem` if `item` is `nil`)
  - `{{ var.k }}` (bare `{{ var }}` raises `BadPath`)
  - `{{ sys.k }}` (bare `{{ sys }}` raises `BadPath`)
  - `{{ name }}` reads `_G[name]`. Lua locals are invisible to substitution. For a computed value, assign `var.name` and use `{{ var.name }}`. Dotted paths walk object keys and JSON-convert only the leaf, so `{{ math.pi }}` works. `{{ prose }}` raises `Serialize`.
- Rendering: strings verbatim, booleans `"true"`/`"false"`, numbers decimal, arrays/objects compact sorted JSON. JSON `null` renders `"null"` only for bare `{{ item }}` (`NullValue` elsewhere).

## Example

````markdown
Summarize {{ args.topic }} using {{ var.count }} sources:

```lua
messages:user(prose)
```
````
