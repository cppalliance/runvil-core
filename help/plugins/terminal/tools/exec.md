---
summary: Start a command and collect output or a handle to continue it.
---
# Run a command

`terminal.run("echo ready", {workdir="src"})` waits for completion. The directory must already exist inside the workspace. Omit `shell` to use the detected executable. Profile loading defaults to off. Check `exit_code` before using `output`. Captured output keeps the most recent 1 MiB; `max_output_tokens` can lower that limit.

For long commands use `terminal.start(cmd, {yield_time_ms=500})`. A short command can finish immediately. Set `tty=true` for interactive input. A model call and `terminal.start` wait up to 10 seconds by default. The Plugin clamps the initial wait to 250 through 30,000 ms. Collect remaining output with `terminal.poll(result.session_id)`.
