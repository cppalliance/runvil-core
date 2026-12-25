# `models`

Use `models.infer` for one independent request. Use `models.loop` for a conversation or tool calls.

## Inference and conversation

`models.infer([handle,] prompt) -> string` sends one user message without tools and returns the visible answer, excluding reasoning. A request to run a local tool fails this round. The call leaves `messages` and tool offers alone and works inside `tools.adhoc` handlers. Pass a handle for a specific role.

```lua
local strong = models.get("strong")
return models.infer(strong, "Summarize:\n\n" .. var.notes)
```

`models.loop([handle]) -> scalar | nil` runs the conversation in `messages`. The first round freezes both tool sets for this section entry. File-changing, adhoc and discovery calls run sequentially. Other calls can run in parallel.

A turn can include text and tool calls together. The loop waits for the complete reply and checks all local calls against the frozen tools before running any. A truncated or filtered batch fails even if its arguments look complete. The loop stores the assistant turn and results together in call order, then continues. Calls that the provider already ran stay in the conversation and never run locally.

- **Without a stop tool**, a plain reply ends the loop. The return value is `nil`. Read the reply from `messages` as shown below.
- **With a stop tool offered**, plain text triggers a reminder to call one. A successful stop call returns the handler's accepted value. Exhausting `max_tool_iterations` (default 24) raises `tool_loop_exhausted`. See `engine/tools` for retry rules.

For an ordinary text reply, use this pattern.

```lua
messages:user(prose)
models.loop()
return messages[#messages].content
```

`models.compact([handle]) -> nil` performs one context compaction on `messages` outside the loop. The compactor keeps a signed exchange intact or summarizes or discards it as a whole.

## Choosing a model

Unconfigured roles (`strong`, `small`, `fast`, `creative`) inherit from `default`.

- **`models.use(role_or_handle [, opts]) -> handle`:** Sets the current model for this chain (`call` and `tasks.spawn` copy it; `execute` resets to child `default`). `opts` accepts `temperature` (finite `0.0..=2.0`) and `max_tokens` (whole integer `1..=4294967295`). Passing a role string resets omitted `opts` to `nil`.
- **`models.get(role) -> handle`:** Returns the base role handle (`temperature = nil`, `max_tokens = nil`) without changing the current model.
- **`models.current() -> handle`:** Returns the current model handle (raises `model_required` / `lua_runtime` if unbound).
- **`models.available([kind]) -> {handle, ...}`:** Returns an ordered array of model handles from the caller's catalog (optionally filtered by `kind`: `"chat"`, `"embedding"`, `"classifier"`, `"speech"`, `"transcription"`, `"image"`, or `"video"`). Each handle may be passed directly to `models.use`, `models.infer`, `models.loop`, or `models.compact`.

## Handle Fields (Read-Only)

`name`, `label`, `model_id`, `description`, `context`, `max_output`, `provider`, `kind`, `images`, `voices`, `thinking`, `temperature`, `max_tokens`.
