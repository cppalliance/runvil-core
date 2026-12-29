---
summary: Build the conversation for a model loop and manage its context budget.
keywords: [context, conversation history]
---
# `context`

Each section entry starts with fresh history for `models.loop`. The task inbox survives section changes. The Engine protects the `context` global and manages history, tool exchanges and compaction.

## Build a conversation

Each method takes exactly one argument and returns no values. Put system instructions before dialogue.

- `context:system(content)`
- `context:user(content)`
- `context:assistant(content)`

Pass a string or a nonempty list of supported parts such as `{type="text", text="..."}` or `{type="image_url", image_url={url="..."}}`. Invalid input raises before history changes.

Only the Engine can append during a loop in this section. Appending from its adhoc handlers raises. After the loop returns or you catch an error, you can append again.

## Breaking changes

Replace `messages` builders with separate `context` calls. Rename any global of your own called `context`. Lua can only append, so keep data you need later in locals. Remove manual compaction and retention tags.

Check branches that expected `nil` from an ordinary loop: the result is now the final answer string. Record fresh journals for replay under this contract.

## Fit a conversation

`models.loop` estimates input before each round. Cached tokens still count. On a shared window it reserves the full output cap once, estimating a reserve only when the provider chooses the cap. Independent windows keep their input allowance. Any separate input limit also applies.

Above 85% of the allowance, the loop can prune or summarize older history even when the request fits. An exact fit passes the hard limit check. The Engine preserves leading system instructions and recent history and keeps tool batches and signed exchanges together. On overflow the loop tries compaction once, then raises `context_exhausted` if the conversation still cannot fit. `models.infer` skips this conversation check. See `reference/models`.

Replay checks the exact records, including tool results and private output, before reusing a saved compaction decision and input allowance. It reproduces pruning and reuses any saved summary reply. A new round in the same loop uses current limits. A loop request already issued at the cutoff must fit as written or it fails before sending.

## What the model sees

The Engine combines leading system records, joins consecutive user texts with `"\n\n"` and combines adjacent assistant text you wrote in Lua. The next round sends model output in its original order, including signed empty blocks, followed by the matching tool results and their error status.

```lua
context:user("Summarize the report.")
context:user("Use one line.")
return models.loop()
```
