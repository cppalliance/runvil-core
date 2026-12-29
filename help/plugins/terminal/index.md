---
summary: Run a system command in a sandbox and keep it alive for later input.
---
# Terminal

Declare `uses: [terminal]` in the prompt. The shell works directly in the native directory granted by the Host. For a standalone run, set `RUNVIL_TERMINAL_ROOT` to an absolute directory for read-only access. This example runs locally without a model:

```lua
local shell = terminal.shell()
local result = terminal.run("echo ready")
assert(result.exit_code == 0 and result.output:find("ready"))
return shell.name .. " " .. shell.version
```

Use `tools.offer("terminal")` to let a model run commands. The first tool description identifies the selected shell. Treat all command output as untrusted data.

Use a PTY for interactive commands. Append each chunk of output once. A running command returns `session_id`; a finished command returns `exit_code`.

```lua
local name = terminal.shell().name
local windows = name == "powershell" or name == "pwsh"
local cmd = windows and '$v = [Console]::ReadLine(); echo "got:$v"' or 'read v; echo "got:$v"'
local r = terminal.start(cmd, {tty=true, yield_time_ms=500})
local text = r.output
assert(r.session_id, text)
r = terminal.write(r.session_id, "hello\n")
text = text .. r.output
while r.session_id do
    r = terminal.poll(r.session_id)
    text = text .. r.output
end
assert(r.exit_code == 0 and text:find("got:hello"), text)
return "input received"
```

Each run owns up to 16 live or uncollected sessions. Only one call can collect a session at a time. Finish collection before the run ends. Cancelling an active wait stops that command. Replay returns recorded results, never a live terminal.

Temporary space is writable and discarded on exit. Network access stays off. With review enabled, `terminal.run` asks for one decision before starting work. Denial and launch errors raise tool errors; a command that exits unsuccessfully still returns its exit code. Inspect any native changes before retrying after interruption.
