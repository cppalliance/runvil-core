//! Direct cloud inference client speaking OpenAI, Anthropic Messages, and
//! Google Gemini dialects without a Runvil Gateway.
//!
//! [`DirectClient`] translates OpenAI-shaped request bodies and upstream SSE
//! streams through [`runvil_providers`] and feeds every translated stream into
//! the same [`read_completion_stream`] pipeline that [`crate::GatewayClient`]
//! uses, so timeouts, byte caps, `[DONE]` validation, tool-call truncation
//! checks, and error classification follow one rule set across every backend.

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
    ToolInfo, build_request_body, escape_controls, make_classify_http_failure_error,
};
use serde::Serialize;
use serde_json::Value;
use tokio::time;

use crate::gateway::{GatewayEndpoint, SecretString};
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
        Ok(DirectClient {
            http: Client::new(),
            model_id,
            dialect,
            base_url: endpoint.url().to_owned(),
            key,
            context_window: DEFAULT_CONTEXT_WINDOW,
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

        let started = Instant::now();
        let response = match self.dialect {
            Dialect::OpenAi => {
                let req = self
                    .http
                    .post(format!("{}/chat/completions", self.base_url))
                    .bearer_auth(self.key.expose_secret())
                    .json(&request_body);
                time::timeout(self.receive_timeout, req.send())
                    .await
                    .map_err(from_elapsed)?
                    .map_err(from_reqwest)?
            }
            Dialect::Anthropic => {
                let translated = anthropic_request(chat_map, model_name);
                let req = self
                    .http
                    .post(format!("{}/messages", self.base_url))
                    .header("x-api-key", self.key.expose_secret())
                    .header("anthropic-version", ANTHROPIC_VERSION)
                    .json(&translated);
                time::timeout(self.receive_timeout, req.send())
                    .await
                    .map_err(from_elapsed)?
                    .map_err(from_reqwest)?
            }
            Dialect::Gemini => {
                let translated = gemini_request(chat_map);
                let url = gemini_address(&self.base_url, model_name, true)?;
                let req = self
                    .http
                    .post(url)
                    .header("x-goog-api-key", self.key.expose_secret())
                    .json(&translated);
                time::timeout(self.receive_timeout, req.send())
                    .await
                    .map_err(from_elapsed)?
                    .map_err(from_reqwest)?
            }
        };

        let status = response.status();
        let content_length = response.content_length();
        let timeout = self.receive_timeout;
        if !status.is_success() {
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
            let body = escape_controls(&String::from_utf8_lossy(&raw_body), MAX_ERROR_BODY_CHARS);
            return Err(make_classify_http_failure_error(status.as_u16(), &body));
        }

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

fn unix_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs())
}

impl InferenceBroker for DirectClient {
    fn models(&self) -> BoxFuture<'static, Result<ModelCatalog, Error>> {
        let id = self.model_id.clone();
        let context = self.context_window;
        Box::pin(async move {
            let provider = id.server().to_owned();
            let display = runvil_providers::provider_by_name(&provider)
                .map_or(provider.as_str(), |spec| spec.display_name);
            let desc = format!("Direct {display} model `{}`", id.name());
            let info = ModelInfo::new(id, desc, context, ThinkingMode::Never)
                .with_kind(Some(ModelKind::Chat))
                .with_provider(provider)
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
        assert!(catalog.get(&expected).is_some());
    }
}
