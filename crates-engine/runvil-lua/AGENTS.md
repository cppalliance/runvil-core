# runvil-lua

Run each section's Lua blocks in a fresh sandbox with deterministic globals for identical seeds. Leave parsing to the parser and scheduling to the runtime. Yield typed tool and store requests through installed shims instead of executing them directly. Preserve explicit nil arguments and return fresh arrays of immutable handles.
