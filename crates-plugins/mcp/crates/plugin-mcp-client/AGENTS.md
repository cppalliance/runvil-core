# plugin-mcp-client

Provides an application-scoped MCP client Plugin managing remote connections, Host permission enforcement, and frozen per-run tool catalogs. It refuses to leak connections across Host ownership boundaries or run without clean shutdown on unload. The Plugin starts its background runtime lazily and joins its reaper thread when dropped. Production code denies `unwrap` and `expect` calls.
