---
summary: Identify the configured shell before choosing command syntax.
---
# Identify the shell

`terminal.shell()` returns `name` and `version` for the executable selected for this run. The version is major.minor or `"unknown"` when detection failed. Use syntax supported by that shell. Windows PowerShell 5.1 uses different syntax from PowerShell 7.
