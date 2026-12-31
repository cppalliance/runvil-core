---
summary: Connect an editor to Runvil to run prompts and retrieve documentation over MCP.
---
# Connect an editor to Runvil

Use Runvil as your editor's MCP **server** to check, run and debug prompts. For Lua calling other servers request `mcp` (the Pack) or `mcp-client` (settings and execution limits).

## Connect and try a tool

For on-demand startup, add this entry to the editor's MCP configuration, for example `.cursor/mcp.json`:

```json
{"mcpServers":{"runvil":{"command":"runvil","args":["mcp"]}}}
```

`runvil mcp` bridges stdio to a local daemon. For an always-on HTTP connection use `runvil service install` and the URL it prints, or launch `runvil serve --port 8190` in the foreground. Use this configuration **instead** for port 8190:

```json
{"mcpServers":{"runvil":{"url":"http://127.0.0.1:8190/mcp"}}}
```

1. Call `runvil_doc({})` for the index, then `runvil_doc({"topics":["quickstart"]})` for a complete prompt. The connected daemon describes its own build. `serverInfo.version` reports the SemVer version; compare it with `runvil --version` (or `/health` for `built_at` and `build_id`) if your local help differs.
2. Run directly: `runvil_run({"prompt":"hello.md","offline":true})`. Use an absolute path visible to the daemon if its working directory differs. To validate without executing, use `runvil_check` with `prompt` only.
3. Read the returned result. If pending, use `runvil_get_job({"job_id":"JOB_ID","wait_seconds":25})` with the actual handle. See `jobs` before submitting work you need to recover. For a recording, keep the returned `journal` and `run_id` for `inspect` and `replay`.

Clients supporting resources can also read `runvil://docs/index`, `runvil://docs/model-card`, `runvil://docs/replay` or another exact topic under `runvil://docs/`. The tools work independently of resource support.

## Client integration

Refresh `tools/list` and cached input schemas after an upgrade. Use the same operation names and arguments across protocol revisions. Read `structuredContent` when available or the text result otherwise. For progress supply a progress token on an active wait. Dropping the request ends that wait; to stop a job call `runvil_cancel` and check its final status.

**MCP Tasks are optional.** For the 2026-07-28 protocol, declare the extension on each request that accepts a native task and on each task operation. A client can switch between the two paths on successive calls. Check the response:

- `resultType: "complete"` finishes the **request**. If `structuredContent.status` is `queued` or `running`, the **job** still needs `runvil_get_job`. This is possible even when Tasks was declared.
- `resultType: "task"` returns a private `taskId`. Poll `tasks/get` with that ID at `pollIntervalMs`. On completion, read the embedded tool result including `isError`. A breakpoint completes the operation. `tasks/cancel` requests cancellation; check the outcome with `tasks/get`. Keep the protocol ID separate from Runvil's `job_id` and the `task_id` inside a recording.

For raw HTTP use `Content-Type: application/json`, `Accept: application/json, text/event-stream`, `MCP-Protocol-Version: 2026-07-28` and `Mcp-Method` equal to the RPC method. Set `Mcp-Name` to the tool name for `tools/call`, the URI for `resources/read` or the private task ID for `tasks/get`, `tasks/update` and `tasks/cancel`. Include this metadata inside `params`:

```json
{"_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientCapabilities":{"extensions":{"io.modelcontextprotocol/tasks":{}}}}}
```

For ordinary tools only, set `io.modelcontextprotocol/clientCapabilities` to `{}`. Use `server/discover` to check the daemon's capabilities. Older clients use `initialize` and ordinary tools.

## Upgrading a client

Replace `runvil_continue` with `runvil_replay` and `runvil_step` with `runvil_replay` plus `step` set to `section` or `effect`. Use `until_record` for prefix length and `timeout_seconds` for execution. Pass `workspace_id` for an open snapshot, `workspace` for a directory. Use `runvil_get_job` for a job, `runvil_runs` for a journal and `runvil_inspect` for one recording with boolean selectors such as `rounds: true`. Clients using the old task list or result methods should use Runvil job handles or modern Tasks.

## Service management

`runvil serve` listens on one loopback port (`127.0.0.1:8190` by default) and serves both MCP and the local gateway API:

- `POST /mcp`, `GET /mcp`, `DELETE /mcp`: Streamable HTTP MCP server.
- `GET /v1/models`: standard model listing (`?provider=<id>&discover=true|false`) with Runvil capability descriptors and role selection.
- `POST /runvil/v1/infer`: lossless Runvil inference RPC returning JSON (`stream: false`) or Server-Sent Events (`stream: true`).
- `POST /runvil/v1/search`: rate-limited Brave web search sharing one per-key pacer across concurrent gateway requests.
- `POST /runvil/v1/shutdown`: graceful daemon shutdown (`X-Runvil-If-Idle: 1` returns `409 Conflict` while MCP jobs or gateway calls are active).
- `GET /openapi.json`: OpenAPI 3.1 document covering all HTTP routes, JSON Schemas, and embedded MCP tools (`runvil schema [--out PATH]` emits the same document offline).
- `GET /health`: unauthenticated liveness, build fingerprint, and active-job count probe.

`GET /v1/models`, `POST /runvil/v1/infer`, `POST /runvil/v1/search`, and `POST /runvil/v1/shutdown` require an `Authorization` header with the `Bearer` scheme using the `token` recorded in `~/.runvil/run/daemon.json`. Gateway HTTP routes (`/v1/models`, `/runvil/v1/infer`, `/runvil/v1/search`) read current credentials, custom endpoints, and role bindings on each request so edits saved via `runvil auth` or `runvil login` apply without restarting `runvil serve`. MCP prompt runs, installed Plugins, and outbound MCP servers keep the daemon's startup snapshot until restart.

`runvil mcp` discovers or starts the daemon (`--url`, `--no-autostart`). Live CLI runs (`run`, `replay`, `continue`, `step`) and `runvil models` also auto-start and route through `runvil serve` by default; pass `--no-daemon` or set `RUNVIL_NO_DAEMON=1` to run directly in-process instead (`--check`, `--offline`, `--no-keyring`, and unchanged replay playback always stay local). Both `runvil serve` and `runvil mcp` accept `--idle-timeout SECONDS`, `--port PORT`, `--search-rps RPS`, `--max-concurrency N` (per-run task concurrency ceiling, default 8) and `--no-keyring`. Daemon discovery uses `~/.runvil/run/daemon.json` by default.

`runvil service install` accepts `--port`, `--search-rps`, `--max-concurrency` and `--no-keyring`. Use `runvil service status`, `start`, `stop` or `uninstall`. Service commands accept `--json`. Before restarting to pick up changed MCP run credentials, outbound servers or Plugins, finish outstanding jobs and save any results you need. A restart invalidates daemon handles.

### Shutting down during development

Disable automatic MCP reconnect in your editor first. A newly launched `runvil mcp` can start another daemon even after uninstall. For clients that should connect only to an existing daemon, use `runvil mcp --no-autostart`.

Use `runvil service stop` for a graceful shutdown, or `runvil service uninstall` to also remove logon registration. The editor starts each stdio bridge. Bridges using local discovery check once a second and exit when their daemon exits or its discovery record disappears or changes. They can exit shortly after the command returns. Closing the editor's input pipe also lets the bridge finish pending replies and exit.

If processes linger, `runvil service kill` forcibly stops visible `serve` and local `mcp` processes running from this executable path, including orphans across run directories. This interrupts active jobs and leaves logon registration in place. Bridges configured with an explicit URL are excluded. The JSON result reports the number stopped in `killed`. The command takes one snapshot, so clients can launch new processes afterward.

Installation checks for active jobs before changing the service. If it finds any, wait for them to finish and retry. Installation replaces an idle daemon and waits for the configured port to answer. Port zero selects the configured default for installation and an OS-assigned port for a transient launch. On Windows, unset `RUNVIL_RUN_DIR` for installation so the scheduled task and the CLI use the same directory.

The bridge starts a daemon with a 30 minute idle timeout by default. The countdown starts after the last request or job completion, whichever comes later. An installed service stays up between jobs. New discovery records use an RFC 3339 string for `started_at`; older records may contain Unix seconds as text.
