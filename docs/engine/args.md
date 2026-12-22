# `args`

Read-only global holding the validated caller input object for the current run or `execute` prompt.

- **Shape:** Deeply read-only proxy matching the prompt's `args:` JSON Schema (default `{ text?: string }`). Supports `#`, `pairs`, `ipairs`, `next`, `json.encode`, and `prose` substitution (`{{ args }}` / `{{ args.field }}`).
- **Immutability:** Assigning `args = ...` or mutating `args.field = ...` raises an error; store outputs in `var` or local variables instead.
- **Defaults & omissions:** Declared optional fields without values are `nil` (or filled from schema `default`); `args` itself is always a table at top level.

## Example

```lua
local topic = args.topic or args.text or "overview"
var.query = topic
```
