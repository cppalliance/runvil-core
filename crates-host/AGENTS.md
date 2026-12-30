# Host Services

Reusable Host infrastructure lives here: model clients, provider dialects, credential storage, Plugin loading, and outbound service registries. Every crate stays independent of the Engine, Lua VM, and Harness so applications with their own execution loops can share them. Prompt semantics, UI code, and application binaries stay out.

- Runtime and serve paths never compile native dependencies or invoke build tools.
