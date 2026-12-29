---
summary: Run one shell script with a fresh interpreter and inspect its output.
---
# Usage

- Lua id: `bash/shell`; model wire name: `Shell`; declared with `changes_files`, so the Host runs `Shell` calls from one reply one after another in listed order.
- From Lua, invoke with `tools.call("bash/shell", { command = "..." })`; offer to the model with `tools.offer("bash")`.
- Invalid arguments or shell failures (parse errors, timeouts, execution limits) return a `ToolError` to Lua scripts and trusted text holding the error message to models.

# Optional command review

When the Host enables review, Shell validates the arguments and asks once before changing directories or running the command. The `shell.run` request targets the supplied working directory (relative to `/` for a relative path) or `/` by default. It includes the exact command and the effective time limit in milliseconds. Keep secrets out of command text because the reviewer sees it.

Denial or a failed review returns a `ToolError` to both Lua and model callers. Approval permits one attempt under the same file restrictions as a call with review off. Shell reports only the final result.

# Output format

- Returns trusted output with `Exit code: <n>` followed by standard output and then standard error concatenated in one fenced code block.
- Non-zero exit codes still succeed as normal tool output.
- Output longer than 20,000 characters keeps the first 10,000 and last 10,000 characters separated by an omission line counting what was left out.

# Stateless per-call shell

- Each call starts a fresh shell at `/` (the root of the run's files, with `HOME=/`) and drops it when the call ends.
- Working directory, shell variables, exports, and functions do not persist across calls; chain dependent commands with `&&` in one call or pass `working_directory`.
- Changes to the run's files persist across calls.

# Sandbox and limits

- Runs in-process via bashkit with built-in commands plus `jq`; no external processes and no network.
- Default timeout is 30 seconds (30,000 ms). A shorter `block_until_ms` stops the command earlier, and any value above 30,000 ms is capped at 30,000 ms. There is no background execution.
- bashkit enforces its own execution limits, including a 10,000-iteration loop cap.
- File reads and single writes are each capped at 16 MiB (16,777,216 bytes).
- Writing or appending automatically creates missing parent directories.

# Virtual filesystem quirks

- Files have fixed mode 644 and directories have fixed mode 755. No file has an execute bit: run scripts with `bash script.sh` instead of `./script.sh`. `chmod` succeeds only when requesting the path's existing fixed mode.
- Timestamps are fixed to the Unix epoch (1970); `touch` creates missing files without storing modified times.
- Symlinks (`ln`) and named pipes (`mkfifo`) cannot be created, and symlink targets cannot be read.
- Writes or appends under `/dev/` fail with `NO_DEVICE` before reaching the Host; use `>&2`, `>&1`, or `> /dev/null` instead. Reads under `/dev/` read the run's files normally.
- `mktemp` creates temporary files under `/tmp` in the run's files, creating `/tmp` if absent.
