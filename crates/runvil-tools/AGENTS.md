# runvil-tools

This crate builds immutable model-facing static and dynamic tool sets, generates discovery tools, and resolves client tool calls. It refuses to depend on the Engine or a Lua runtime. Wire names must stay unique across both sets, and tools offered in both stay static. Direct calls to dynamic tools resolve to an error refusal instead of invoking them.
