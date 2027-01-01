---
summary: Inspect run, section and model metadata or the current worker index.
---
# `sys`

Sealed read-only global exposing current run, task, section, and model metadata (string keys only; reading unknown keys or writing raises).

## Fields

- `sys.when` (`string`): Run start timestamp in RFC 3339 UTC `Z` format (supplied by Host timer).
- `sys.id` (`string`): Deterministic section entry id (`"0.0"`, `"0.1"`, ...).
- `sys.taskid` (`string`): Deterministic task id (`"0"` on the main walk and its `call`/`execute` chains; `"0.0"`, `"0.1"`, ... inside spawned tasks/fanout arms).
- `sys.section_name` (`string`): Current section heading text without `#` (`""` in the preamble).
- `sys.section_count` (`integer`): Top-level section count in the current prompt (including a Lua preamble).
- `sys.index` is the 1-based item position in a `tasks.fanout` worker or the non-negative integer supplied to `tasks.spawn(..., { index = n })`. It persists across that task chain. Reading it raises `unknown sys field 'index'` on the main walk, inside `call` or `execute`, and in a task spawned without an index.
- `sys.model` (`string | nil`): The chain's current local model name without the server prefix. Reading it raises until the first tool dispatch installs it for a selected model or declared role. It then tracks `models.use`. When `default` is unbound or a replayed role has no deployment, `sys.model` reads as `nil`. For a one-off `models.loop(handle)`, read `handle.model_id` and `handle.effort` directly. See `reference/models`.

## Example

In a fanout worker, the first item returns `arms/1.md`. An explicit spawn index of zero gives `arms/0.md`. Use this only where an index is supplied. When the field is absent, `sys.index or 0` raises before Lua can evaluate the fallback.

```lua
return string.format("arms/%d.md", sys.index)
```
