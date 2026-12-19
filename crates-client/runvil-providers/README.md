# gateway-providers

Layer 0 provider dialect translation, UTF-8-safe Server-Sent Events framing,
and web-search normalization for `runvil-gateway`, with zero workspace crate
dependencies and a single flat root facade (`ProviderError`):

- Bidirectional OpenAI `<->` Anthropic Messages request, non-streaming reply,
  and streaming chunk translation (`AnthropicStream`, `anthropic_request`).
- Bidirectional OpenAI `<->` Google Gemini request, URL path validation,
  non-streaming reply, and streaming chunk translation (`GeminiStream`,
  `gemini_address`, `gemini_request`).
- Shared streaming translation trait and driver (`Provider`,
  `ProviderStream<P>`, `wants_usage`).
- Bounded, UTF-8-safe SSE event framing (`SseSplitter`, `sse_data`,
  `ends_sse_event`, `sse_lines`, `sse_lines_inclusive`).
- Web-search request validation, Brave JSON parsing, HTML/entity text cleaning,
  tracking-parameter stripping, domain/per-host filtering, and API-key error
  redaction (`PreparedSearch`, `RawSearchHit`, `SearchReply`, `SearchHit`,
  `parse_brave_results`, `build_search_reply`, `redact_search_error`,
  `is_search_freshness`).
