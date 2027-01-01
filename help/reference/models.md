---
summary: Select a model, set effort and limits, or run an inference or tool loop.
---
# `models`

The entry prompt and all linked prompts share one merged `models:` map. Every declared role (plus optional `default`) must have a bound deployment (directly or through its declared `fallback`) meeting the largest `min_context` and any `thinking` constraint across the whole graph, even on an untaken branch.

Use `models.get` for one job and `models.use` to switch the chain. This review declares `models: { reviewer: { fallback: default } }` and asks for the strongest available reasoning level without changing the current model:

```lua
local review = models.get("reviewer", { effort = "highest", max_tokens = 32768 })
context:user(prose)
return models.loop(review)
```

## Choose a handle

- `models.get(role_or_handle [, options]) -> handle` returns an immutable handle.
- `models.use(role_or_handle [, options]) -> handle` does the same checks, then makes the result current across sections. `call` and `tasks.spawn` copy the selection. `tasks.fanout(handle, worker, items)` selects it for the workers. `execute` resets the child chain to the run's `default` selection.
- `models.current() -> handle` returns the current selection. On a fresh run without a model, reading `default` or the current selection raises `model_required`.
- `models.available([kind])` lists current catalog handles in order, optionally filtered by `chat`, `embedding`, `classifier`, `speech`, `transcription`, `image` or `video`. A catalog handle selects that deployment independently of a prompt role.

Declarations are static, lookups are dynamic: passing an undeclared role name to `models.get` or `models.use` raises at that line and lists the valid names for the prompt graph. A role name starts fresh from its binding. The chain starts on `default` when bound. Declaring `default: {}` requires `default` at launch; omitting `default: {}` leaves it optional so tools-only or catalog-only prompts can start with no `default` bound. Non-default roles never fall back to `default` implicitly - declare `fallback: default` (or `fallback: <other_role>`) under `models:` when substitution is intended. Frontmatter `models:` can set an optional `description`, require a known `min_context` in tokens, constrain boolean `thinking`, and declare a scalar `fallback` per role. A fresh run checks every declared role and any caller binding options before Lua runs, and those requirements still apply when you derive a handle from that role.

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
- `name` and `label` identify the role or catalog entry. `model_id` is the model name without the server prefix. Other metadata: `description`, `provider`, `kind`, `images` (`true`, `false`, or `nil` when unknown) and `voices`.

## Replay a choice

`models.available()`, `models.get()`, `models.use()` and `models.current()` read the active catalog locally. A handle keeps the metadata it had when you obtained it. After a switch, read `models.current()` or `models.get(handle)` for current capabilities. The live `sys.model` reflects the change. Already rendered prose keeps its text.

Replay starts with the saved catalog and applies each saved change at the same point. For example, if `pcall(models.use, "reviewer", { effort = "high" })` caught a refusal, replay checks the same capabilities even if today’s model accepts `high`. An unused lookup does not change replay.

An offline continuation keeps the last saved catalog. Seeing a model in that list tells you what the prompt can inspect. A new inference still needs a live connection. If a live continuation removes an exact catalog entry, using that handle fails with `model_absent`.

After the recorded work and stops match, the next live `reviewer` request uses today's assignment and caller binding options, even for a request left unanswered at the cutoff. Prefix comparison checks the prompt's own Lua-requested options rather than caller binding options or resolved provider defaults, so changing a scalar role's deployment or binding options in `runvil.toml` or `--role` replays the recorded prefix cleanly. A catalog handle keeps the exact model you selected from the list you saw. The current deployment must support the requirements, requested settings and tools. A new request can send earlier conversation content to the current provider. Incompatible signed history fails before sending. See `manual/errors` for the distinction between model setup and inference errors.

## Inference and conversation

`models.infer([handle,] prompt) -> string` sends one user message without tools and returns the visible answer, excluding reasoning. It checks settings but sends input as written. Only `models.loop` prechecks and compacts history. A request to run a local tool fails this round. The call leaves history, inbox and tool offers alone and works inside `tools.adhoc` handlers.

`models.loop([handle]) -> scalar | nil` runs the section conversation with the same role or catalog handle and requested settings for every round. Omit the handle to use the current model. The first round freezes both tool sets for this section entry. The Engine checks tool compatibility before sending the request. File-changing, adhoc and discovery calls run sequentially. Other calls can run in parallel.

A turn can include text and tool calls together. The loop waits for the complete reply and checks all local calls against the frozen tools before running any. A truncated or filtered batch fails even if its arguments look complete. The loop stores the assistant turn and results together in call order, then continues. Calls that the provider already ran stay in the conversation and never run locally.

- **Without a stop tool**, the loop returns the final answer string, including `""` for accepted empty text. After appending a plain reply it checks the inbox. New input keeps that reply in history and starts another round. At the round cap it returns the reply immediately and leaves late input queued.
- **With a stop tool offered**, plain text triggers a reminder to call one. A successful stop call returns the handler's accepted value. Exhausting `max_tool_iterations` (default 24) raises `tool_loop_exhausted`. See `reference/tools` for retry rules.

Before dispatch the loop takes queued messages in order and labels each as incoming user text. Input during a pending chat withdraws and reissues the same round with the new text. During tool execution the batch finishes first. An accepted stop skips the final inbox check.

On a shared 32768-token window, a cap of 8192 leaves at most 24576 for input. A cap above `max_output` or filling a shared window raises. Independent limits keep the full input window. When moving to a smaller deployment, lower the cap or omit it and shorten the input. See `reference/messages` for automatic compaction.
