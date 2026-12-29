# runvil-lua

Executes a section's Lua blocks inside a fresh, sandboxed VM with deterministic globals and coroutine yielding. It refuses to parse prompts, own scheduler state, or perform catalog tool calls and store operations directly. Scheduler state changes only through typed requests yielded by installed shims; malformed yields fail the block without mutating state. Standard nondeterministic functions are replaced so identical seeds produce identical runs.
