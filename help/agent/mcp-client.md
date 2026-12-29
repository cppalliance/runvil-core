---
summary: Call tools on an external MCP server from a prompt.
---
# Call another MCP server from a prompt

Declare `uses: [mcp]` in your prompt. Request `mcp` for the Lua API and examples. An offline run blocks outbound MCP calls. If your editor needs to call Runvil instead, request `mcp-server`.

## Choose servers

Open `runvil auth` and use **MCP Servers** to add or enable servers. **MCP Registry** lets you search and prefill a definition. Agent reads enabled entries from the credential store at startup. Restart a running daemon after changes, once jobs finish. Workspaces in one application share connections and server state. A workspace can restrict the selection with `[mcp].servers` in `runvil.toml`. If it names a disabled server, re-enable it or remove that name before opening the workspace.

To use a JSON file instead of stored entries, set `RUNVIL_MCP_CONFIG` to its path. This works even with `--no-keyring`. To keep using `~/.runvil/mcp.json`, set the variable explicitly.

```json
{"mcpServers":{"notes":{"command":"notes-server","args":["--stdio"]},"issues":{"url":"https://example.org/mcp","headers":{"Authorization":"Bearer ${env:ISSUES_TOKEN}"}}}}
```

Use a direct executable, literal arguments, an optional fixed `cwd` and explicit `env` entries. The process receives only the configured environment. Avoid shell command lines.

## Execution limits

In **MCP Servers**, expand **Execution limits** on an HTTP or stdio server. Set startup and call timeouts in seconds, maximum concurrent calls, queue capacity and maximum result size in bytes. Leave a field blank for its default. A queue requires a concurrent call limit. With that limit set, a blank or zero queue rejects excess calls before sending them. A result size limit applies after dispatch, so a failed call may already have changed remote state. Save the server, then start a new CLI process or restart the daemon. **Reset to defaults** takes effect after saving.

When pasting a server definition, put `startupTimeout`, `callTimeout`, `maxConcurrentCalls`, `queueCapacity` and `maxResultBytes` alongside `url` or `command`. Pasting a definition without these fields keeps the server's existing limits. Supplying any of them replaces the set of overrides. For example, `{"notes":{"url":"https://example.org/mcp","maxConcurrentCalls":2,"queueCapacity":0}}` lets two operations run at once and rejects a third while both are active.

## Resume a remote job from Lua

To pick up a pending outbound MCP job in another run, set `RUNVIL_MCP_TASK_DIR` to a dedicated absolute path before launching Agent. Choose a private directory outside all mounted workdirs and workspace directories, with a trusted parent. Agent can create the last directory. Use mode 0700 on Unix or private inherited permissions on Windows. The directory contains both the encryption key and encrypted receipts. Use a separate directory and Agent process for each trusted user. Clients sharing a daemon share its authority. This opt-in also works with file configuration and the keyring disabled.

Use the Lua helper `mcp/start_task` once. It returns an immediate answer or a local `reference`. Pass that reference to `mcp/resume_task` in a fresh run in the same workspace or standalone mode. A polling timeout lets you resume again. A terminal reply consumes the reference. Recovery checks the current selection, endpoint, credentials and tool schema. It resumes the remote job, not the interrupted Lua run. If submission ended before you received a reference, check remote state before starting another job. See `runvil doc mcp` for examples and expiry. For Runvil's own daemon jobs request `jobs`.
