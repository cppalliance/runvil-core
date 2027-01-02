# runvil-lua

Run each section's Lua blocks in a fresh sandbox with deterministic globals for identical seeds. Leave parsing to the parser and scheduling to the runtime. Use typed shims to yield model lookups, tool calls and store requests to the scheduler instead of executing them directly. Preserve explicit nil arguments and return fresh arrays of immutable handles.
