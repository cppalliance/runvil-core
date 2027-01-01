---
summary: Open a directory of linked prompts and reuse its configuration in a snapshot.
keywords: [runvil.toml, max_concurrency, publish]
---
# Workspaces

Use a workspace to run a named prompt from a directory. For one standalone file, pass its path as `prompt` to `runvil_run`. For Markdown in memory, pass `source` instead.

- `workspace` is a directory to read for **one call**.
- `workspace_id` is a **snapshot** returned by `runvil_open`. Reuse it across calls and connections to the same daemon. Choose one of these fields.
- `workdir` separately gives tools access to project files on disk. Omit it to keep tool files in memory.

## Create a collection

Save these two files in a directory named `greetings`. `runvil_open` reads existing files. The configuration file is optional.

`main.md`

````markdown
---
runvil: 0
name: main
description: Ask the greeting prompt for its result
prompts: [hello.md]
---

## Run

```lua
return execute("hello.md", {})
```
````

`hello.md`

````markdown
---
runvil: 0
name: hello
description: Return a greeting
---

## Run

```lua
return "hello"
```
````

## Run once

Expect **hello**. From the parent directory use `runvil --workspace ./greetings main.md --offline` locally or `runvil daemon run main.md --workspace ./greetings --offline` through the daemon. Over MCP use `runvil_run({"workspace":"/prompts/greetings","prompt":"main.md","offline":true})`. Substitute the absolute directory visible to the daemon.

## Reuse one snapshot

1. `runvil_open({"directory":"/prompts/greetings"})` returns `workspace_id` and `prompts`. Expect `hello.md` and `main.md`. Replace WORKSPACE_ID below with the exact private handle.
2. `runvil_get_workspace({"workspace_id":"WORKSPACE_ID"})` shows prompt names, settings and grants. `config` is null here.
3. Optional: `runvil_describe({"workspace_id":"WORKSPACE_ID","prompt":"main.md"})` inspects the merged static signature (`args`, `models`, `packs`, `linked_prompts`) without Plugins, and `runvil_check({"workspace_id":"WORKSPACE_ID","prompt":"main.md"})` validates installed Packs and any sample `input` without execution.
4. `runvil_run({"workspace_id":"WORKSPACE_ID","prompt":"main.md","offline":true})` returns **hello**. If still running, use `runvil_get_job({"job_id":"JOB_ID","wait_seconds":25})` with the returned job handle.
5. `runvil_close({"workspace_id":"WORKSPACE_ID"})` releases the snapshot. Admitted jobs keep their copy. To stop one, request `cancel`.

Equivalent shell calls:

```sh
runvil daemon open ./greetings
runvil daemon get-workspace WORKSPACE_ID
runvil daemon describe main.md --workspace-id WORKSPACE_ID
runvil daemon check main.md --workspace-id WORKSPACE_ID
runvil daemon run main.md --workspace-id WORKSPACE_ID --offline
runvil daemon close WORKSPACE_ID
```

After edits open again, use the new ID and close the old one. After an hour idle, explicit close or daemon restart, open a fresh snapshot. If an earlier submission lost its reply, look up the job first (topic `jobs`). A `run_id` selects a recording in a journal, a `job_id` selects daemon work, and a `workspace_id` selects prompts.

## Optional configuration

Add `runvil.toml` beside the prompts only to change defaults or limit access. These example names require installed Plugins, configured servers and a model endpoint named `local`.

````toml
max_concurrency = 20
publish = ["main.md"]

[plugins]
enable = ["std", "web", "mcp"]

[mcp]
servers = ["github", "linear"]

[models]
default = "local/general"
reviewer = { model = "local/reasoning", effort = "high", max_tokens = 8192 }

[files]
read = ["src", "docs"]
write = ["reports"]
````

- `max_concurrency` is a positive integer at the top of `runvil.toml`, before any table. It limits simultaneous tasks per run. If the application also sets a limit, the smaller value wins. With only one limit, that value applies. With neither, the default is 8. Submit the whole collection to `tasks.fanout` and let the Engine queue workers. Read `tasks.concurrency()` for the effective limit.
- `publish` is an optional list of indexed `.md` prompt names exposed as callable MCP tools when mounting this workspace as a prompt catalog (`runvil serve --catalog <slug>=<dir>` or `runvil mcp --workspace <dir>`), preserving declared order. When `publish` is omitted, default publication includes top-level `.md` prompts (no `/` in the relative name) whose filename does not start with `_`, keeping `_`-prefixed helpers and subdirectory prompts private while entry tools can still call them via `execute`. Explicit `publish` rejects empty names, duplicates, and unknown prompt names. Published prompts in one catalog must declare distinct MCP tool `name` values.
- `models` maps declared lowercase role names (and optional `default`) to either `"endpoint/model"` or a table `{ model = "endpoint/model", effort?, thinking?, thinking_budget?, temperature?, max_tokens? }` (`temperature` accepts integers or floats in `0..=2`). A request override (`--role`, `--model`, or MCP `roles` / `model`) replaces the workspace entry for that role in full rather than merging individual option keys, while entries for roles outside the entry prompt's linked graph are ignored. The entry and every child share the active bindings. For each declared role, the largest `min_context` anywhere in the linked prompts and any `thinking` constraint apply before the first section runs (`fallback` applies only when a role is unassigned; an invalid explicit assignment fails before section 1 runs). If a grandchild requires 131072 tokens on `reviewer`, the bound `reviewer` model must provide at least that window, even for a branch that never runs.
- `plugins.enable` selects installed Plugins by name. Omit to inherit the installed set. An empty list leaves the built-ins. Opening a workspace never loads a library beside the prompts.
- `mcp.servers` narrows the outbound MCP client to named servers. Omit it to inherit configured servers. An empty list selects none. Only the application sets connection details.
- `files` lists directory prefixes relative to the virtual root. A write grant includes reading. With this table, omitted lists grant nothing. With `workdir` the granted directories must exist inside that project. Without it files are in memory. These permissions govern Runvil file operations. Remote services enforce their own permissions.

The query returns the directory, the config filename or null, sorted prompt filenames, published entry prompt names, the configured workspace task limit, role defaults before request overrides, selected Plugin and Pack names, permitted server names, and file rules or null for inherited access. A listed prompt is indexed. Check it to validate all linked prompts.

Use exact relative filenames with the `.md` extension (top-level or in non-dot subdirectories using `/` separators; `runvil.toml` sits at the workspace root). A prompt can execute only the workspace prompts it declares in `prompts:`. A snapshot accepts up to 1024 UTF-8 files including the configuration, 16 MiB total. The daemon keeps up to 16 open snapshots.
