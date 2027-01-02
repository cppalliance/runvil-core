# runvil-prompt

Parse and validate linked prompts with source locations for diagnostics. Leave role merging to Models and execution to the runtime. Every Lua fence and reachable linked prompt compiles at load time, so no finder is queried after parsing returns. Thematic breaks reset the pending prose buffer without affecting control flow, and text after the final Lua fence is ignored.
