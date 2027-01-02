---
summary: Connect an editor to Runvil over MCP or use the authenticated HTTP gateway to check tool calling.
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
2. Run directly: `runvil_run({"prompt":"hello.md","offline":true})`. Use an absolute path visible to the daemon if its working directory differs. To inspect the static signature (`args`, `models`, `packs`, `linked_prompts`) without Plugins or execution use `runvil_describe({"prompt":"hello.md"})`; to also validate installed Packs and sample `input` use `runvil_check({"prompt":"hello.md"})`.
3. Read the returned result. If pending, use `runvil_get_job({"job_id":"JOB_ID","wait_seconds":25})` with the actual handle. See `jobs` before submitting work you need to recover. For a recording, keep the returned `journal` and `run_id` for `inspect` and `replay`.

To inspect the example in `manual/frontmatter` for free, call `runvil_describe({"prompt":"grade.md"})`. Read `models.reviewer.required_capabilities` for the combined needs of all linked prompts, regardless of model assignments. Inspection works offline and never calls a provider. Neither MCP tools nor prompts can start the paid tool calling test. See `agent/cli` for the JSON, `agent/workspaces` for assigning models and `agent/replay` for when saved answers apply.

Clients supporting resources can also read `runvil://docs/index`, `runvil://docs/model-card`, `runvil://docs/replay` or another exact topic under `runvil://docs/`. The tools work independently of resource support.

## Compare two efforts on one model

For a prompt that declares `clerks: { multiple: true }` and calls each clerk (see `reference/tasks`), submit both settings in order. Use an array even for one clerk. An empty array overrides the workspace list when the prompt permits zero clerks.

```text
runvil_run({"prompt":"grade.md","journal":"grades.db","roles":{"clerks":[{"model":"openai/gpt-5.4","effort":"low"},{"model":"openai/gpt-5.4","effort":"high"}]}})
```

Use the returned `journal` and `run_id` once the job finishes. For example, if the run ID is 7:

```text
runvil_inspect({"journal":"grades.db","run_id":7,"rounds":true})
```

Compare each round's `attribution` by `member_index` and `effective.effort` (see `agent/cli`). Changing order, settings or scalar versus array form changes the work identified by a `retry_key`. See `jobs` for recovery.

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

## Prompt catalogs (`/mcp/<catalog>`)

Alongside the authoring server at `/mcp`, `runvil serve` can mount named prompt directories at `/mcp/<catalog>` where each published `.md` prompt appears directly as a callable MCP tool compiled from its YAML frontmatter (`name`, `title`, `description`, `args` JSON Schema, and optional MCP `annotations` hints). Callers invoke published prompts like native MCP functions without seeing `runvil_run`, `runvil_export`, or filesystem paths.

```sh
runvil serve \
  --catalog wg21=./wg21-prompts \
  --catalog mrdocs=./mrdocs-checks \
  --catalog-token wg21="$WG21_TOKEN"
```

- **Publication filtering:** Add `publish = ["entry.md", ...]` in `runvil.toml` to control which prompts are exposed and in what order. When omitted, top-level `.md` prompts whose filename does not start with `_` are published while `_`-prefixed files and subdirectory prompts stay private (entry prompts can still call them via `execute`). See `workspaces`.
- **Workspace confinement and scoped tokens:** Each `/mcp/<catalog>` runs strictly inside its locked `Workspace` grants (`[models]`, `[plugins].enable`, `[mcp].servers`, `[files]`) with no caller-supplied `workdir`. When `--catalog-token <slug>=<token>` (or `RUNVIL_CATALOG_TOKEN_<SLUG>`) is set, `/mcp/<slug>` requires an `Authorization` header with the `Bearer` scheme using that token. A catalog token authorizes only its own `/mcp/<slug>` endpoint and its entry in `GET /openapi.json`.
- **Progress and MCP Tasks:** Catalog tool calls stream `notifications/progress` when a progress token is supplied and support MCP 2026 async Tasks (`tasks/get`, `tasks/cancel`, `tasks/update`) scoped strictly to that catalog.
- **Stdio clients:** Use `runvil mcp --catalog <slug> [--token <token>]` (or `RUNVIL_CATALOG_TOKEN`) to bridge stdio to `http://127.0.0.1:<port>/mcp/<slug>` on a running `runvil serve --catalog <slug>=<dir>` daemon (catalog bridges do not auto-start a daemon; explicit `--url` bridges require `--token` rather than `RUNVIL_CATALOG_TOKEN`), or `runvil mcp --workspace <dir>` to serve a prompt directory directly over stdio in one command (routing live inference through `runvil serve` by default, or in-process with `--no-daemon` / `RUNVIL_NO_DAEMON=1`).

## Service management

`runvil serve` listens on one loopback port (`127.0.0.1:8190` by default) and serves both MCP and the local gateway API:

- `POST /mcp`, `GET /mcp`, `DELETE /mcp`: Streamable HTTP authoring MCP server.
- `POST /mcp/<catalog>`, `GET /mcp/<catalog>`, `DELETE /mcp/<catalog>`: published prompt-catalog MCP endpoints configured via repeatable `--catalog <slug>=<dir>` (and optional `--catalog-token <slug>=<token>`).
- `GET /v1/models`: standard model listing (`?provider=<id>&discover=true|false`) with Runvil capability descriptors and the global `default` selection.
- `POST /runvil/v1/infer`: lossless Runvil inference RPC returning JSON (`stream: false`) or Server-Sent Events (`stream: true`).
- `POST /runvil/v1/probe-tools`: test basic tool calling with consent to a possible charge.
- `POST /runvil/v1/search`: rate-limited Brave web search sharing one per-key pacer across concurrent gateway requests.
- `POST /runvil/v1/reload`: atomically reload stored credentials, custom endpoints, role defaults, and Host resources into the running daemon, discarding cached model catalogs and tool-calling probes.
- `POST /runvil/v1/shutdown`: graceful daemon shutdown (`X-Runvil-If-Idle: 1` returns `409 Conflict` while MCP jobs or gateway calls are active).
- `GET /openapi.json`: OpenAPI 3.1 document covering all HTTP routes, JSON Schemas, embedded authoring MCP tools (`x-runvil-mcp-tools`), and visible mounted catalogs (`x-runvil-mcp-catalogs`; public catalogs always appear, while token-protected catalogs appear only with either the daemon token or that catalog's scoped token). `runvil schema [--out PATH]` (with optional repeatable `--catalog <slug>=<dir>`) emits the same document offline.
- `GET /health`: unauthenticated liveness, build fingerprint, and active-job count probe.

To check a model's abilities, read `providers[].models[]` from `runvil_models({})` or `data[].runvil` from `GET /v1/models`. Both report the route's `kind`, `input`, `output`, `controls` and any `deprecation` notice. See `agent/cli` for how to interpret these fields. Discovery queries configured providers. Use `runvil_models({"discover":false})` for bindings alone.

`GET /v1/models` returns `Runvil-Model-Identity: selector-v1` to confirm that IDs include the full deployment selector. Without that confirmation, the client omits RunPod entries from mixed listings because a shortened name could select another deployment. Other models remain usable when you override the daemon default. A RunPod-only listing or a run that inherits an unconfirmed RunPod assignment fails. Let active jobs finish, restart the daemon with the matching CLI, then retry. See `agent/cli` for RunPod selector examples.

`/v1/models` and all `/runvil/v1/` routes require an `Authorization` header with the `Bearer` scheme. Use the daemon's `token` from `~/.runvil/run/daemon.json`. The gateway reads current credentials, custom endpoints and the stored global `default` model on each request. Prompt-specific role bindings live in workspace `runvil.toml` (`[models]`) or per-run inputs. Saving changes in `runvil auth` or `runvil models default` calls `POST /runvil/v1/reload` so subsequent MCP prompt runs, role listings and outbound MCP server settings pick up the updated store without restarting the daemon; in-flight jobs finish on the snapshot they started with.

### Test tool calling over HTTP

Replace `${env:DAEMON_TOKEN}` with the daemon token and `local/reviewer` with the full `slug` from `runvil models --json`. This example tests a model that needs thinking off to call tools. Let your HTTP client calculate the content length after substitution.

**The provider may charge for one request, even on timeout.** Each caller must send `"allow_charge":true` every time, including retries and requests for a saved result.

```http
POST /runvil/v1/probe-tools HTTP/1.1
Host: 127.0.0.1:8190
Authorization: Bearer ${env:DAEMON_TOKEN}
Content-Type: application/json
Content-Length: 63

{"model":"local/reviewer","thinking":false,"allow_charge":true}
```

On success, read `outcome` and `cached` alongside `model` and `effective_settings`. If you disconnect, the daemon can still finish. Repeating the same request with fresh consent can join the pending check, return a saved result or start another potentially billable request.

- **400:** Check the endpoint, model, settings and consent. An unknown endpoint fails locally. A provider's 404 for an unknown model also reaches you as 400.
- **403:** An empty body means the gateway rejected the Host or Origin. A JSON error with `error.facts.reason` set to `provider_rejected_key` means the provider rejected its credential. Check the provider key in that case.
- **429:** Check the rate limit or quota before retrying. Once the provider sends this status, a timeout reading its error message cannot turn it into an inconclusive result.

See `agent/cli` for local capability checks and which results block live tool calls.

### Start or update the service

`runvil mcp` discovers or starts the daemon (`--url`, `--no-autostart`). Live CLI runs (`run`, `replay`, `continue`, `step`) and `runvil models` also auto-start and route through `runvil serve` by default; pass `--no-daemon` or set `RUNVIL_NO_DAEMON=1` to run directly in-process instead (`--check`, `--offline`, `--no-keyring`, and unchanged replay playback always stay local). Both `runvil serve` and `runvil mcp` accept `--idle-timeout SECONDS`, `--port PORT`, `--search-rps RPS`, `--max-concurrency N` (per-run task concurrency ceiling, default 8) and `--no-keyring`. Daemon discovery uses `~/.runvil/run/daemon.json` by default.

By default, `runvil serve` refreshes model capabilities from the rolling `cloud-provider-models.json.gz` release every 24 hours in the background and caches the downloaded archive at `~/.runvil/cache/cloud-provider-models.json.gz` alongside `cloud-provider-models.meta.json`. Startup loads a valid newer cache file before accepting requests and falls back to the bundled snapshot when offline or when a refresh fails. Pass `--no-sheet-refresh` or set `RUNVIL_NO_SHEET_REFRESH=1` (also `true` or `yes`) to disable outbound refresh requests while still reading any existing cache file.

`runvil service install` accepts `--port`, `--search-rps`, `--max-concurrency` and `--no-keyring`. Use `runvil service status`, `start`, `stop` or `uninstall`. Installers use `runvil service prepare-upgrade --install-dir DIR --state-file PATH [--force]` and `runvil service finish-upgrade --state-file PATH` to quiesce and restore the service around binary upgrades (`prepare-upgrade` exits 3 when jobs are active and 4 when GUI apps under `DIR` are still open unless `--force` is set). Service commands accept `--json`. Before restarting to pick up changed MCP run credentials, outbound servers or Plugins, finish outstanding jobs and save any results you need. A restart invalidates daemon handles.

### Shutting down during development

Disable automatic MCP reconnect in your editor first. A newly launched `runvil mcp` can start another daemon even after uninstall. For clients that should connect only to an existing daemon, use `runvil mcp --no-autostart`.

Use `runvil service stop` for a graceful shutdown, or `runvil service uninstall` to also remove logon registration. The editor starts each stdio bridge. Bridges using local discovery check once a second and exit when their daemon exits or its discovery record disappears or changes. They can exit shortly after the command returns. Closing the editor's input pipe also lets the bridge finish pending replies and exit.

If processes linger, `runvil service kill` forcibly stops visible `serve` and local `mcp` processes running from this executable path, including orphans across run directories. This interrupts active jobs and leaves logon registration in place. Bridges configured with an explicit URL are excluded. The JSON result reports the number stopped in `killed`. The command takes one snapshot, so clients can launch new processes afterward.

Installation checks for active jobs before changing the service. If it finds any, wait for them to finish and retry. Installation replaces an idle daemon and waits for the configured port to answer. Port zero selects the configured default for installation and an OS-assigned port for a transient launch. On Windows, unset `RUNVIL_RUN_DIR` for installation so the scheduled task and the CLI use the same directory.

The bridge starts a daemon with a 30 minute idle timeout by default. The countdown starts after the last request or job completion, whichever comes later. An installed service stays up between jobs. New discovery records use an RFC 3339 string for `started_at`; older records may contain Unix seconds as text.
