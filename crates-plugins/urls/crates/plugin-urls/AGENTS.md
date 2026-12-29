# plugin-urls

Provides a Plugin whose Pack installs a native Lua prelude for RFC 3986 URL parsing, validation, normalization, and resolution. It refuses to expose catalog tools, perform network I/O, or keep state between calls. Every operation stays pure and synchronous inside the Pack's Lua prelude.
