---
summary: Write and run a first prompt using a worked greeting example.
---
# Operating `runvil` (Model Entry Card)

Save as `hello.md`. Every linked prompt needs `runvil: 0`.

````markdown
---
name: hello
description: Greet the caller
runvil: 0
---

## Prepare

```lua
var.name = args.text or "world"
```

## Greet

Hello, {{var.name}}!

```lua
return prose
```
````

Expect **Hello, Ada!** Choose one:

- Local: `runvil hello.md --input Ada --offline` (or `--source "<markdown>"` / `-` on stdin)
- Daemon: `runvil daemon run hello.md --input Ada --offline`
- MCP: `runvil_run({"prompt":"hello.md","input":"Ada","offline":true})` with a path the daemon can read. For inline Markdown use `source` instead of `prompt`.

To validate only, use `runvil hello.md --check`, `runvil --check --source "<markdown>"` or `runvil_check({"prompt":"hello.md"})`. Live CLI runs and `runvil models` route through `runvil serve` by default (pass `--no-daemon` or set `RUNVIL_NO_DAEMON=1` for an in-process direct broker). `--check` and `--offline` stay local without starting a daemon, and offline runs still execute Lua and file writes.

Inspect the stored global default model with `runvil models --json default`. Clear it with `runvil models default --clear`. For `auth`, `models` and `service`, `--error-format json` works before or after the subcommand.

`runvil auth test --json` keeps probe results on stdout even when verification fails. A failed probe adds a diagnostic on stderr and exits with code 3.

Try `runvil doc replay` or `runvil_doc({"topics":["replay"]})` to pause and edit this example. To inspect a pause before cleanup, pass `run.paused_at_seq` from inspection JSON to `--at`, or `pause_seq` from the job to `at`.

Use `runvil step 1` for one section or `runvil step 1 --effect` for one effect. For a named stop use `runvil continue 1 --stop-before Greet`.

Inspect interrupted runs before starting fresh in the same journal. Agent marks a sole unfinished run failed and refuses automatic cleanup when several remain.

For syntax request `manual`, for a directory `workspaces`, for a lost reply `jobs`.

Daemon calls resolve relative file paths against `workdir` and keep workspace prompt names unchanged. Local daemon transport errors exit 1. If a submission loses its reply, look up its saved retry key before repeating work.

Use `runvil_models({"discover":false})` for bindings alone. Even with the keyring disabled, discovery can contact providers configured through the environment. Finish jobs and save results before reinstalling the service.

