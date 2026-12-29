# `host-mcp-registry`

Provides a read-only HTTP client for searching the official MCP Registry and decoding bounded catalog listings. Refuses to send credentials or local settings, follow redirects, or depend on any other workspace crate. Malformed, inactive, and non-latest rows are skipped rather than failing the whole page. Returned metadata is untrusted text for display and draft prefill only.
