# runvil-lua

Run each section's Lua blocks in a fresh sandbox with deterministic globals for identical seeds. Yield typed requests to the scheduler instead of executing them directly. Preserve explicit nil arguments and return fresh arrays of immutable handles. Freeze the loop's handle across retries, but compact with the input allowance supplied on overflow.
