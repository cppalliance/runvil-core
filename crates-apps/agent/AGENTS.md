# Runvil Agent

Standalone CLI and daemon Host for running, checking, recording, replaying, and debugging prompts.

- Keep credential persistence, keyring and vault formats, and config codecs in Core.
- Keep argument parsing restricted to the CLI binary crate, Plugins quarantined inside the headless execution crate, and MCP routing free of direct Plugin dependencies.
- Keep protocol negotiation, framing, and wire types in the MCP library; own routing, limits, cancellation, recording, and replay here.
- Resolve credentials once at startup; restart the daemon to pick up key or rate changes.
- Keep credentials and private API paths out of diagnostics, traces, and journal metadata; record only model origin in traces.
- Replay uses recorded decisions and answers; resolve any new calls from current settings, including unanswered requests at a cutoff.
