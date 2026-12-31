# `host-daemon`

Handles loopback daemon discovery, lockfile coordination, raw HTTP health and shutdown probing, binary resolution, and detached auto-start. Refuses to depend on workspace crates, HTTP client libraries, TLS stacks, or OS service managers. Probes speak raw HTTP/1.1 over `127.0.0.1` only. Auto-start reuses daemons with active jobs or a newer semantic version.
