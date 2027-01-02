---
summary: Run a prompt, choose models for its roles or authorize a separate tool calling test that may cost money.
---
## Run a prompt

Use `runvil doc quickstart` to write `hello.md`. Choose where to execute it:

- Local shell: `runvil hello.md --input Ada --offline` prints **Hello, Ada!**. `runvil run hello.md` is the explicit verb for a live run. Live CLI runs (`run`, `replay`, `continue`, `step`) and `runvil models` route through `runvil serve` by default, auto-starting an idle-timed background daemon when needed. Pass `--no-daemon` or set `RUNVIL_NO_DAEMON=1` (also `true` or `yes`) to run with an in-process direct broker instead (including when using per-shell provider environment overrides against an already-running daemon).
- Shared daemon: `runvil daemon run hello.md --input Ada --offline`.
- Editor or other MCP client: `runvil_run({"prompt":"hello.md","input":"Ada","offline":true})`. Give paths the daemon can read. For editor setup see `runvil doc mcp-server`.

To inspect a prompt's static signature (entry metadata, `args` JSON Schema, merged `models` requirements with descriptions and source locations, required Packs, and linked prompts) **without credentials, Plugin loading, or execution**, use `runvil describe hello.md`, `runvil daemon describe hello.md` or `runvil_describe({"prompt":"hello.md"})`. Pass `--workspace DIR <FILE.md>` (or `workspace` / `workspace_id` with an exact relative `.md` filename over MCP) to inspect a prompt inside a workspace; both CLI and MCP emit the same JSON object. To also verify installed Plugins and validate sample `input` **without execution**, use `runvil hello.md --check --error-format json`, `runvil daemon check hello.md` or `runvil_check({"prompt":"hello.md"})`. Every linked prompt needs `runvil: 0`. Checking is optional. `--offline` blocks live inference, Brave search and outbound MCP calls but still executes Lua, tools and file writes. `describe`, `--check`, `--offline` and unchanged replay playback stay local without starting `runvil serve`.

### Files and arguments

- Use `runvil --source "<markdown>"` for one complete inline UTF-8 document, or `runvil -` / `runvil --source -` to read it from stdin. For MCP check or run, send its text as `source` instead of `prompt`. Inline and stdin prompts get no implicit file lookup and reject `--workspace` and `--include-dir`; stdin prompts also reject `--input-file -`.
- `--input` takes a JSON object or text for the sole string parameter or `text`. Use `--input-file PATH` instead for a UTF-8 JSON object, or `--input-file -` if stdin is free. `-o, --output PATH` writes the result atomically instead of printing it.
- For standalone includes, repeat `--include-dir DIR` (alias `--prompts-dir`) to add search paths between the prompt directory and `RUNVIL_INCLUDE_DIRS`.
- `runvil --workspace DIR main.md` selects a prompt by name from a directory. Use `runvil daemon open DIR` to reuse a snapshot, then `runvil daemon run main.md --workspace-id WORKSPACE_ID --offline`. See `runvil doc workspaces` for file grants and how to refresh after edits.
- `--workdir DIR` separately mounts project files at `/` for tools instead of using memory. Lua `store` stays separate. Repeat disk grants when replaying.
- For daemon commands and MCP calls, `workdir` also anchors relative standalone prompt, journal, output, trace, store dump and include paths. For example, `runvil daemon run hello.md --workdir project` reads `project/hello.md`. A workspace prompt stays a name inside its workspace. Checking resolves paths without giving tools disk access.

### Find a command or topic

`runvil` with no arguments prints a live, read-only connection and setup guide showing whether `runvil serve` is running and how to connect over MCP or HTTP. `runvil doc` lists the installed topics. `runvil --help-model` adds a worked prompt. Combine topics with `runvil doc manual reference/models`. Request a Pack (`std` or `runvil/std`), one tool (`std/read`), an option (`until_before`) or a task (`debug`). Use `all` for the manual.

`runvil doc replay`, `runvil_doc({"topics":["runvil_replay"]})` and `runvil://docs/replay` show the same examples and daemon arguments on matching builds. `runvil daemon doc replay` queries the connected daemon. If a Pack owns a keyword, add `agent/` as in `agent/replay`. For local flags use `runvil help replay`. Check the local version and build time with `runvil --version` or `-V`.

## Non-interactive coding turns (`runvil exec`)

Use `runvil exec [OPTIONS] [PROMPT | -]` for freehand multi-step coding tasks and `runvil exec resume [--last | <THREAD_ID>] [PROMPT]` to continue a previous Runvil Assistant thread. `runvil exec` resolves `rv-assistant` (`RUNVIL_ASSISTANT_BIN`, then a direct sibling beside `runvil`, then the platform Suite install layout, then `PATH`) and forwards all trailing arguments (including `-h`, `--help`, `-C`/`--cd`, `-m`/`--model`, `--json`, `-o`/`--output-last-message`, and `-` for stdin) along with `stdin`, `stdout`, `stderr`, Ctrl+C, and the exact exit code to `rv-assistant exec`.

In default mode, `stdout` receives only the final assistant message and `stderr` receives progress and diagnostics. With `--json`, `stdout` emits one JSONL event per line.

## Background jobs

For longer work use `runvil daemon run hello.md --offline --wait-seconds 0` and keep the returned handle. `runvil daemon get-job JOB_ID --wait-seconds 25` waits up to 25 seconds. `runvil daemon cancel JOB_ID` requests cancellation. Check again to confirm the outcome. `--wait-seconds` limits the wait, `--timeout-seconds` limits execution. Local `--timeout SECONDS` requests cancellation; cleanup can take longer.

For lost replies generate and save a private random UUID **before** submission, pass it as `--retry-key KEY`, then recover with `runvil daemon get-job --retry-key KEY` or `runvil_get_job({"retry_key":"KEY"})`. A match confirms admission. A miss after eviction or restart leaves the outcome unknown. Check recordings and side effects before repeating work. See `runvil doc jobs`.

## Record, inspect and replay

Use the returned IDs and paths. The daemon requires an explicit journal for `runs`, `inspect`, `replay` and `export`. Local commands default to `RUNVIL_JOURNAL`, then `.runvil/journal.db` when recording is required. An ordinary run records only when configured or requested. A `:memory:` journal lasts one execution.

Runvil checks the journal's identity and format even for inspection. It leaves incompatible files unchanged. Use the Runvil build that wrote the file to inspect it, or choose a new journal path to start fresh.

```sh
runvil hello.md --input Ada --offline --journal runs.db --stop-after Prepare
runvil runs --journal runs.db
runvil inspect 1 --journal runs.db --manifest --rounds --tail 3 --json
runvil inspect 1 --journal runs.db --source hello.md
runvil inspect 1 --journal runs.db --details --from-seq 0 --limit 5
# Edit Greet in hello.md before this command:
runvil replay 1 --journal runs.db --prompt hello.md --until-after Prepare --offline
```

Use `run.paused_at_seq` as `--at N` to exclude cleanup. At 16 you see records 0 through 15. For failures, use `facts.run_id` and `facts.journal` from JSON diagnostics. `run.result` precedes any output write failure.

Replay forks a child in a writable journal. Omit `--prompt` to reuse archived sources and input. Supply a file path even for in-place edits; `replay`, `continue` and `step` reject `--source` and `-`. Lua restarts and checks the recorded prefix. Mismatches stop replay. The default cutoff is the parent's clean pause or end. `--until-record 0` repeats **all** work, including writes.

With `--until-record 16`, replay checks the cutoff and loads details only for records 0 through 15 if the cutoff is safe. The child shares those records and earlier stops. Inspection and usage include that history. The first new record is 16.

Runvil rechecks the parent before creating a child. Even a stop or a change of status can invalidate the selection without adding a record. If the parent changed, inspect it again before retrying. See `agent/replay` for interrupted runs and safe cutoffs.

Local shortcuts `runvil continue 1`, `runvil step 1` and `runvil step 1 --effect` continue, step a section or step an effect. Repeat custom journal paths and follow each child ID. See `runvil doc replay` for named stops and task filters.

Use `run`, `replay` or `continue` for `--stop-before`, `--stop-after`, `--step`, `--step-section` and `--step-effect`. The `step` command takes `--effect` to switch from section to effect stepping and accepts `--task` to select a task.

Replay requires a complete setup and prefix. Resupply trusted Plugins for setup and preludes. Recorded replies restore memory filesystem writes. Replay uses saved tool answers without executing the tools again. Only tools marked `observe-replay` notify their Pack of the saved outcome. After the cutoff, any Pack can handle new calls and renders under the current permissions.

If `reviewer` used A yesterday and uses B today, replay returns A's saved replies. Unchanged playback of a finished run uses saved answers alone; `--offline` skips model routing, uses saved model answers, and still runs local tools and writes after the cutoff. Live continuations resolve current model routing up front before replay starts; if model routing fails, replay can still publish its verified prefix and run local tools or writes before failing at the first live render or model request. New calls can send earlier messages and tool results to B. See `agent/replay` for safe cutoffs after a refusal, `reference/models` for local catalog queries and `manual/errors` for error handling.

## Choose a model for each role

Add this `models` section to the YAML header of `grade.md`. See `manual/frontmatter` for the complete header. Each role starts with text replies and tool calls. `vision` adds image input and `images` adds image output. `no-tools` makes tools optional. `no-text` makes both text and tools optional.

```yaml
models:
  reviewer: { requires: [vision] }
  artist: { requires: [images, no-text] }
  summarizer: { requires: [no-tools] }
```

Inspect the prompt for free. This command works offline and reads the linked files without running Lua or contacting a provider:

```sh
runvil describe grade.md
```

For this example from `manual/frontmatter`, the relevant fields are:

```json
{
  "models": {
    "reviewer": { "required_capabilities": ["text", "tools", "vision"] },
    "artist": { "required_capabilities": ["images"] },
    "summarizer": { "required_capabilities": ["text"] }
  }
}
```

Read `required_capabilities` as the combined needs of every linked prompt. An empty list makes all four abilities optional. The words `text` and `tools` appear only in the result, never in `requires`.

Use `runvil models` to list models from configured providers. Choose one that can call tools **while reading images**. The role name `reviewer` comes from the prompt. The model ID `local/reviewer` is an example from a model list. The names can differ.

If `runvil.toml` assigns the other roles, start a live run from the workspace directory with `runvil --workspace . grade.md --role reviewer=local/reviewer`. Substitute the model ID you chose after the equals sign. See `agent/workspaces` for saved assignments.

Runvil checks the catalog before Lua starts. A known mismatch stops the run. An unknown capability alone lets it proceed. Neither discovery nor a run starts a tool calling test.

### Assign one model or a list

A scalar (`multiple: false`) takes one `--role <ROLE=MODEL>` or `--role <ROLE=JSON>`. A list (`multiple: true`) reports the merged `min` and, when bounded, `max`. `default` always takes a single binding.

One binding is an `endpoint/model` or a JSON object with `model` and optional `effort`, `thinking`, `thinking_budget`, `temperature` and `max_tokens`. For example, `--role 'reviewer={"model":"gemini/gemini-helium","effort":"high","max_tokens":8192}'`. In `openrouter/google/model`, `openrouter` selects the endpoint and `google/model` names the model. Roles can mix providers and share pacing per host and key.

For a list, repeat the flag in assignment order or supply one JSON array. Choose one form per role. The same syntax works with `runvil daemon run` and on replay. Each override replaces that entire workspace role, including its settings.

```sh
runvil grade.md --role clerks=openai/gpt-5.4 --role 'clerks={"model":"openai/gpt-5.4","effort":"high"}'
runvil grade.md --role 'clerks=["openai/gpt-5.4",{"model":"openai/gpt-5.4","effort":"high"}]'
```

For exactly one clerk, pass `--role 'clerks=["openai/gpt-5.4"]'`. A single bare slug assigns a scalar. To clear the workspace list when `min` is 0, pass `--role 'clerks=[]'`. Unknown request roles and invalid member settings fail before the first section runs. For `clerks[2].effort`, check the second member's effort against its model's supported levels.

For a fresh live run, supply `--model`, set `RUNVIL_MODEL`, or bind roles on the command line or in `runvil.toml` (`[models]`); machine-wide credential storage holds only the global `default` model. An explicit `--role default=...` replaces `--model` entirely, so the overridden selector need not resolve. `--model` takes precedence over workspace and Host defaults. Prompts that never call a model (or that pick handles from `models.available()`) can start with zero roles bound; an implicit model call with no selection fails at that call with `model_required` (exit 1). Pass `--offline` whenever a run must block all model calls, web search, and outbound MCP servers.

With the stock RunPod root, `runpod/a/team/m` selects deployment `a` and sends `team/m` to the provider. The Agent keeps the full `runpod/a/team/m` selector for inspection and replay, whether you run directly or through the gateway. With a configured RunPod API root, everything after `runpod/` is the upstream model name.

For an OpenAI-compatible server, register the API root with `runvil auth add-endpoint local --url http://127.0.0.1:8080/v1 --dialect openai` and select `--model local/my-model`. Native Anthropic and Gemini endpoints use their own dialects.

Use `runvil models --provider openai` to list both OpenAI selectors. Choose `--model openai/gpt-5.4-mini` for Chat Completions or `--model openai-responses/gpt-5.4-mini` for Responses. Both use the same credential and API root override. A listing identifies available models. Check that the selected model and server support the requested protocol.

For a custom Responses service, register its API root with `--dialect openai-responses`. Choose a separate endpoint ID and supply that service's own credential. Runvil sends the selected conversation each round with provider storage disabled. Private Responses history stays bound to the original endpoint ID and API root.

Loopback requests can omit keys. Set `UNSLOTH_BASE_URL` to the API root (e.g. `http://127.0.0.1:9999/v1`) for another port or keyless discovery.

Built-in direct provider prefixes (from `providers.toml` in Core's `host-keys`):

| Prefix | Env Var |
|---|---|
| `anthropic/<model>` | `ANTHROPIC_API_KEY` |
| `openai/<model>` | `OPENAI_API_KEY` |
| `openai-responses/<model>` | `OPENAI_API_KEY` |
| `gemini/<model>` (alias `google/<model>`) | `GEMINI_API_KEY` |
| `openrouter/<model>` | `OPENROUTER_API_KEY` |
| `xai/<model>` | `XAI_API_KEY` |
| `deepseek/<model>` | `DEEPSEEK_API_KEY` |
| `groq/<model>` | `GROQ_API_KEY` |
| `mistral/<model>` | `MISTRAL_API_KEY` |
| `cohere/<model>` | `COHERE_API_KEY` |
| `qwen/<model>` | `DASHSCOPE_API_KEY` |
| `moonshot/<model>` | `MOONSHOT_API_KEY` |
| `minimax/<model>` | `MINIMAX_API_KEY` |
| `nvidia/<model>` | `NVIDIA_API_KEY` |
| `stepfun/<model>` | `STEPFUN_API_KEY` |
| `unsloth/<model>` (aliases `unsloth-studio/`, `unsloth-desktop/`) | `UNSLOTH_STUDIO_AUTH_TOKEN` (`http://127.0.0.1:8888/v1` default) |
| `runpod/<endpoint_id>/<model>` (or `runpod/<model>` with saved Base URL) | `RUNPOD_API_KEY` |
| `<custom-id>/<model>` | `RUNVIL_CUSTOM_<ID>_API_KEY` |

`runvil models [--provider <ID>] [--no-daemon] [--json]` lists models through `runvil serve` by default. Only discovery accepts `--provider`. `runvil models default --json` and `runvil models --json default` both inspect the stored global `default` model. Use `runvil models default openai/gpt-5.4-mini` to save it, or `runvil models default --clear` to remove it. Prompt-specific role bindings live in workspace `runvil.toml` (`[models]`) or per-run `--role` flags.

`runvil models --json` returns an array of providers. Read `.[].models[]` and choose `kind: "chat"` for chat requests. Check `input.image` for reading images, `output.image` for producing them and `output.text` for text replies. If you need tools while reading images, check `controls.tools_with_image_input` on the specific route. False rules out the combination even if each works alone. A missing or null value means unknown.

The chat client refuses entries with `deprecation.status` set to `retired` or `rerouted` before sending the request. A date, a replacement, `deprecated` or `legacy` alone does not block a model. Choose a different model explicitly and retry. `deprecation.replacement` is a suggestion, not an automatic switch.

### Test basic tool calling

Run `runvil models --json` and copy the full `slug` from `.[].models[]`, for example `local/reviewer`. The `model_id` field alone omits the endpoint. If tools require thinking off, set `thinking` to `false` and omit `effort`. Low effort normally turns thinking on. See `reference/models` for the same choice in Lua.

**The provider may charge for one request, even if it times out.** Choose **one** command. Each requires fresh consent with `--allow-charge`, even for a saved result.

```sh
# Test default settings through the daemon
runvil models probe-tools local/reviewer --allow-charge
# Test with thinking off
runvil models probe-tools '{"model":"local/reviewer","thinking":false}' --allow-charge
# Test low effort through the daemon
runvil models probe-tools '{"model":"local/reviewer","effort":"low"}' --allow-charge
# Test default settings directly
runvil models --no-daemon probe-tools local/reviewer --allow-charge
```

Runvil asks one model to call `ping` once. It never runs the tool, follows redirects or retries automatically. Add `--json` to read `model`, `effective_settings` and `outcome`:

- `supported`: The finished reply requested exactly one call to `ping` with `{}`. This tests basic tool calling only. It cannot confirm tool use with images or override a catalog restriction.
- `unsupported`: The provider explicitly rejected tools for these settings.
- `inconclusive`: The provider timed out, the reply was incomplete or the model returned only text, a wrong call or extra calls.

The check uses locally known model settings. A custom endpoint may advertise a setting during discovery that Runvil cannot verify locally. In that case `unknown_capability` stops the check before sending a model request. Choose a model with known support if you need that setting. Testing the defaults answers a different question.

Authentication failures, rate limits and other request errors are separate from these outcomes. Correct the cause before retrying.

The daemon saves `supported` and `unsupported` until reload or exit. A match requires the same deployment, endpoint, provider API, credentials, model capabilities and effective settings. A display name alone does not affect matching, but saving settings through `runvil auth` reloads the daemon. A saved rejection blocks live requests that offer tools or continue a tool exchange, even if the catalog says tools work. Each direct command forgets its result on exit.

Two identical checks in progress on the same daemon share one provider request. Both callers see `cached: false`. A repeat that finds a saved result returns `cached: true` and sends nothing.

The **provider check** has 120 seconds in total, including time waiting for quota, sending the request and reading the reply. If time runs out, everyone waiting gets `inconclusive` and `cached: false` unless the provider already rejected the request. A rejection such as a rate limit stays an error even if the error message never arrives.

If **your client** times out or disconnects, the daemon can still finish and save the result. A retry with fresh consent joins the pending check, reuses a saved result or starts one new request. Only a new request can cost more. See `agent/mcp-server` for the HTTP request.

### Reasoning and token limits

Check `runvil doc reference/models` for your binary. With a declared `reviewer` role, `models.use("reviewer", {max_tokens = 8192})` switches models and caps generation. Support for `effort` and `thinking_budget` depends on the selected deployment's profile.

```lua
local review = models.get("reviewer", {effort = "highest", max_tokens = 8192})
return models.infer(review, prose)
```

`get` leaves the current model unchanged; `use` switches it. Choose an exact `effort_levels` entry or `lowest`/`highest`. `review.effort` reports the resolved level, for example `high` for `highest` on Carbon. `default_effort` describes the active level when enabled, even if the model defaults to off.

For numeric routes, replace `effort` with a positive `thinking_budget` within `budget_range.min` and `.max` (inclusive). This requests reasoning tokens, not a fixed spend. Combine controls only where both work independently. `thinking = false` requires actual off. Role requirements still apply. Unknown capabilities can allow plain calls but block explicit controls.

`max_tokens` caps each generation, including reasoning where counted. Check `max_output` separately from `context`. With `context_kind = "shared"`, input plus reserved output must fit the window; `independent` limits apply separately. A local server can load a smaller window than the model supports. Discovery alone proves neither limits nor controls.

## Credentials & OS Keyring (`login`, `auth`)

Keys, custom endpoints, and the global `default` model use the OS keyring or encrypted fallback `~/.runvil/credentials.vault.toml`.

Edit settings in one Agent process at a time. Prompts can run concurrently using their startup settings. In the console, click Save, then Done. Done waits for pending saves before returning to the terminal or retrying setup. If a save fails, correct it and retry. The next CLI launch and gateway request read the saved settings immediately. Restart a running daemon to pick up changes for `/mcp` prompt runs, installed Plugins, and outbound MCP servers.

When changing a server and key together, supply both in one save. Agent validates both before writing. For model and search servers it removes the previous stored key before publishing a changed address. If storage fails, check the saved address and key status before retrying. If the address was saved but the replacement key failed, retry just the key. The console verifies a new key after saving it, so a failed verification can mean the saved key needs correction.

| Command | Meaning |
|---|---|
| `login [PROVIDER] [--no-open]` | Local credentials console or OpenRouter OAuth. |
| `auth [ui] [--focus PROVIDER] [--no-open]` | Local browser console. |
| `auth status [--json]` | Backend, source and masked hints. |
| `auth set PROVIDER [--url URL] [--stdin] [--verify]` | Masked input or stdin. Verification tests the supplied or effective URL before saving changes. |
| `auth add-endpoint ID --url URL [--name TITLE] [--dialect openai\|openai-responses\|anthropic\|gemini] [--stdin]` | Configure `--model ID/MODEL`. |
| `auth remove PROVIDER` | Remove key and any custom endpoint. |
| `auth test [PROVIDER] [--json]` | Probe model, search or Hub credentials. |
| `auth login openrouter [--no-open]` | Save an OAuth PKCE key. Ctrl+C exits `4`. |

For `auth`, `models` and `service`, put `--error-format json` before or after the subcommand. Put console options `--focus` and `--no-open` after `auth ui` or use them with `auth` alone.

`runvil auth test` writes verification rows to stdout, as a JSON array with `--json`. If any probe reports invalid credentials or an unreachable provider, the command keeps the rows on stdout, writes `provider.auth_failed` to stderr and exits with code 3. Use `--error-format json` for a separate JSON diagnostic.

### Hugging Face Hub

Use `runvil auth --focus hf` to open Hugging Face Hub under **Search & Downloads**. Public assets can be downloaded anonymously. Save an optional read token with `runvil auth set hf` or use `HF_TOKEN`. The Hub supplies assets and does not appear in model discovery.

To use a mirror, pass its HTTPS root with `--url` or set `HF_ENDPOINT`. Without `--url`, `auth set hf` saves the current Hub root, including any `HF_ENDPOINT` override, alongside the token. To configure a mirror and token entirely through the environment, set both variables. Changing only the URL leaves a saved token inactive at the new destination. You can still remove it or re-enter it for that Hub. `runvil auth test hf` checks `/api/whoami-v2` at the configured Hub.

## Run-local retrieval

Declare `uses: [rag]`. Use `runvil doc rag` for examples and `runvil doc rag/query` for filters and result fields. Index names are shared across sections and concurrent tasks in a single run. Replaying a query returns its saved answer. In a fork, the linked Pack observes completed mutations and the first live search waits for reconstruction. Clearing an index leaves document text and search results in the journal.

The default hybrid mode uses CPU inference. Agent looks for ONNX Runtime in `runvil-runtime/` beside its executable and stores verified BGE-small-en-v1.5 data under `~/.runvil/embeddings`. Set `RUNVIL_EMBEDDINGS_DIR` to an absolute cache path and `RUNVIL_ONNX_RUNTIME` to an absolute trusted library path to override these locations. Windows x64, Linux x64 and Apple silicon archives include the library. Other targets require a compatible library or lexical mode.

Starting a daemon or a fresh online run starts background verification and, if needed, a resumable download of the model and tokenizer (about 35 MB). Semantic and hybrid searches wait for size and SHA-256 verification. Lexical search can proceed immediately. `--offline` requires a preinstalled cache for live semantic work. Check, help and recorded playback never initiate a download. See [runtime setup](https://github.com/cppalliance/runvil-plugin-rag/blob/master/NATIVE.md) for preinstallation. Use `rag.create("sources", {method="lexical"})` to work without either asset.

## Plugins, Web Search and MCP

Install only trusted native Plugins. Every loaded Plugin can read the complete startup credentials. Configure trusted locations at launch. A prompt directory cannot supply libraries. The daemon controls Plugin paths and keyring policy.

When a daemon replays a compatible recording it uses its installed Plugins and records that policy in the child manifest. A fresh local replay can narrow discovery using the recorded restrictions. To list role bindings without querying providers, use `runvil_models({"discover":false})`. Disabling the keyring still permits discovery through environment settings.

- Repeat `--plugins-dir DIR` for search directories. `--plugin PATH` gives an explicit allowlist replacing defaults and built-ins. Use `--no-user-plugins`, `--no-system-plugins` or `--no-default-plugins` to disable scanning. `--no-keyring` uses flags and environment for credentials and runs in-process without starting or using the shared daemon.
- Direct Web searches share pacing per Brave key, including retries. `--search-rps RPS` overrides `RUNVIL_SEARCH_RPS` (default 1, positive finite). Changing root or rate preserves pending waits. Keys resolve from `--brave-key KEY`, `BRAVE_API_KEY`, then saved credentials. The current rate also applies to live searches during replay. Saving credentials, URLs, custom endpoints, MCP servers or the global default model through `runvil auth` or `runvil models default` automatically reloads a running daemon.
- **Connect an editor or local client to Runvil**: `runvil mcp` bridges stdio to the loopback daemon; pass `--catalog <slug>` (with optional `--token <token>` or `RUNVIL_CATALOG_TOKEN`) to bridge to a mounted `/mcp/<slug>` prompt catalog, or `--workspace <dir>` to serve a prompt directory directly over stdio as native MCP tools. `runvil serve` runs the daemon in the foreground, serving `/mcp`, any configured `/mcp/<catalog>` endpoints (`--catalog <slug>=<dir>` and optional `--catalog-token <slug>=<token>`), `/v1/models`, `/runvil/v1/infer`, `/runvil/v1/probe-tools`, `/runvil/v1/search`, `/runvil/v1/reload`, `/runvil/v1/shutdown`, `/openapi.json`, and `/health` on one loopback port (`127.0.0.1:8190` by default). `runvil serve` also accepts `--no-sheet-refresh` (or `RUNVIL_NO_SHEET_REFRESH=1`) to skip background model-sheet updates from GitHub Releases. `runvil service install` installs a login service. All three accept `--max-concurrency N` to set the per-run task concurrency ceiling (default 8). Request `mcp-server` for client configuration, prompt catalogs, gateway routes, bearer-token authentication, and service management.
- **Export HTTP and MCP schemas**: `runvil schema [--out PATH]` (also `-o` / `--output`, plus repeatable `--catalog <slug>=<dir>`) emits the OpenAPI 3.1, MCP tool, and prompt-catalog schema document offline without starting a daemon; `runvil serve` exposes the same document at `GET /openapi.json`.
- **Call servers from Lua**: use `runvil auth` > **MCP Servers** > **Execution limits** for timeouts, concurrency, queue capacity and result size. Or set `RUNVIL_MCP_CONFIG` to a JSON file. Request `mcp-client` for defaults, configuration and private `RUNVIL_MCP_TASK_DIR` storage for `mcp/start_task` and `mcp/resume_task`. Request `mcp` for the Lua API.

## Inspect or export a recording

Use `runvil doc inspect` for all selectors. Combine them, for example `runvil_inspect({"journal":"runs.db","run_id":1,"manifest":true,"rounds":true,"tail":3})`. For a live or retained job, use `get-job` instead.

- `--manifest` shows saved setup, workspace permissions and prepared Plugins. `--sources` previews prompts; `--source NAME` selects from `source_index`.
- `--rounds --json` shows the original request. For a dispatched call with an answer in view, `attribution` identifies the actual attempt, even if a fork routed it elsewhere. Check `slug` (server/model), `provider`, `requested_model`, optional `reported_model` from the service and `status` (answered, failed or dropped). Role calls include `role`; list members also include their original one-based `member_index`. Compare `effective` (dispatch settings, omitted when empty) and `display_name` (model label with available context and reasoning badges) to distinguish calls to the same deployment.
- `--rounds --json` shows tools and `request.binding`. `--details --json` pairs payloads with typed details. Model answers contain the ordered output the prompt received, including tool calls and the data needed to continue the conversation. Live previews and network debugging copies stay outside the journal. In recordings with reasoning controls, `payload.Chat` stores Lua-requested `effort` and `thinking_budget` alongside resolved `effective` settings. Compare `detail.Chat.binding.binding_options` (caller binding defaults) and `detail.Chat.binding.requested_options` (Lua overrides) with resolved `options` and the role constraint `required_thinking`.
- For either view use `--from-seq N` (inclusive) and `--limit N` or `--tail N` (default 50, maximum 200). `--max-bytes N` bounds previews per field or payload (default 32768).
- `--usage`, `--top N`, `--diff RUN_ID`: section totals, costly calls and same-journal comparisons. `--events`, `--effects`: events and compact requests/answers. Filter with `--task ID` or `--at N` (exclusive).
- `--store`, `--vfs` show known files at finish or pause. Use `read_store` or `read_vfs` for one file instead. `--at` rebuilds confirmed changes. Appending to unknown content can populate `manifest.vfs_unavailable`.

`runvil daemon export 1 snapshot --journal runs.db` or `runvil_export({"journal":"runs.db","run_id":1,"directory":"snapshot"})` writes **unredacted** files under `store/<chain>/` and `vfs/`. Local `--dump-store DIR` is a shortcut, including on `inspect`. A failure can leave partial output. Check the destination before retrying. Protect journals, side files and exports. Sources, messages, tools and debug data can expose secrets beyond display redaction.

Use `--trace PATH` to write redacted JSONL while running. Locally `--trace` or `--trace -` streams to stderr. `model_origin` shows only the scheme, host and port of the first model route.

### Close and copy a journal

Let cancellation finish. After interruption keep the database, `-wal` and `-shm` together. Inspect before recording again: a fresh run marks a sole interrupted run failed, even if a newer child finished. With several unfinished runs Agent reports their IDs and refuses automatic cleanup. Choose another journal to start fresh.

`journal checkpoint pending` or `facts.checkpoint_pending` means committed data may still be in the WAL. End old reads, then retry `Journal::checkpoint` or `PRAGMA main.wal_checkpoint(TRUNCATE)` on the original. Copy the main file alone only after success (`0, 0, 0`) with writers idle. For live journals use SQLite's backup API. Verify with `runs` and `inspect`.

## Environment Variables & Exit Codes

- `RUNVIL_MODEL`, `BRAVE_API_KEY`, `RUNVIL_SEARCH_RPS`, `BRAVE_SEARCH_BASE_URL`, `<PROVIDER>_BASE_URL`, `RUNVIL_CREDENTIALS_DIR`, `RUNVIL_JOURNAL`, `RUNVIL_INCLUDE_DIRS`, `RUNVIL_SERVE_PORT`, `RUNVIL_RUN_DIR`, `RUNVIL_NO_DAEMON`, `RUNVIL_CATALOG_TOKEN`, `RUNVIL_ASSISTANT_BIN`.
- `--error-format json` gives structured diagnostics on stderr; the default is text. With `runvil daemon` and `--json`, a structured reply goes to stdout even when it describes a failure.
- Exit codes: 0 success or pause, 1 runtime or local daemon transport error, 2 usage, parse or check failure (including an unknown provider ID), 3 provider auth, configuration or transport failure, 4 timeout or cancellation, 5 Plugin load failure. A successful submission can still be pending. Follow its job handle.
