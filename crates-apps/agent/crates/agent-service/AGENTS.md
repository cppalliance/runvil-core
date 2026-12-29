# agent-service

Handles loopback daemon discovery, health probing, auto-start coordination, and OS user-service lifecycle. It refuses to depend on other workspace crates, HTTP client libraries, or TLS stacks. Probes speak raw HTTP over localhost TCP only. Auto-start reuses busy or newer daemons, and service installation refuses to replace them.
