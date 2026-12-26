# `sys`

Sealed read-only global exposing current run, task, section, and model metadata (string keys only; reading unknown keys or writing raises).

## Fields

- `sys.when` (`string`): Run start timestamp in RFC 3339 UTC `Z` format (supplied by Host timer).
- `sys.id` (`string`): Deterministic section entry id (`"0.0"`, `"0.1"`, ...).
- `sys.taskid` (`string`): Deterministic task id (`"0"` on the main walk and its `call`/`execute` chains; `"0.0"`, `"0.1"`, ... inside spawned tasks/fanout arms).
- `sys.section_name` (`string`): Current section heading text without `#` (`""` in the preamble).
- `sys.section_count` (`integer`): Top-level section count in the current prompt (including a Lua preamble).
- `sys.index` (`integer | nil`): 1-based item index inside `tasks.fanout` or explicit `tasks.spawn(..., { index = n })` (persists across that task chain; `nil` in main walk and `call`/`execute`).
- `sys.model` (`string | nil`): The chain's current local model name without the server prefix. Reading it raises until the first tool dispatch installs it for a selected model or role. It then tracks `models.use`. During replay an unresolved role reads as `nil`. For a one-off `models.loop(handle)`, read `handle.model_id` and `handle.effort` directly. See `engine/models`.

## Example

```lua
local path = string.format("arms/%s.md", tostring(sys.index or 0))
store.write(path, var.result)
```
