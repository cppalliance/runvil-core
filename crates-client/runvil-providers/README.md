# runvil-providers

Shared provider types, dialect translation, and Server-Sent Events framing for `runvil-client`. Failures use `runvil_types::Error`.

- `BaseUrl` validates HTTP and HTTPS API roots, strips trailing slashes, and recognizes loopback addresses. `runvil-client` also exports it as `GatewayEndpoint`.
- `SecretString` wraps a non-empty credential. Equality compares its contents, while `Debug` and `Display` redact them. Use `expose_secret` to borrow the raw credential.
- Bidirectional OpenAI `<->` Anthropic Messages request, non-streaming reply,
  and streaming chunk translation (`AnthropicStream`, `anthropic_request`).
- Bidirectional OpenAI `<->` Google Gemini request, URL path validation,
  non-streaming reply, and streaming chunk translation (`GeminiStream`,
  `gemini_address`, `gemini_request`).
- Shared streaming translation trait and driver (`Provider`,
  `ProviderStream<P>`, `wants_usage`).
- Bounded, UTF-8-safe SSE event framing (`SseSplitter`, `sse_data`,
  `ends_sse_event`, `sse_lines`, `sse_lines_inclusive`).
