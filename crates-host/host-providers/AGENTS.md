# `host-providers`

Translates model turns, streaming replies, and Server-Sent Events between shared requests and provider wire dialects. Refuses to perform network I/O or depend on any async runtime, HTTP client, Engine crate, or Harness crate. Only finishing a stream returns a validated turn that authorizes tool calls; incremental chunks are previews only. Large outbound prefixes are shaped for provider KV prefix caching while smaller payloads stay unchanged.
