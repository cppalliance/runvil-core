# Runvil Agent

Compose the CLI and daemon Host for running, checking, recording, replaying and debugging prompts. Choose between request, workspace and machine settings here. Replace the whole assignment when a higher layer wins. Leave declared role fallbacks to Contracts.

- Keep credential persistence, keyring and vault formats, and config codecs in Core.
- Keep argument parsing restricted to the CLI binary crate, Plugins quarantined inside the headless execution crate, and MCP routing free of direct Plugin dependencies.
- Keep protocol negotiation, framing, and wire types in the MCP library; own routing, limits, cancellation, recording, and replay here.
- Keep startup credential snapshots distinct from credentials resolved for a workspace request. Restart the daemon to refresh startup keys or rates.
- Reserve multithreaded runtime startup for server mode so long jobs never block control requests. Describe gateway payloads separately from tool inputs.
- Keep credentials and private API paths out of diagnostics, traces, and journal metadata; record only model origin in traces.
- Replay uses recorded decisions and answers. Supply current routes for live work, including unanswered requests at the cutoff. Let the shared resolver distinguish scalar reassignment from pinned list members.
- Keep inspection consistent across local and daemon calls. Derive dispatch facts from the paired answer within the selected history.
