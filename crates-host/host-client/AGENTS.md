# `host-client`

Run HTTP model turns, discovery, quota pacing and web search against configured endpoints. Leave credential storage and execution to callers. Reuse brokers only for matching routes and complete assignments. Keep production work on caller tasks and raw credentials out of pooled quota state, logs and errors. Enforce response byte caps and terminal signals before authorizing tool calls.
