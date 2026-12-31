# agent-service

Layers OS user-service registration and local process-kill helpers on top of loopback daemon discovery and auto-start. It refuses to depend on other agent workspace crates, HTTP client libraries, or TLS stacks. Service installation refuses to replace daemons with active jobs or a newer version.
