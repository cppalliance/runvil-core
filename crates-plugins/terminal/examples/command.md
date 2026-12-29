---
runvil: 0
name: command
description: Check the native shell, workspace and exit status.
uses: [terminal]
---

## Run

```lua
local shell = terminal.shell()
local result = terminal.run("echo ready")
assert(result.exit_code == 0 and result.output:find("ready"), result.output)
local failure = terminal.run("exit 7")
assert(failure.exit_code == 7)
return shell.name .. " " .. shell.version .. ": " .. result.output
```
