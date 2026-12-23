# `models`

Role binding, model handles, stateless inference (`models.infer`), and tool-calling loops (`models.loop`). Roles: `default`, `strong`, `small`, `fast`, `creative` (unconfigured roles inherit from `default`).

## Functions

- **`models.use(role_or_handle [, opts]) -> handle`:** Sets the current model for this chain (`call` and `tasks.spawn` copy it; `execute` resets to child `default`). `opts` accepts `temperature` (finite `0.0..=2.0`) and `max_tokens` (whole integer `1..=4294967295`). Passing a role string resets omitted `opts` to `nil`.
- **`models.get(role) -> handle`:** Returns the base role handle (`temperature = nil`, `max_tokens = nil`) without changing the current model.
- **`models.current() -> handle`:** Returns the current model handle (raises `model_required` / `lua_runtime` if unbound).
- **`models.available([kind]) -> {handle, ...}`:** Returns an ordered array of model handles from the caller's catalog (optionally filtered by `kind`: `"chat"`, `"embedding"`, `"classifier"`, `"speech"`, `"transcription"`, `"image"`, or `"video"`). Each handle may be passed directly to `models.use`, `models.infer`, `models.loop`, or `models.compact`.
- **`models.infer([handle,] prompt) -> string`:** Sends one stateless `user` prompt with **no tools** (first argument must be a handle if 2 arguments are passed, not a role string). Does not touch `messages` or freeze tool sets; works inside `tools.adhoc` handlers.
- **`models.loop([handle]) -> scalar | nil`:** Runs the conversation in `messages` until the model finishes, freezes Static/Dynamic tool sets on round 1, and dispatches parallel non-`changes_files` calls and sequential `changes_files` / `adhoc` / discovery calls (up to `max_tool_iterations`, default `24`). Returns `nil` on plain-text exit or bare `return` from a `stop = true` tool, or the accepted scalar returned by a `stop = true` tool.
- **`models.compact([handle]) -> nil`:** Runs built-in context compaction on `messages` once outside `models.loop`.

## Handle Fields (Read-Only)

`name`, `label`, `model_id`, `description`, `context`, `max_output`, `provider`, `kind`, `images`, `voices`, `thinking`, `temperature`, `max_tokens`.

## Example

```lua
local strong = models.get("strong")
local answer = models.infer(strong, "Summarize:\n\n" .. var.notes)
```
