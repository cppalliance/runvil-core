# host-providers

Shared provider types, dialect translation, and Server-Sent Events framing for `host-client` (re-exported under `runvil_host::providers` and `runvil_host::client`). Failures use `runvil_types::Error`.

For the built-in OpenAI route, `endpoint.responses_sibling()` selects `openai-responses` with the same key and API root. For a custom deployment set `Dialect::OpenAiResponses` explicitly. Use `NativeStream::for_endpoint` or `Endpoint::decode_reply` so the next request can verify the origin of private replay data. A dialect-only decoder can inspect a reply but cannot establish replay ownership. Each output item retains its own assistant message. Only the terminal snapshot authorizes client work.

- `ProviderSpec` describes a provider's defaults and wire dialect. `provider_by_name` returns the shared built-in specification. Custom providers use the same type.
- `Endpoint` pairs a routing ID with an `Arc<ProviderSpec>`, an effective `BaseUrl` and an optional `SecretString`. Two Unsloth installations can use the same specification but different IDs and ports. In `lab/qwen3`, `lab` selects the endpoint and `qwen3` selects the upstream model.
- `BaseUrl` validates HTTP and HTTPS API roots, strips trailing slashes, and recognizes loopback addresses.
- `runvil_types::SecretString` wraps a non-empty credential. Equality compares its contents, while `Debug` and `Display` redact them. Use `expose_secret` to borrow the raw credential.
- For an actual deployment use `Endpoint::encode_request(&info, request)` or `Endpoint::encode_parts(...)`. Both validate history and tool offers before checking the profile and resolving effort, budgets and output limits for the native body. `host-client`'s `Model` does this automatically. `gemini_address` selects the Gemini method and validates the model path.
- `apply_profile` supplies pinned schema v2 facts from the active `ModelSheet` (initialized from the bundled `data/cloud-provider-models.json.gz` fallback snapshot and replaceable by a newer sheet via `install_model_sheet`) by canonical provider, API dialect (plus `openai-responses` for `openai`), and exact model name. Verified deployment facts and local caps take precedence. The release URL, pinned decompressed SHA-256, and snapshot refresh command are in [profiles.rs](src/profiles.rs).
- `encode_request(dialect, &request)` is the generic dialect encoder. `encode_for_provider` takes already resolved options for a named provider. Only first-party OpenAI uses `max_completion_tokens`. A local template switch requires an explicitly verified model on `Endpoint`; compatible JSON alone does not identify a template.
- `NativeStream::new(dialect, model)` decodes Anthropic, Gemini, and `Dialect::OpenAiResponses` SSE. Pass each chunk to `push` for indexed previews. Only `finish` returns a validated `InferenceResponse`. Anthropic requires a stop reason and `message_stop`; Gemini requires a candidate finish reason. `decode_reply` handles buffered native JSON.
- `reply.model()` keeps the label the caller supplied. `reply.reported_model` records the service's nonblank model name when available, even when it differs from the requested name. These labels are for inspection. Private history still requires a compatible route.
- A signature stays on its original block. Redacted thinking and provider tool results stay in order as opaque blocks. The encoder and decoder check provider, format, block kind and a 1 MiB limit per private payload. `pending_calls()` lists only client work.
- Chat Completions replays a tool signature at its original location, either `thought_signature` or `extra_content.google.thought_signature`. Native Gemini signatures use a separate dialect. Switching between the two with signed history fails before dispatch.
- `ArgumentDelta` previews contain partial tool JSON. `StreamEvent::into_delta` returns only displayable text and reasoning.
- `SseSplitter`, `sse_data`, `ends_sse_event`, `sse_lines` and `sse_lines_inclusive` support bounded SSE framing.

## Check a deployment before sending

```rust
use host_providers::Endpoint;
use runvil_types::{Error, InferenceOptions, InferenceRequest, ModelDescriptor, ThinkingEffort};

fn build(endpoint: &Endpoint, info: &ModelDescriptor) -> Result<serde_json::Value, Error> {
    let request = InferenceRequest::prompt(info.id().clone(), "Review the release notes.")
        .with_options(InferenceOptions::default().with_effort(ThinkingEffort::Highest));
    endpoint.encode_request(info, request)
}
```

Gemini 3 and 4 use `thinkingLevel`. Gemini 2.5 uses `thinkingBudget`. Claude can accept adaptive thinking and `output_config.effort`, or a manual `budget_tokens` on selected models. OpenRouter uses its own nested `reasoning` object. Use the model's supported controls; a shared Chat Completions dialect does not guarantee identical reasoning fields or replay rules.
