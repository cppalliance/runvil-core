---
summary: Look up assigned models, select one handle, set effort and limits, or run an inference or tool loop.
---
# `models`

Use `models.get_all` to iterate a role's assignments, `models.get` when you need exactly one and `models.use` to make it current. Use `models.available` to discover deployments independently of assignments.

This text-only review declares `models: { reviewer: { requires: [no-tools], fallback: default } }` and asks for the strongest available reasoning level without changing the current model:

```lua
local review = models.get("reviewer", { effort = "highest", max_tokens = 32768 })
context:user(prose)
return models.loop(review)
```

## Choose a handle

- `models.get_all(name)` returns a fresh, one-based array of immutable handles in assignment order, including duplicates. A bound scalar returns one element. An empty optional list or unbound implicit `default` returns `{}`.
- `models.get(role_or_handle [, options])` returns one handle. A role with zero assignments raises `model_required`. More than one raises `invalid_value` with the count. A role name starts fresh from its binding.
- `models.use(role_or_handle [, options])` does the same checks, then selects that handle across sections. A failed call leaves the selection and `sys.model` unchanged. Catch the error with `pcall` to keep working with the previous selection. `call` and `tasks.spawn` copy the selection. `execute` starts the child on `default`.
- `models.current()` returns the chain's selection. The chain starts on `default` when bound. Without a selection, this raises `model_required` even if another role has exactly one assignment.
- `models.available([kind])` lists each catalog deployment once in catalog order, optionally filtered by `chat`, `embedding`, `classifier`, `speech`, `transcription`, `image` or `video`.

For `clerks: { multiple: true, min: 0 }`, select only when exactly one clerk is assigned. With several clerks, this example changes the output limit for just the first one:

```lua
local clerks = models.get_all("clerks")
if #clerks == 1 then
    models.use("clerks")
elseif #clerks > 1 then
    local first = models.get(clerks[1], { max_tokens = 2048 })
    log(first.name .. ": " .. (first.effort or "provider default"))
end
```

`clerks[2]` is a display label. Pass the handle `clerks[2]`, not the string `"clerks[2]"`. Unknown role names raise at the call site and list the valid names. See `reference/tasks` to run workers for every member.

Before Lua runs, the Engine checks each declared role and every member against the merged requirements, even on untaken branches. Derived handles keep those requirements. See `manual/frontmatter` for bounds and scalar fallbacks.

## Match the model to the request

`requires: [no-tools]` lets a role start with a model that cannot call tools. It does not remove tools from `models.loop`. Runvil checks the actual offers and any earlier tool exchanges before sending each round, including when you pass a handle from `models.available()`. For a single text question that ignores offers and history, use `models.infer`.

Both calls need a chat model with text output. A picture in a message or tool result also needs image input (`handle.images`, called `vision` in frontmatter). A round with pictures and tools needs both together. The `images` requirement checks image **output**. Neither call generates pictures.

Some models can call tools only with thinking off. If the reviewer can switch and its role permits that choice, startup checks that turning thinking off would work but leaves your settings alone. With a tool already offered, turn it off for this loop:

```lua
local reviewer = models.get("reviewer", { thinking = false })
context:user(prose)
return models.loop(reviewer)
```

If the role requires both tools and `thinking: true`, choose a model that supports them together. A capability refusal stops that request before sending it. Earlier rounds and tool calls may already have run. Catch the error with `pcall` to change the handle and retry the current conversation.

## Set defaults and overrides

Settings apply in three layers: provider defaults, then caller binding options (from `runvil.toml` `[models]`, MCP `roles`, or CLI `--role`), then explicit Lua options in `models.get` or `models.use`. A frontmatter `thinking: true` or `thinking: false` is a role requirement that neither caller bindings nor Lua can violate, whereas a caller binding with `thinking = false` sets only the default and still lets Lua turn reasoning on for one handle.

A handle inherits its settings. Omission and `nil` keep them. Setting any of `thinking`, `effort` or `thinking_budget` in Lua replaces all three together. To clear Lua's reasoning override back to the caller binding's reasoning setting (or the role requirement / provider default when the binding set none), use `thinking = "default"` as the only reasoning option. This keeps the output cap and temperature:

```lua
local draft = models.get("drafter", { thinking_budget = 4096, max_tokens = 12288 })
local text = models.infer(draft, prose)
local edit = models.get(draft, { thinking = "default" })
return models.infer(edit, "Shorten this:\n" .. text)
```

## Options

- `effort` takes a case-sensitive level or `"lowest"` / `"highest"` for the first / last active level. For example, `"highest"` selects `high` on Carbon and `xhigh` on Neon. `"max"` is a literal level. `"minimal"` still permits thinking.
- `thinking_budget` requests a positive number of reasoning tokens on a deployment with a native budget. Actual use and cost can vary. Some deployments require a larger `max_tokens` than the budget. Combine effort and budget only where both work independently. The Engine never converts between them.
- `thinking = true` selects the supported on mode, which can supply an effort or budget. `false` requires actual off. Effort or a budget normally turns thinking on. Only an independent response effort can accompany off.
- `max_tokens` caps generation per round, including reasoning where counted. Leave room for the visible answer. Both token options take whole numbers from 1 to 4294967295, subject to deployment limits.
- `temperature` takes a finite number from 0 to 2. A deployment may narrow the range, forbid sampling overrides or require thinking off.

Omit optional settings to keep provider defaults, including any cap required by the transport. Plain inference works when thinking support is unknown. An explicit reasoning request then fails.

## Recover from an unavailable level

`get` and `use` reject invalid settings before changing the selection or calling a model. Catch only the choice you can replace. Here `high` is an acceptable substitute for `xhigh`; a missing `high` still raises.

```lua
local base = models.get("reviewer", { max_tokens = 4096 })
local ok, review = pcall(models.get, base, { effort = "xhigh" })
if not ok then
    local err = review
    if type(err) == "table" and err.reason == "unsupported_setting" and err.name == "effort" then
        review = models.get(base, { effort = "high" })
    else
        error(err)
    end
end
return models.infer(review, prose)
```

For option errors, branch on `err.reason` and display `err.message`:

- `unsupported_setting`: the deployment lacks this setting or level. Only `err.name == "effort"` with this reason means the deployment offers active levels but lacks the literal level you requested. Changing levels cannot fix unsupported thinking, an empty level list or an unsupported temperature or tool setting.
- `unknown_capability`: the needed thinking support or default is unknown.
- `conflicting_settings`: the settings cannot work together.
- `requirement_conflict`: the change would violate a role requirement, such as turning off required thinking.
- `invalid_value`: a key, type, value or limit is invalid.

## Inspect a handle

Read these fields directly, for example `review.effort`. Inspection is optional.

- `thinking` (boolean), `effort` (resolved level) and `thinking_budget` report effective choices. `nil` leaves that choice to the provider. `temperature` and `max_tokens` report requested values, including caller binding defaults and inherited Lua overrides, or `nil` when omitted.
- `thinking_mode` is `always`, `never`, `switchable` or `nil` for unknown. `effort_levels` lists active names from lowest to highest (empty for none, `nil` when unknown). `default_effort` is the default active level when thinking is enabled. The provider can default to off. `budget_range.min` and `.max` are inclusive. Check `budget_range` for `nil` before indexing it.
- `context` is the deployment's window in tokens. `context_kind` is `shared` with generation or `independent` of it. `max_output` is the generation ceiling. Unknown limits and defaults read as `nil`.
- `images` reports whether the model can read images (`true`, `false`, or `nil` when unknown). Check the catalog's `output.image` for image generation. See `agent/cli` for how to read the listing.
- `name` and `label` identify the role or catalog entry. `model_id` is the model name without the server prefix. Other metadata: `description`, `provider`, `kind` and `voices`. You can inspect non-chat, retired and rerouted models even though the chat client rejects requests to them.

## Replay a choice

Model lookups read the active snapshot locally. A handle keeps the metadata it had when you obtained it. After a switch, read `models.current()` or `models.get(handle)` for current capabilities. The live `sys.model` reflects the change. Already rendered prose keeps its text.

Reading a capability makes that value a condition for using the same role, list member or catalog entry in this section. This applies to `context`, `context_kind`, `max_output`, `kind`, `images`, `voices`, `thinking_mode`, `effort_levels`, `default_effort` and `budget_range`. It includes `nil` and list order. Reading a label, model ID or invocation setting such as `effort` leaves the choice free to change.

If the live value differs, `models.infer` or `models.loop` raises `requirements_unmet` with `err.reason == "capability_changed"` before sending the request. A wait, a join or another lookup preserves the earlier read. A new section starts fresh. For example, if the prompt declares `writer` and `editor`, try the editor on a conflict:

```lua
local writer = models.get("writer")
local style = (writer.context or 0) >= 65536 and "detailed" or "brief"
local ok, reply = pcall(models.infer, writer, "Write a " .. style .. " summary:\n" .. prose)
if ok then return reply end
if reply.reason == "capability_changed" then
    return models.infer(models.get("editor"), "Summarize:\n" .. prose)
end
error(reply, 0)
```

Replay starts with the saved catalog and applies each saved change at the same point. For example, if `pcall(models.use, "reviewer", { effort = "high" })` caught a refusal, replay checks the same capabilities even if today’s model accepts `high`. An unused lookup does not change replay.

An offline continuation keeps the last saved catalog. Seeing a model in that list tells you what the prompt can inspect. A new inference still needs a live connection. If a live continuation removes a deployment pinned by a catalog handle or list member, using that handle raises `requirements_unmet` with `err.reason == "model_absent"` before dispatch.

On a live fork, a saved list member keeps its deployment, original index and caller settings, even when obtained with `models.get`. Runvil checks every replacement list member before installing the list. A failed replacement leaves the previous list and selection intact. A fresh `models.get_all` reads the installed list. A scalar handle follows reassignment even when obtained with `models.get_all`. Runvil checks the replacement model's capabilities on the next use. See `agent/replay` for continuation rules.

After the recorded work and stops match, the next live `reviewer` request uses today's assignment and caller binding options, even for a request left unanswered at the cutoff. Prefix comparison checks the prompt's own Lua-requested options rather than caller binding options or resolved provider defaults, so changing a scalar role's deployment or binding options in `runvil.toml` or `--role` replays the recorded prefix cleanly. A catalog handle keeps the exact model you selected from the list you saw. The current deployment must support the requirements, requested settings and tools. A new request can send earlier conversation content to the current provider. Incompatible signed history fails before sending. See `manual/errors` for the distinction between model setup and inference errors.

## Inference and conversation

`models.infer([handle,] prompt) -> string` sends one user message without tools and returns the visible answer, excluding reasoning. It checks settings but sends input as written. Only `models.loop` prechecks and compacts history. A request to run a local tool fails this round. The call leaves history, inbox and tool offers alone and works inside `tools.adhoc` handlers.

`models.loop([handle]) -> scalar | nil` runs the section conversation with the same role or catalog handle and requested settings for every round. Omit the handle to use the current model. The first round freezes both tool sets for this section entry. The Engine checks tool compatibility before sending the request. File-changing, adhoc and discovery calls run sequentially. Other calls can run in parallel.

A turn can include text and tool calls together. The loop waits for the complete reply and checks all local calls against the frozen tools before running any. A truncated or filtered batch fails even if its arguments look complete. The loop stores the assistant turn and results together in call order, then continues. Calls that the provider already ran stay in the conversation and never run locally.

- **Without a stop tool**, the loop returns the final answer string, including `""` for accepted empty text. After appending a plain reply it checks the inbox. New input keeps that reply in history and starts another round. At the round cap it returns the reply immediately and leaves late input queued.
- **With a stop tool offered**, plain text triggers a reminder to call one. A successful stop call returns the handler's accepted value. Exhausting `max_tool_iterations` (default 24) raises `tool_loop_exhausted`. See `reference/tools` for retry rules.

Before dispatch the loop takes queued messages in order and labels each as incoming user text. Input during a pending chat withdraws and reissues the same round with the new text. During tool execution the batch finishes first. An accepted stop skips the final inbox check.

On a shared 32768-token window, a cap of 8192 leaves at most 24576 for input. A cap above `max_output` or filling a shared window raises. Independent limits keep the full input window. When moving to a smaller deployment, lower the cap or omit it and shorten the input. See `reference/messages` for automatic compaction.
