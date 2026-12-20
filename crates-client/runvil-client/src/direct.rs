//! Direct cloud inference client speaking OpenAI, Anthropic Messages, and
//! Google Gemini dialects without a Runvil Gateway.
//!
//! [`DirectClient`] translates OpenAI-shaped request bodies and upstream SSE
//! streams through [`runvil_providers`] and feeds every translated stream into
//! the same [`read_completion_stream`] pipeline that [`crate::GatewayClient`]
//! uses, so timeouts, byte caps, `[DONE]` validation, tool-call truncation
//! checks, and error classification follow one rule set across every backend.

use std::borrow::Cow;
use std::fmt;
use std::num::{NonZeroU32, NonZeroU64};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use reqwest::Client;
use runvil_providers::{
    AnthropicStream, Dialect, GeminiStream, Provider, ProviderSpec, ProviderStream,
    anthropic_request, gemini_address, gemini_request, resolve_model_slug,
};
use runvil_types::{
    BoxFuture, Completion, CompletionOptions, Delta, Error, ErrorCode, InferenceBroker, Message,
    ModelBinding, ModelCatalog, ModelId, ModelInfo, ModelKind, PieceSink, Round, ThinkingMode,
    ToolInfo, build_request_body,
};
use serde::Serialize;
use serde_json::Value;
use tokio::time;

use crate::gateway::{GatewayEndpoint, SecretString};
use crate::retry::{classify_model_http_failure, is_retryable_model_failure, model_retry_delay};
use crate::transport::{
    DEFAULT_MAX_RESPONSE_BYTES, DEFAULT_RECEIVE_TIMEOUT, MAX_ERROR_BODY_CHARS, from_elapsed,
    from_reqwest,
};
use crate::wire::stream::{read_body_capped, read_completion_stream};

/// Anthropic API version header required by `POST /v1/messages`.
const ANTHROPIC_VERSION: &str = "2023-06-01";

/// Fallback context window advertised by [`DirectClient::models`] when the
/// caller does not supply an explicit window.
const DEFAULT_CONTEXT_WINDOW: NonZeroU32 = NonZeroU32::MIN.saturating_add(199_999);

/// Default 1M-token context window advertised for direct Google Gemini models.
const GEMINI_CONTEXT_WINDOW: NonZeroU32 = NonZeroU32::MIN.saturating_add(1_048_575);

/// Default 64K-token maximum output limit advertised for direct Google Gemini models.
const GEMINI_MAX_OUTPUT: NonZeroU32 = NonZeroU32::MIN.saturating_add(65_535);

/// An inference client that talks directly to a cloud provider endpoint
/// (Anthropic, Google Gemini, or any OpenAI-compatible API) and implements
/// [`InferenceBroker`].
#[derive(Clone)]
pub struct DirectClient {
    http: Client,
    model_id: ModelId,
    dialect: Dialect,
    base_url: String,
    key: SecretString,
    context_window: NonZeroU32,
    receive_timeout: Duration,
    max_response_bytes: u64,
}

impl fmt::Debug for DirectClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DirectClient")
            .field("provider", &self.model_id.server())
            .field("dialect", &self.dialect)
            .field("base_url", &self.base_url)
            .field("model", &self.model_id.name())
            .field("key", &"<redacted>")
            .finish_non_exhaustive()
    }
}

impl DirectClient {
    /// Builds a direct cloud client from a built-in [`ProviderSpec`], an
    /// upstream model name, and the provider's API key.
    ///
    /// # Errors
    /// Returns [`ErrorCode::InvalidValue`] if `model` is empty or contains
    /// control characters, or if `spec.base_url` is not a valid endpoint URL.
    pub fn new(
        spec: &ProviderSpec,
        model: impl Into<String>,
        key: SecretString,
    ) -> Result<DirectClient, Error> {
        DirectClient::with_endpoint(spec.name, spec.dialect, spec.base_url, model, key)
    }

    /// Builds a direct cloud client from a `<provider>/<model>` slug such as
    /// `"anthropic/claude-sonnet-4-5"` and the provider's API key.
    ///
    /// # Errors
    /// Returns [`ErrorCode::InvalidValue`] if `slug` does not name a built-in
    /// provider and non-empty upstream model.
    pub fn from_slug(slug: &str, key: SecretString) -> Result<DirectClient, Error> {
        let Some((spec, upstream)) = resolve_model_slug(slug) else {
            return Err(Error::specific(
                ErrorCode::InvalidValue,
                format!("unknown direct provider model slug `{slug}`"),
            ));
        };
        DirectClient::new(spec, upstream, key)
    }

    /// Builds a direct cloud client targeting an explicit `base_url` and
    /// [`Dialect`], useful for custom compatible endpoints and local mocks.
    ///
    /// # Errors
    /// Returns [`ErrorCode::InvalidValue`] if `provider` or `model` cannot
    /// form a valid [`ModelId`] or if `base_url` is not a valid HTTP(S) URL.
    pub fn with_endpoint(
        provider: impl Into<String>,
        dialect: Dialect,
        base_url: &str,
        model: impl Into<String>,
        key: SecretString,
    ) -> Result<DirectClient, Error> {
        let model_id = ModelId::new(provider, model)?;
        let endpoint = GatewayEndpoint::new(base_url)?;
        let context_window = match dialect {
            Dialect::Gemini => GEMINI_CONTEXT_WINDOW,
            Dialect::OpenAi | Dialect::Anthropic => DEFAULT_CONTEXT_WINDOW,
        };
        Ok(DirectClient {
            http: Client::new(),
            model_id,
            dialect,
            base_url: endpoint.url().to_owned(),
            key,
            context_window,
            receive_timeout: DEFAULT_RECEIVE_TIMEOUT,
            max_response_bytes: DEFAULT_MAX_RESPONSE_BYTES,
        })
    }

    /// Overrides the context window advertised by [`InferenceBroker::models`].
    #[must_use]
    pub fn with_context_window(mut self, context_window: NonZeroU32) -> DirectClient {
        self.context_window = context_window;
        self
    }

    /// Overrides the per-receive timeout and response byte ceiling.
    #[must_use]
    pub fn with_request_limits(
        mut self,
        receive_timeout: Duration,
        max_response_bytes: NonZeroU64,
    ) -> DirectClient {
        self.receive_timeout = receive_timeout;
        self.max_response_bytes = max_response_bytes.get();
        self
    }

    /// The [`ModelId`] this direct client serves (`<provider>/<model>`).
    #[must_use]
    pub fn model_id(&self) -> &ModelId {
        &self.model_id
    }

    /// The canonical provider slug this client targets.
    #[must_use]
    pub fn provider(&self) -> &str {
        self.model_id.server()
    }

    /// The wire dialect this client speaks.
    #[must_use]
    pub fn dialect(&self) -> Dialect {
        self.dialect
    }

    /// Sends one streaming chat round to the configured cloud provider and
    /// reassembles the reply into a [`Completion`].
    ///
    /// # Errors
    /// Returns an [`Error`] classified with the same rules as
    /// [`crate::GatewayClient::complete`].
    pub async fn complete<M: Serialize + Sync>(
        &self,
        messages: &[M],
        tools: Option<&[Arc<ToolInfo>]>,
        options: &CompletionOptions,
        on_delta: impl Fn(Delta),
    ) -> Result<Completion, Error> {
        let model_name = if options.model().is_empty() {
            self.model_id.name()
        } else {
            options.model()
        };
        let request_body = build_request_body(messages, tools, options)?;
        let Some(chat_map) = request_body.as_object() else {
            return Err(Error::specific(
                ErrorCode::InvalidValue,
                "built chat request body was not a JSON object",
            ));
        };

        let prepared = match self.dialect {
            Dialect::OpenAi => PreparedOutbound::OpenAi {
                url: format!("{}/chat/completions", self.base_url),
                body: strip_openai_provider_fields(&request_body),
            },
            Dialect::Anthropic => PreparedOutbound::Anthropic {
                url: format!("{}/messages", self.base_url),
                body: Value::Object(anthropic_request(chat_map, model_name)),
            },
            Dialect::Gemini => PreparedOutbound::Gemini {
                url: gemini_address(&self.base_url, model_name, true)?,
                body: Value::Object(gemini_request(chat_map)),
            },
        };

        let timeout = self.receive_timeout;
        let (response, started) = {
            let mut attempt = 0;
            loop {
                let started = Instant::now();
                let req = match &prepared {
                    PreparedOutbound::OpenAi { url, body } => self
                        .http
                        .post(url)
                        .bearer_auth(self.key.expose_secret())
                        .json(body.as_ref()),
                    PreparedOutbound::Anthropic { url, body } => self
                        .http
                        .post(url)
                        .header("x-api-key", self.key.expose_secret())
                        .header("anthropic-version", ANTHROPIC_VERSION)
                        .json(body),
                    PreparedOutbound::Gemini { url, body } => self
                        .http
                        .post(url)
                        .header("x-goog-api-key", self.key.expose_secret())
                        .json(body),
                };
                let response = time::timeout(timeout, req.send())
                    .await
                    .map_err(from_elapsed)?
                    .map_err(from_reqwest)?;

                let status = response.status();
                if status.is_success() {
                    break (response, started);
                }

                let headers = response.headers().clone();
                let content_length = response.content_length();
                let mut response = response;
                let raw_body = read_body_capped(
                    async move || {
                        time::timeout(timeout, response.chunk())
                            .await
                            .map_err(from_elapsed)?
                            .map_err(from_reqwest)
                    },
                    content_length,
                    self.max_response_bytes,
                    "response body",
                )
                .await?;
                let error = classify_model_http_failure(
                    status.as_u16(),
                    &headers,
                    &raw_body,
                    MAX_ERROR_BODY_CHARS,
                );
                if is_retryable_model_failure(status.as_u16(), error.code)
                    && let Some(delay) = model_retry_delay(attempt, &headers, &raw_body)
                {
                    attempt += 1;
                    time::sleep(delay).await;
                    continue;
                }
                return Err(error);
            }
        };

        let created = unix_seconds();
        match self.dialect {
            Dialect::OpenAi => {
                let mut response = response;
                read_completion_stream(
                    async move || {
                        time::timeout(timeout, response.chunk())
                            .await
                            .map_err(from_elapsed)?
                            .map_err(from_reqwest)
                    },
                    request_body,
                    self.max_response_bytes,
                    on_delta,
                    started,
                    Instant::now,
                )
                .await
            }
            Dialect::Anthropic => {
                read_translated_stream::<AnthropicStream>(
                    response,
                    request_body,
                    model_name,
                    created,
                    timeout,
                    self.max_response_bytes,
                    on_delta,
                    started,
                )
                .await
            }
            Dialect::Gemini => {
                read_translated_stream::<GeminiStream>(
                    response,
                    request_body,
                    model_name,
                    created,
                    timeout,
                    self.max_response_bytes,
                    on_delta,
                    started,
                )
                .await
            }
        }
    }
}

enum PreparedOutbound<'a> {
    OpenAi { url: String, body: Cow<'a, Value> },
    Anthropic { url: String, body: Value },
    Gemini { url: String, body: Value },
}

async fn read_translated_stream<P: Provider>(
    mut response: reqwest::Response,
    request_body: Value,
    model: &str,
    created: u64,
    timeout: Duration,
    max_bytes: u64,
    on_delta: impl Fn(Delta),
    started: Instant,
) -> Result<Completion, Error> {
    let mut translator = ProviderStream::<P>::start(model, created, true);
    let mut eof = false;
    read_completion_stream(
        async move || {
            loop {
                if eof {
                    return Ok(None);
                }
                if let Some(raw) = time::timeout(timeout, response.chunk())
                    .await
                    .map_err(from_elapsed)?
                    .map_err(from_reqwest)?
                {
                    let (_, events) = translator.push(&raw)?;
                    if !events.is_empty() {
                        return Ok(Some(events.concat().into_bytes()));
                    }
                } else {
                    eof = true;
                    let tail = translator.end()?;
                    if tail.is_empty() {
                        return Ok(None);
                    }
                    return Ok(Some(tail.concat().into_bytes()));
                }
            }
        },
        request_body,
        max_bytes,
        on_delta,
        started,
        Instant::now,
    )
    .await
}

fn strip_openai_provider_fields(request_body: &Value) -> Cow<'_, Value> {
    let has_provider_fields = request_body
        .get("messages")
        .and_then(Value::as_array)
        .is_some_and(|messages| {
            messages.iter().any(|message| {
                message
                    .get("tool_calls")
                    .and_then(Value::as_array)
                    .is_some_and(|calls| {
                        calls.iter().any(|call| {
                            call.get("thought_signature").is_some()
                                || call.get("extra_content").is_some()
                        })
                    })
            })
        });
    if !has_provider_fields {
        return Cow::Borrowed(request_body);
    }
    let mut cleaned = request_body.clone();
    if let Some(messages) = cleaned.get_mut("messages").and_then(Value::as_array_mut) {
        for message in messages {
            if let Some(calls) = message.get_mut("tool_calls").and_then(Value::as_array_mut) {
                for call in calls {
                    if let Some(map) = call.as_object_mut() {
                        map.remove("thought_signature");
                        map.remove("extra_content");
                    }
                }
            }
        }
    }
    Cow::Owned(cleaned)
}

fn unix_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs())
}

impl InferenceBroker for DirectClient {
    fn models(&self) -> BoxFuture<'static, Result<ModelCatalog, Error>> {
        let id = self.model_id.clone();
        let context = self.context_window;
        let dialect = self.dialect;
        Box::pin(async move {
            let provider = id.server().to_owned();
            let display = runvil_providers::provider_by_name(&provider)
                .map_or(provider.as_str(), |spec| spec.display_name);
            let desc = format!("Direct {display} model `{}`", id.name());
            let (thinking, max_output) = match dialect {
                Dialect::Gemini => (ThinkingMode::Switchable, Some(GEMINI_MAX_OUTPUT)),
                Dialect::OpenAi | Dialect::Anthropic => (ThinkingMode::Never, None),
            };
            let info = ModelInfo::new(id, desc, context, thinking)
                .with_kind(Some(ModelKind::Chat))
                .with_provider(provider)
                .with_max_output(max_output)
                .with_parallel_tool_calls(true);
            ModelCatalog::new(vec![info])
        })
    }

    fn supports_streaming(&self) -> bool {
        true
    }

    fn chat(
        &self,
        _binding: ModelBinding,
        messages: Vec<Message>,
        tools: Vec<Arc<ToolInfo>>,
        options: CompletionOptions,
        _round: Round,
        on_piece: Option<PieceSink>,
    ) -> BoxFuture<'static, Result<Box<Completion>, Error>> {
        let client = self.clone();
        Box::pin(async move {
            let tools_slice = (!tools.is_empty()).then_some(tools.as_slice());
            client
                .complete(&messages, tools_slice, &options, move |delta| {
                    if let Some(sink) = &on_piece {
                        sink(delta);
                    }
                })
                .await
                .map(Box::new)
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use axum::Router;
    use axum::body::Bytes;
    use axum::http::HeaderMap;
    use axum::routing::post;
    use runvil_types::{CompletionResult, Message};
    use tokio::net::TcpListener;

    use super::*;

    async fn spawn_mock(app: Router) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn direct_anthropic_streams_text_and_sends_headers() {
        let captured = Arc::new(Mutex::new((String::new(), String::new(), Value::Null)));
        let captured_clone = Arc::clone(&captured);
        let app = Router::new().route(
            "/messages",
            post(move |headers: HeaderMap, body: Bytes| {
                let captured = Arc::clone(&captured_clone);
                async move {
                    let key = headers
                        .get("x-api-key")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or_default()
                        .to_owned();
                    let version = headers
                        .get("anthropic-version")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or_default()
                        .to_owned();
                    let parsed: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                    *captured.lock().expect("lock") = (key, version, parsed);
                    concat!(
                        "event: message_start\n",
                        "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"usage\":{\"input_tokens\":10}}}\n\n",
                        "event: content_block_delta\n",
                        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Hello \"}}\n\n",
                        "event: content_block_delta\n",
                        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Claude\"}}\n\n",
                        "event: message_delta\n",
                        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":4}}\n\n",
                        "event: message_stop\n",
                        "data: {\"type\":\"message_stop\"}\n\n"
                    )
                }
            }),
        );
        let base_url = spawn_mock(app).await;
        let client = DirectClient::with_endpoint(
            "anthropic",
            Dialect::Anthropic,
            &base_url,
            "claude-sonnet-4-5",
            SecretString::new("sk-ant-test").expect("key"),
        )
        .expect("client");

        let deltas = Arc::new(Mutex::new(Vec::new()));
        let deltas_cb = Arc::clone(&deltas);
        let completion = client
            .complete(
                &[Message::user("Hi")],
                None,
                &CompletionOptions::new("claude-sonnet-4-5"),
                move |delta| {
                    if let Delta::Text(text) = delta {
                        deltas_cb.lock().expect("lock").push(text);
                    }
                },
            )
            .await
            .expect("anthropic completion");

        assert_eq!(
            completion.result(),
            &CompletionResult::Text("Hello Claude".to_owned())
        );
        assert_eq!(deltas.lock().expect("lock").concat(), "Hello Claude");

        let (key, version, body) = captured.lock().expect("lock").clone();
        assert_eq!(key, "sk-ant-test");
        assert_eq!(version, ANTHROPIC_VERSION);
        assert_eq!(body["model"], "claude-sonnet-4-5");
    }

    #[tokio::test]
    async fn direct_gemini_streams_text_and_sends_api_key_header() {
        let captured_key = Arc::new(Mutex::new(String::new()));
        let captured_clone = Arc::clone(&captured_key);
        let app = Router::new().route(
            "/models/{*rest}",
            post(move |headers: HeaderMap, _body: Bytes| {
                let captured = Arc::clone(&captured_clone);
                async move {
                    *captured.lock().expect("lock") = headers
                        .get("x-goog-api-key")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or_default()
                        .to_owned();
                    "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"Hi Gemini\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":5,\"candidatesTokenCount\":2,\"totalTokenCount\":7}}\n\n"
                }
            }),
        );
        let base_url = spawn_mock(app).await;
        let client = DirectClient::with_endpoint(
            "gemini",
            Dialect::Gemini,
            &base_url,
            "gemini-2.5-pro",
            SecretString::new("gem-test-key").expect("key"),
        )
        .expect("client");

        let completion = client
            .complete(
                &[Message::user("Hi")],
                None,
                &CompletionOptions::new("gemini-2.5-pro"),
                |_| {},
            )
            .await
            .expect("gemini completion");

        assert_eq!(
            completion.result(),
            &CompletionResult::Text("Hi Gemini".to_owned())
        );
        assert_eq!(*captured_key.lock().expect("lock"), "gem-test-key");
    }

    #[tokio::test]
    async fn direct_client_models_returns_matching_model_id() {
        let client = DirectClient::from_slug(
            "anthropic/claude-sonnet-4-5",
            SecretString::new("sk-test").expect("key"),
        )
        .expect("client");
        let catalog = InferenceBroker::models(&client).await.expect("catalog");
        let expected = ModelId::new("anthropic", "claude-sonnet-4-5").expect("id");
        let anthropic_info = catalog.get(&expected).expect("anthropic info");
        assert_eq!(anthropic_info.context(), Some(DEFAULT_CONTEXT_WINDOW));
        assert_eq!(anthropic_info.max_output(), None);
        assert_eq!(anthropic_info.thinking(), Some(ThinkingMode::Never));

        let gemini = DirectClient::from_slug(
            "gemini/gemini-2.5-pro",
            SecretString::new("gem-test").expect("key"),
        )
        .expect("gemini client");
        let gemini_catalog = InferenceBroker::models(&gemini)
            .await
            .expect("gemini catalog");
        let gemini_id = ModelId::new("gemini", "gemini-2.5-pro").expect("gemini id");
        let gemini_info = gemini_catalog.get(&gemini_id).expect("gemini info");
        assert_eq!(
            gemini_info.context().map(NonZeroU32::get),
            Some(1_048_576),
            "Gemini defaults to a 1M context window"
        );
        assert_eq!(
            gemini_info.max_output().map(NonZeroU32::get),
            Some(65_536),
            "Gemini advertises a 64K max_output"
        );
        assert_eq!(gemini_info.thinking(), Some(ThinkingMode::Switchable));
    }

    #[tokio::test]
    async fn direct_gemini_reports_thoughts_usage_and_rejects_truncated_or_malformed_streams() {
        let captured_body = Arc::new(Mutex::new(Value::Null));
        let captured_cb = Arc::clone(&captured_body);
        let usage_app = Router::new().route(
            "/models/{*rest}",
            post(move |body: Bytes| {
                let captured = Arc::clone(&captured_cb);
                async move {
                    *captured.lock().expect("lock") =
                        serde_json::from_slice(&body).expect("request json");
                    "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"Answer\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":100,\"candidatesTokenCount\":15,\"thoughtsTokenCount\":25,\"cachedContentTokenCount\":64,\"totalTokenCount\":140}}\n\n"
                }
            }),
        );
        let usage_url = spawn_mock(usage_app).await;
        let client = DirectClient::with_endpoint(
            "gemini",
            Dialect::Gemini,
            &usage_url,
            "gemini-2.5-pro",
            SecretString::new("gem-key").expect("key"),
        )
        .expect("client");
        let completion = client
            .complete(
                &[Message::user("Hi")],
                None,
                &CompletionOptions::new("gemini-2.5-pro").with_thinking(false),
                |_| {},
            )
            .await
            .expect("gemini usage completion");
        assert_eq!(
            captured_body.lock().expect("lock")["generationConfig"]["thinkingConfig"],
            serde_json::json!({"thinkingBudget": 0})
        );
        let usage = completion
            .metrics()
            .and_then(|m| m.usage.as_ref())
            .expect("usage");
        assert_eq!(usage.prompt_tokens, 100);
        assert_eq!(usage.completion_tokens, 40);
        assert_eq!(usage.total_tokens, 140);
        assert_eq!(usage.cached_tokens, Some(64));
        assert_eq!(usage.reasoning_tokens, Some(25));

        for stream_payload in [
            "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"functionCall\":{\"name\":\"find\",\"args\":{\"q\":\"x\"}}}]},\"finishReason\":\"MAX_TOKENS\"}]}\n\n",
            "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[]},\"finishReason\":\"MALFORMED_FUNCTION_CALL\"}]}\n\n",
            "data: {broken json\n\n",
        ] {
            let app = Router::new().route(
                "/models/{*rest}",
                post(move || async move { stream_payload }),
            );
            let url = spawn_mock(app).await;
            let bad_client = DirectClient::with_endpoint(
                "gemini",
                Dialect::Gemini,
                &url,
                "gemini-2.5-pro",
                SecretString::new("gem-key").expect("key"),
            )
            .expect("client");
            let err = bad_client
                .complete(
                    &[Message::user("Hi")],
                    None,
                    &CompletionOptions::new("gemini-2.5-pro"),
                    |_| {},
                )
                .await
                .expect_err("must reject broken Gemini stream");
            assert_eq!(
                err.code,
                ErrorCode::MalformedResponse,
                "payload {stream_payload:?}: {err:?}"
            );
        }
    }

    #[tokio::test]
    async fn direct_gemini_replays_thought_signature_while_openai_and_anthropic_strip_it() {
        use serde_json::json;

        let gemini_bodies = Arc::new(Mutex::new(Vec::<Value>::new()));
        let gemini_bodies_cb = Arc::clone(&gemini_bodies);
        let gemini_app = Router::new().route(
            "/models/{*rest}",
            post(move |body: Bytes| {
                let bodies = Arc::clone(&gemini_bodies_cb);
                async move {
                    let parsed: Value = serde_json::from_slice(&body).expect("json");
                    let round = {
                        let mut guard = bodies.lock().expect("lock");
                        guard.push(parsed);
                        guard.len()
                    };
                    if round == 1 {
                        "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"functionCall\":{\"name\":\"find\",\"args\":{\"q\":\"rust\"}},\"thoughtSignature\":\"c2lnXzE=\"},{\"functionCall\":{\"name\":\"bare\",\"args\":{}}}]},\"finishReason\":\"STOP\"}]}\n\n"
                    } else {
                        "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"All done\"}]},\"finishReason\":\"STOP\"}]}\n\n"
                    }
                }
            }),
        );
        let gemini_url = spawn_mock(gemini_app).await;
        let gemini_client = DirectClient::with_endpoint(
            "gemini",
            Dialect::Gemini,
            &gemini_url,
            "gemini-2.5-pro",
            SecretString::new("gem-key").expect("key"),
        )
        .expect("client");

        let round1 = gemini_client
            .complete(
                &[Message::user("search")],
                None,
                &CompletionOptions::new("gemini-2.5-pro"),
                |_| {},
            )
            .await
            .expect("round 1");
        let CompletionResult::ToolCalls(calls) = round1.result() else {
            panic!("expected tool calls");
        };
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].thought_signature(), Some("c2lnXzE="));
        assert_eq!(calls[1].thought_signature(), None);

        let replayed_assistant = Message::from_parts(
            runvil_types::Role::Assistant,
            Value::String(String::new()),
            None,
            Some(vec![
                json!({
                    "id": calls[0].id(),
                    "type": "function",
                    "function": {
                        "name": calls[0].name(),
                        "arguments": calls[0].arguments().to_json_string(),
                    },
                    "thought_signature": calls[0].thought_signature(),
                }),
                json!({
                    "id": calls[1].id(),
                    "type": "function",
                    "function": {
                        "name": calls[1].name(),
                        "arguments": calls[1].arguments().to_json_string(),
                    },
                }),
            ]),
        );
        let history = [
            Message::user("search"),
            replayed_assistant,
            Message::tool("call_0", "found rust"),
            Message::tool("call_1", "bare ok"),
        ];

        let round2 = gemini_client
            .complete(
                &history,
                None,
                &CompletionOptions::new("gemini-2.5-pro"),
                |_| {},
            )
            .await
            .expect("round 2");
        assert_eq!(
            round2.result(),
            &CompletionResult::Text("All done".to_owned())
        );

        let sent_gemini = gemini_bodies.lock().expect("lock")[1].clone();
        assert_eq!(
            sent_gemini["contents"][1],
            json!({
                "role": "model",
                "parts": [
                    {"functionCall": {"name": "find", "args": {"q": "rust"}}, "thoughtSignature": "c2lnXzE="},
                    {"functionCall": {"name": "bare", "args": {}}},
                ]
            })
        );

        // OpenAI dialect strips `thought_signature` from `messages[].tool_calls[]`.
        let openai_captured = Arc::new(Mutex::new(Value::Null));
        let openai_captured_cb = Arc::clone(&openai_captured);
        let openai_app = Router::new().route(
            "/chat/completions",
            post(move |body: Bytes| {
                let captured = Arc::clone(&openai_captured_cb);
                async move {
                    *captured.lock().expect("lock") =
                        serde_json::from_slice(&body).expect("openai json");
                    "data: {\"id\":\"1\",\"model\":\"gpt-5\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":null}]}\n\ndata: {\"id\":\"1\",\"model\":\"gpt-5\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"
                }
            }),
        );
        let openai_url = spawn_mock(openai_app).await;
        let openai_client = DirectClient::with_endpoint(
            "openai",
            Dialect::OpenAi,
            &openai_url,
            "gpt-5",
            SecretString::new("sk-test").expect("key"),
        )
        .expect("client");
        openai_client
            .complete(&history, None, &CompletionOptions::new("gpt-5"), |_| {})
            .await
            .expect("openai round");
        let sent_openai = openai_captured.lock().expect("lock").clone();
        assert!(
            !sent_openai.to_string().contains("thought_signature"),
            "OpenAI wire request must strip thought_signature: {sent_openai}"
        );

        // Anthropic dialect never emits `thought_signature` on `tool_use` blocks.
        let anthropic_captured = Arc::new(Mutex::new(Value::Null));
        let anthropic_captured_cb = Arc::clone(&anthropic_captured);
        let anthropic_app = Router::new().route(
            "/messages",
            post(move |body: Bytes| {
                let captured = Arc::clone(&anthropic_captured_cb);
                async move {
                    *captured.lock().expect("lock") =
                        serde_json::from_slice(&body).expect("anthropic json");
                    concat!(
                        "event: message_start\n",
                        "data: {\"type\":\"message_start\",\"message\":{\"id\":\"m1\",\"usage\":{\"input_tokens\":3}}}\n\n",
                        "event: content_block_delta\n",
                        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"ok\"}}\n\n",
                        "event: message_delta\n",
                        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":1}}\n\n",
                        "event: message_stop\n",
                        "data: {\"type\":\"message_stop\"}\n\n"
                    )
                }
            }),
        );
        let anthropic_url = spawn_mock(anthropic_app).await;
        let anthropic_client = DirectClient::with_endpoint(
            "anthropic",
            Dialect::Anthropic,
            &anthropic_url,
            "claude-sonnet-4-5",
            SecretString::new("sk-ant").expect("key"),
        )
        .expect("client");
        anthropic_client
            .complete(
                &history,
                None,
                &CompletionOptions::new("claude-sonnet-4-5"),
                |_| {},
            )
            .await
            .expect("anthropic round");
        let sent_anthropic = anthropic_captured.lock().expect("lock").clone();
        assert!(
            !sent_anthropic.to_string().contains("thought_signature"),
            "Anthropic wire request must omit thought_signature: {sent_anthropic}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn direct_gemini_retries_429_tpm_past_32_28s_and_fails_free_tier_limit_zero_immediately()
    {
        use axum::http::StatusCode;
        use axum::response::IntoResponse;
        use std::sync::atomic::{AtomicUsize, Ordering};

        // 1. Transient Paid Tier 2 TPM 429 in wire key order (> 2,500 chars of quota/billing
        // boilerplate and violation descriptions BEFORE `Please retry in 32.28s.` and `RetryInfo`)
        // classifies as RateLimited, retries once, and succeeds.
        let tpm_attempts = Arc::new(AtomicUsize::new(0));
        let tpm_attempts_cb = Arc::clone(&tpm_attempts);
        let filler = "x".repeat(2600);
        let wire_tpm_body = format!(
            concat!(
                r#"{{"error":{{"code":429,"message":"You exceeded your current quota, please check "#,
                r#"your plan and billing details. For more information on this error, head to: "#,
                r#"https://ai.google.dev/gemini-api/docs/rate-limits ({filler}).\n"#,
                r#"* Quota exceeded for metric: generativelanguage.googleapis.com/"#,
                r#"generate_content_paid_tier_2_input_token_count, limit: 2000000, model: gemini-2.5-pro\n"#,
                r#"Please retry in 32.28s.","status":"RESOURCE_EXHAUSTED","details":["#,
                r#"{{"@type":"type.googleapis.com/google.rpc.QuotaFailure","violations":["#,
                r#"{{"quotaMetric":"generativelanguage.googleapis.com/generate_content_paid_tier_2_input_token_count","#,
                r#""quotaId":"GenerateContentPaidTier2InputTokenCountPerModelPerMinute"}}]}},"#,
                r#"{{"@type":"type.googleapis.com/google.rpc.RetryInfo","retryDelay":"32s"}}]}}"#,
                r#"}}"#
            ),
            filler = filler,
        );
        assert!(wire_tpm_body.len() > 2800);
        assert!(
            wire_tpm_body[..2000].contains("quota") && wire_tpm_body[..2000].contains("billing")
        );
        assert!(!wire_tpm_body[..2000].to_lowercase().contains("retry"));
        assert!(!wire_tpm_body[..2000].to_lowercase().contains("minute"));

        let tpm_app = Router::new().route(
            "/models/{*rest}",
            post(move || {
                let count = Arc::clone(&tpm_attempts_cb);
                let body = wire_tpm_body.clone();
                async move {
                    let call = count.fetch_add(1, Ordering::SeqCst) + 1;
                    if call == 1 {
                        (StatusCode::TOO_MANY_REQUESTS, body).into_response()
                    } else {
                        "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"Recovered\"}]},\"finishReason\":\"STOP\"}]}\n\n".into_response()
                    }
                }
            }),
        );
        let tpm_url = spawn_mock(tpm_app).await;
        let tpm_client = DirectClient::with_endpoint(
            "gemini",
            Dialect::Gemini,
            &tpm_url,
            "gemini-2.5-pro",
            SecretString::new("gem-key").expect("key"),
        )
        .expect("client");

        let start = tokio::time::Instant::now();
        let completion = tpm_client
            .complete(
                &[Message::user("Hi")],
                None,
                &CompletionOptions::new("gemini-2.5-pro"),
                |_| {},
            )
            .await
            .expect("TPM 429 should retry and succeed");
        let elapsed_ms = start.elapsed().as_millis();
        assert_eq!(tpm_attempts.load(Ordering::SeqCst), 2);
        assert_eq!(
            completion.result(),
            &CompletionResult::Text("Recovered".to_owned())
        );
        assert!(
            (32_530..=33_100).contains(&elapsed_ms),
            "expected 32.28s + 250..750ms safety pad, got {elapsed_ms}ms"
        );
        let ttft = completion
            .metrics()
            .and_then(|m| m.client.as_ref())
            .and_then(|c| c.ttft_ms)
            .expect("ttft measured");
        assert!(
            ttft < 500.0,
            "started Instant must reset on the winning attempt, got ttft={ttft}ms"
        );

        // 2. Free-Tier `limit: 0` fails immediately on attempt 1 as QuotaExhausted.
        let free_attempts = Arc::new(AtomicUsize::new(0));
        let free_attempts_cb = Arc::clone(&free_attempts);
        let free_app = Router::new().route(
            "/models/{*rest}",
            post(move || {
                let count = Arc::clone(&free_attempts_cb);
                async move {
                    count.fetch_add(1, Ordering::SeqCst);
                    let body = serde_json::json!({
                        "error": {
                            "code": 429,
                            "message": "You exceeded your current quota, please check your plan and billing details.\n* Quota exceeded for metric: generativelanguage.googleapis.com/generate_content_free_tier_requests, limit: 0\nPlease retry in 32s.",
                            "status": "RESOURCE_EXHAUSTED",
                            "details": [{
                                "@type": "type.googleapis.com/google.rpc.RetryInfo",
                                "retryDelay": "32s"
                            }]
                        }
                    })
                    .to_string();
                    (StatusCode::TOO_MANY_REQUESTS, body)
                }
            }),
        );
        let free_url = spawn_mock(free_app).await;
        let free_client = DirectClient::with_endpoint(
            "gemini",
            Dialect::Gemini,
            &free_url,
            "gemini-2.5-pro",
            SecretString::new("gem-key").expect("key"),
        )
        .expect("client");

        let free_start = tokio::time::Instant::now();
        let err = free_client
            .complete(
                &[Message::user("Hi")],
                None,
                &CompletionOptions::new("gemini-2.5-pro"),
                |_| {},
            )
            .await
            .expect_err("limit: 0 must fail immediately");
        assert_eq!(err.code, ErrorCode::QuotaExhausted);
        assert_eq!(free_attempts.load(Ordering::SeqCst), 1);
        assert!(free_start.elapsed() < Duration::from_millis(50));
    }
}
