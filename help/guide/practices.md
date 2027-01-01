---
summary: Design a maintainable prompt and test a change by replaying a worked digest.
keywords: [digest, replay example]
---
# Best practices for Runvil prompts

For a short example of passing results between stages, see `guide/pipelines`.

## Design around the next edit

Suppose a prompt summarizes documents and publishes a digest. Put the expensive work in `## Summarize` and the layout in `## Format`. A journal can then replay the summaries while you revise the layout. Keep file writes in the last stage so you can inspect the draft first.

Give each stage an explicit result. A top-level `return` ends the chain, so save intermediate values and fall through. A helper called with `call` should return explicitly to avoid running its next sibling.

| What needs the value? | Where to put it |
|---|---|
| Code in the same Lua block | A local variable |
| Later sections in the chain | `var` for JSON values. A child sees a copy. |
| Other tasks or calls in this prompt | `store` for in-memory text files. Give concurrent writers distinct paths. |
| A tool or a linked prompt | The tool filesystem. In the CLI, mount a directory with `--workdir` to persist files on disk. |

## Choose the smallest unit of work

- Use `require("/Main/Helpers")` for reusable Lua functions in the current VM. Nest the library under a section so ordinary execution skips it.
- Use `call("Review")` for a child section that returns to its caller. Use `jump("../Retry")` to branch within the current chain.
- Use `execute("worker.md", input)` for a separate prompt with its own input schema, empty `var` and fresh `store`. List the file in `prompts:`. Encode structured results with `json.encode` before returning.

## Keep prose in Markdown

Write model instructions, templates, and prompts in Markdown directly above each `lua` block and read them through `prose`, using `{{...}}` placeholders for values such as `{{var.topic}}` or `{{item}}`. Avoid building prompts or multi-line instructions in Lua string literals.

Keep Lua blocks focused on control flow, data shaping, validation, and model or tool calls. Tool schema descriptions stay in Lua inside `tools.adhoc`. See `reference/prose` for placeholder rules, thematic breaks, and when placeholders evaluate.

## Spend model calls on judgment

Use Lua for filtering, ordering and formatting. For independent summaries, call `models.infer` once per document and collect results in input order. Save this example as `digest.md`.

````markdown
---
name: digest
description: Summarize documents in order
runvil: 0
args:
  type: object
  properties:
    docs: { type: array, items: { type: string } }
  required: [docs]
---

## Summarize

```lua
var.summaries = json.array()
if #args.docs > 0 then
  local results = tasks.fanout("Worker", args.docs)
  for i, result in ipairs(results) do
    assert(result.ok, "Incomplete summary " .. i)
    var.summaries[i] = result.text
  end
end
```

### Worker

Summarize this document in one sentence.

{{item}}

```lua
return models.infer(prose)
```

## Format

```lua
return table.concat(var.summaries, "\n\n")
```
````

Use `tasks.spawn` when a worker needs more than one exchange. Join before reading its files. A join timeout ends the wait and leaves the worker running.

## Set effort for the job

Keep routine work on the current model. For one careful review, declare a `reviewer` role under `models:` (with `fallback: default` if default substitution is acceptable) and pass `models.get("reviewer", { effort = "highest" })` to `models.infer` or `models.loop`. Use a literal level only when the exact choice matters. See `reference/models` for a fallback that catches just the unavailable setting.

Try the prompt against the smallest deployment you expect. A local model loaded with a 32768-token shared window needs room for both the input and the reply, including any counted reasoning. Set `min_context` on the role for a hard minimum. Size `max_tokens` for one round, including the answer you want to read.

## Decide what counts as finished

Call a known operation directly with `tools.call`. When the model needs to investigate, offer only the tools it needs before the first `models.loop()` round. A new section gives you fresh messages and tool offers.

Append the question with `context:user(prose)` and use `return models.loop()` for the final answer. For a validated answer, offer a stop tool and save the loop's return value. Reject invalid submissions with a reason the model can act on. A plain reply then triggers a reminder. See `reference/tools` for a complete handler.

## Test the boundary

Check the prompt, then run it. A static check can pass even when a later section reads a missing value. Try an empty collection and a single item before a large batch.

With Runvil Agent, put `{"docs":["A short document."]}` in `input.json` and configure a model. Replace `1` with the run ID printed at the pause.

```sh
runvil digest.md --input-file input.json --check
runvil digest.md --input-file input.json --stop-after Summarize
# Edit Format in digest.md, then reuse the recorded summaries.
runvil replay 1 digest.md --until-after Summarize
```

The revised `Format` section can reuse the saved summaries offline. If you add a model call there, it uses the current assignment for its role. Check the new provider before continuing: a new request can send it earlier conversation content. Inspect the answer for the provider, requested model and any name the service reported.

Changing a worker’s prompt or requested effort can stop replay before `Format`. Adding an unused `models.available()` lookup is safe: it reads the saved catalog locally. Offline, that list stays available even when you cannot send a new request. For a live review, call `models.current()` to check the current assignment instead of trusting a handle saved in `Summarize`. Forking at record zero runs every action again, including writes.
