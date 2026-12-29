---
runvil: 0
name: workspace
description: Grant the native examples directory to verify read-only access.
uses: [terminal]
---

## Check

```lua
local shell = terminal.shell()
local windows = shell.name == "powershell" or shell.name == "pwsh"
local result = terminal.run(windows and [[
$ErrorActionPreference = "Stop"
Get-Content -LiteralPath command.md
try { Set-Content -LiteralPath forbidden -Value x; exit 1 } catch {}
Set-Content -LiteralPath "$env:TEMP/proof" -Value ok
exit 0
]] or [[
cat command.md || exit 2
if echo x > forbidden; then exit 1; fi
echo ok > "$TMPDIR/proof"
]])
assert(result.exit_code == 0 and result.output:find("name: command"), result.output)
return "verified workspace: " .. shell.name .. " " .. shell.version
```
