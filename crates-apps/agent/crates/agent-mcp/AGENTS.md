# agent-mcp

Serves the loopback MCP daemon, background job registry, and stdio bridge. It refuses to own CLI parsing or link Plugin binaries directly. HTTP disconnects never cancel running jobs because execution stays detached on a shared runtime. All outputs and diagnostics are redacted before leaving, and credentials stay read-only over MCP.
