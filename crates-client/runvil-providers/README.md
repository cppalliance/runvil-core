# runvil-providers

Shared provider types, dialect translation, and Server-Sent Events framing for `runvil-client`. Failures use `runvil_types::Error`.

- `ProviderSpec` describes a provider's defaults and wire dialect. `provider_by_name` returns the shared built-in specification. Custom providers use the same type.
- `Endpoint` pairs a routing ID with an `Arc<ProviderSpec>`, an effective `BaseUrl` and an optional `SecretString`. Two Unsloth installations can use the same specification but different IDs and ports. In `lab/qwen3`, `lab` selects the endpoint and `qwen3` selects the upstream model.
- `BaseUrl` validates HTTP and HTTPS API roots, strips trailing slashes, and recognizes loopback addresses. `runvil-client` also exports it as `GatewayEndpoint`.
- `SecretString` wraps a non-empty credential. Equality compares its contents, while `Debug` and `Display` redact them. Use `expose_secret` to borrow the raw credential.
- `encode_request(dialect, &request)` builds the native body for Chat Completions, Anthropic Messages or Gemini. `gemini_address` selects the Gemini method and validates the model path.
- `NativeStream::new(dialect, model)` decodes Anthropic and Gemini SSE. Pass each chunk to `push` for indexed previews. Only `finish` returns a validated `InferenceResponse`. Anthropic requires a stop reason and `message_stop`; Gemini requires a candidate finish reason. `decode_reply` handles buffered native JSON.
- A signature stays on its original block. Redacted thinking and provider tool results stay in order as opaque blocks. The encoder and decoder check provider, format, block kind and a 1 MiB limit per private payload. `pending_calls()` lists only client work.
- Chat Completions replays a tool signature at its original location, either `thought_signature` or `extra_content.google.thought_signature`. Native Gemini signatures use a separate dialect. Switching between the two with signed history fails before dispatch.
- `ArgumentDelta` previews contain partial tool JSON. `InferenceEvent::into_delta` returns only displayable text and reasoning.
- `SseSplitter`, `sse_data`, `ends_sse_event`, `sse_lines` and `sse_lines_inclusive` support bounded SSE framing.

## Chat Completions example

```rust
use runvil_providers::{Dialect, encode_request};
use runvil_types::{Error, InferenceOptions, InferenceRequest, Message, ModelId};

fn build() -> Result<serde_json::Value, Error> {
    let request = InferenceRequest::new(
        ModelId::new("openai", "gpt-4o")?,
        vec![Message::system("Be brief."), Message::user("What is a byte?")],
        vec![],
        InferenceOptions::default(),
    )?;
    encode_request(Dialect::OpenAi, &request)
}
```
