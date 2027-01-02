# agent-mcp

Serve the loopback MCP daemon, background job registry and stdio bridge. Leave signatures and inspection views to the headless Host, argument parsing to the CLI and Plugin binaries outside this crate. Describe gateway payloads from their wire formats, independently of tool input syntax. Keep jobs detached on a shared runtime across HTTP disconnects. Redact outputs and diagnostics and keep credentials read-only over MCP.
