# Engine executor

The Engine runs a parsed prompt as a state machine. Each model round, Pack render, Pack tool call, file operation and timer is an effect. The caller answers through `Run::resume`, whether the answer is live or recorded. A run returns text or an error, including `Canceled` for a cancellation. Adhoc tool calls, `GetDynamicTools` calls and refused discovery calls run inside the Engine and report events. Model lookups read `RunParams::with_models(catalog, selection)` inputs locally. Apply recorded replacements with `Run::set_models` between steps.

`Effect::Chat` supplies the full conversation and advertised tools. Loop rounds also expose the frozen Static Set and Dynamic Set. Compact records keep message deltas and tool names so the caller can store richer request details separately.

In a recorded conversation, a `tool_reply` block answers the model's call using its original `call_id`. The Engine reports the same call's outcome separately as `Event::ToolResult`, with the event kind `tool_result`.

Lua `store` operations use a private memory store for the entry and one for each `execute` chain. For an open tool call, the caller reports file requests through `Run::request_file` and answers each with a receipt, error or drop. The enclosing call has its own answer.

With the same prompt, arguments and `RunParams` (including seed and logical start), the same answers, messages and file requests at the same steps in the same order reproduce the run while the cancel flag stays clear.
