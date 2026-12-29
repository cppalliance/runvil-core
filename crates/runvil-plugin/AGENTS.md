# runvil-plugin

This crate defines the runtime contract for Packs and tool calls across the Host and Harness. It refuses to own a Lua VM, the Engine, an async runtime, or HTTP transport. Every Pack operation must not panic and must not block while polled, except synchronous file operations routed through the call's file handle. Only dev-dependencies may enable test support.
