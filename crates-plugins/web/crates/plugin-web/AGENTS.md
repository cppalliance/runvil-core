# plugin-web

Provides a Plugin for SSRF-guarded web fetching, downloading, and web search with shared rate limiting. It refuses to depend on Engine, Harness, or Host facades, send ambient fetch credentials, or reveal resolved IP addresses in errors. Every request runs on the Plugin's own background runtime, with DNS lookups and HTML rendering isolated on blocking threads. A nonempty startup settings object locks search configuration until unload.
