---
summary: Supply input or poll for output from a running command.
---
# Continue a command

`terminal.poll(id)` collects output without sending input. `terminal.write(id, "yes\n")` sends input to a command started with `tty=true`, subject to the same one-attempt review. A denial leaves the session available. Both accept a final options table with `yield_time_ms` and `max_output_tokens`.

Each call waits up to the selected interval or until exit, whichever comes first. A write defaults to 250 ms and a poll to 5 seconds. This is a time limit on waiting, not prompt detection or a process timeout. Use the returned `session_id` for the next call. When `exit_code` appears the session is finished. A failed write may be partial; do not automatically resend it.
