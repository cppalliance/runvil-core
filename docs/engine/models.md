# `models`

The entry prompt and all linked prompts share one role map. The selected model for a role must meet every reachable minimum context requirement for that role, even on an untaken branch.

Use `models.get` for one job and `models.use` to switch the chain. This review asks for the strongest available reasoning level without changing the current model:

```lua
local review = models.get("strong", { effort = "highest", max_tokens = 32768 })
messages:user(prose)
models.loop(review)
return messages[#messages].content
```

## Choose a handle

- `models.get(role_or_handle [, options]) -> handle` returns an immutable handle.
- `models.use(role_or_handle [, options]) -> handle` does the same checks, then makes the result current across sections. `call` and `tasks.spawn` copy the selection. `tasks.fanout(handle, worker, items)` selects it for the workers. `execute` starts on the child prompt's `default`.
- `models.current() -> handle` returns the current selection. On a fresh run without a model, reading a role or the current selection raises.
- `models.available([kind])` lists current catalog handles in order, optionally filtered by `chat`, `embedding`, `classifier`, `speech`, `transcription`, `image` or `video`. A catalog handle selects that deployment independently of a prompt role.

A role name starts fresh from its binding. The chain starts on `default`. Unassigned roles (`strong`, `small`, `fast`, `creative`) use the same model as `default`, each with its own requirements. Frontmatter `models:` can require a known `min_context` in tokens and boolean `thinking` per role. A fresh run checks configured models before Lua runs. The requirements still apply when you derive a handle from that role.

A handle inherits its settings. Omission and `nil` keep them. Setting any of `thinking`, `effort` or `thinking_budget` replaces all three together. To reset this group to the role or provider defaults, use `thinking = "default"` as the only reasoning option. This keeps the output cap and temperature:

```lua
local draft = models.get("fast", { thinking_budget = 4096, max_tokens = 12288 })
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
local base = models.get("strong", { max_tokens = 4096 })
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

- `thinking` (boolean), `effort` (resolved level) and `thinking_budget` report effective choices. `nil` leaves that choice to the provider. `temperature` and `max_tokens` report requested values, including inherited ones, or `nil` when omitted.
- `thinking_mode` is `always`, `never`, `switchable` or `nil` for unknown. `effort_levels` lists active names from lowest to highest (empty for none, `nil` when unknown). `default_effort` is the default active level when thinking is enabled. The provider can default to off. `budget_range.min` and `.max` are inclusive. Check `budget_range` for `nil` before indexing it.
- `context` is the deployment's window in tokens. `context_kind` is `shared` with generation or `independent` of it. `max_output` is the generation ceiling. Unknown limits and defaults read as `nil`.
- `name` and `label` identify the role or catalog entry. `model_id` is the model name without the server prefix. Other metadata: `description`, `provider`, `kind`, `images` and `voices`.

## Replay a choice

If `fast` changes models, replay still returns the saved replies offline. It also repeats the outcome of each recorded choice in task order. If `pcall(models.use, "fast", { effort = "high" })` caught a refusal, replay raises the same error and keeps the previous selection, even if the current model accepts `high`. Changing the role or requested options breaks the match.

Explicit reads use current local information. `models.available()` returns an empty list when the catalog is unavailable, so an assertion about a previous list can fail. A replayed role can still have a name and requested settings such as `effort = "highest"` while `model_id`, `provider`, `description` and `context` read as `nil`.

After the recorded work and stops match, the next live `fast` request uses today's assignment, even for a request left unanswered at the cutoff. A catalog handle keeps the exact model you selected from today's list. The current deployment must support the requirements, requested settings and tools. A new request can send earlier conversation content to the current provider. Incompatible signed history fails before sending.

## Inference and conversation

`models.infer([handle,] prompt) -> string` sends one user message without tools and returns the visible answer, excluding reasoning. It checks settings but sends input as written. Only `models.loop` prechecks and compacts history. A request to run a local tool fails this round. The call leaves `messages` and tool offers alone and works inside `tools.adhoc` handlers.

`models.loop([handle]) -> scalar | nil` runs the conversation in `messages` with the same role or catalog handle and requested settings for every round. The first round freezes both tool sets for this section entry. The Engine checks tool compatibility before sending the request. File-changing, adhoc and discovery calls run sequentially. Other calls can run in parallel.

A turn can include text and tool calls together. The loop waits for the complete reply and checks all local calls against the frozen tools before running any. A truncated or filtered batch fails even if its arguments look complete. The loop stores the assistant turn and results together in call order, then continues. Calls that the provider already ran stay in the conversation and never run locally.

- **Without a stop tool**, a plain reply ends the loop. The return value is `nil`. Read `messages[#messages].content`.
- **With a stop tool offered**, plain text triggers a reminder to call one. A successful stop call returns the handler's accepted value. Exhausting `max_tool_iterations` (default 24) raises `tool_loop_exhausted`. See `engine/tools` for retry rules.

`models.compact([handle]) -> nil` compacts `messages` once outside the loop. Use the same handle as the next loop so both plan for the same limits. Omit the handle on any of these calls to use the current model.

On a shared 32768-token window, a cap of 8192 leaves at most 24576 for input. A cap above `max_output` or filling a shared window raises. Independent limits keep the full input window. When moving to a smaller deployment, lower the cap or omit it and shorten the input. See `engine/messages` for automatic compaction.
