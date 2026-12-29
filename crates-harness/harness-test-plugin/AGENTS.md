# harness-test-plugin

Provides a dynamic library fixture Plugin that exercises the C contract end to end. It has no runtime dependencies and refuses to import any Runvil crate, keeping private ABI mirrors instead. The entry point never unwinds and checks exact contract version and handle ownership on every call. Each call's state is freed exactly once, and any background waking thread joins before unload.
