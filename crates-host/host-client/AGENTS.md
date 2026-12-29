# `host-client`

Runs HTTP model turns, model discovery, pooled quota pacing, and web search requests against configured endpoints. Refuses to own credential storage, Engine state, or Harness orchestration. Non-test code spawns no background tasks and keeps raw credentials out of pooled quota state, logs, and errors. Each decoder enforces its response byte cap and terminal signal before authorizing any tool call.
