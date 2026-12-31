# Host Services

Reusable Host infrastructure lives here: model clients, provider dialects, credential storage, Plugin loading, and outbound service registries. Every crate stays independent of the Engine, Lua VM, and Harness so applications with their own execution loops can share them. Prompt semantics, UI code, and application binaries stay out.

- Runtime and serve paths never compile native dependencies or invoke build tools.
- Call `runvil_host::daemon::ensure_running` (`host-daemon`) at Host startup to discover or auto-start the shared local `runvil serve` daemon and read its loopback port and bearer token. Routing every Host app through one daemon centralizes provider credentials, rate limits, retries, and connection pools without depending on the Engine, Harness, or OS service installers.
