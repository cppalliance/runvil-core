//! Direct inference client speaking OpenAI, Anthropic Messages, and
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

use bytes::Bytes;
use reqwest::{Client, RequestBuilder};
use runvil_providers::{
    AnthropicStream, BaseUrl, Dialect, Endpoint, GeminiStream, Provider, ProviderSpec,
    ProviderStream, SecretString, anthropic_request, gemini_address, gemini_request,
    provider_by_name, resolve_model_slug,
};
use runvil_types::{
    BoxFuture, Completion, CompletionOptions, Delta, Error, ErrorCode, ErrorFact, InferenceBroker,
    Message, ModelBinding, ModelCatalog, ModelId, ModelInfo, ModelKind, PieceSink, Round,
    ThinkingMode, ToolInfo, build_request_body, classify_http_failure, with_fact,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::time;

use crate::pacer::{TokenRatePacer, estimate_prompt_tokens};
use crate::retry::{
    MAX_MODEL_RETRY_DELAY, MAX_RETRY_BODY_BYTES, classify_model_http_failure, extract_retry_delay,
    is_retryable_model_failure, model_retry_delay,
};
use crate::transport::{
    DEFAULT_MAX_RESPONSE_BYTES, DEFAULT_RECEIVE_TIMEOUT, MAX_ERROR_BODY_CHARS, ModelsListResponse,
    apply_entry_metadata, from_elapsed, from_reqwest, malformed_detail,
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

/// An inference client that talks directly to a provider endpoint
/// (Anthropic, Google Gemini, or any OpenAI-compatible API) and implements
/// [`InferenceBroker`].
#[derive(Clone)]
pub struct DirectClient {
    http: Client,
    model_id: ModelId,
    endpoint: Endpoint,
    context_window: NonZeroU32,
    receive_timeout: Duration,
    max_response_bytes: u64,
    pacer: Arc<TokenRatePacer>,
}

impl fmt::Debug for DirectClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DirectClient")
            .field("endpoint", &self.endpoint.id())
            .field("model", &self.model_id.name())
            .finish_non_exhaustive()
    }
}

impl DirectClient {
    /// Builds a direct client from a [`ProviderSpec`], an
    /// upstream model name, and the provider's API key.
    ///
    /// # Errors
    /// Returns [`ErrorCode::InvalidValue`] if `spec.name` is not a valid
    /// endpoint ID or `model` is empty or contains control characters.
    pub fn new(
        spec: &ProviderSpec,
        model: impl Into<String>,
        key: SecretString,
    ) -> Result<DirectClient, Error> {
        Self::from_endpoint(
            Endpoint::from_provider(Arc::new(spec.clone()), Some(key))?,
            model,
        )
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
        Self::from_endpoint(Endpoint::from_provider(spec, Some(key))?, upstream)
    }

    /// Builds a direct client targeting an explicit `base_url` and
    /// [`Dialect`], useful for custom compatible endpoints and local mocks.
    ///
    /// # Errors
    /// Returns [`ErrorCode::InvalidValue`] for an invalid endpoint ID,
    /// model name or HTTP(S) API root.
    pub fn with_endpoint(
        provider: impl Into<String>,
        dialect: Dialect,
        base_url: &str,
        model: impl Into<String>,
        key: SecretString,
    ) -> Result<DirectClient, Error> {
        let id = provider.into();
        let base_url = BaseUrl::new(base_url)?;
        let spec = provider_by_name(&id)
            .filter(|spec| spec.dialect == dialect)
            .unwrap_or_else(|| {
                Arc::new(ProviderSpec {
                    name: id.clone(),
                    display_name: id.clone(),
                    base_url: base_url.clone(),
                    key_env: String::new(),
                    dialect,
                })
            });
        Self::from_endpoint(Endpoint::new(id, spec, base_url, Some(key))?, model)
    }

    /// Selects an upstream model on `endpoint`. Its local [`ModelId`] uses
    /// the endpoint ID as the server. An endpoint configured without a key
    /// sends both model listings and chat requests without authentication.
    ///
    /// # Errors
    /// Returns [`ErrorCode::InvalidValue`] if `model` is empty or contains
    /// control characters.
    pub fn from_endpoint(endpoint: Endpoint, model: impl Into<String>) -> Result<Self, Error> {
        let model_id = ModelId::new(endpoint.id(), model)?;
        Ok(Self::with_transport(
            endpoint,
            model_id,
            Client::new(),
            Arc::new(TokenRatePacer::new()),
        ))
    }

    pub(crate) fn with_transport(
        endpoint: Endpoint,
        model_id: ModelId,
        http: Client,
        pacer: Arc<TokenRatePacer>,
    ) -> Self {
        let context_window = match endpoint.dialect() {
            Dialect::Gemini => GEMINI_CONTEXT_WINDOW,
            Dialect::OpenAi | Dialect::Anthropic => DEFAULT_CONTEXT_WINDOW,
        };
        Self {
            http,
            model_id,
            endpoint,
            context_window,
            receive_timeout: DEFAULT_RECEIVE_TIMEOUT,
            max_response_bytes: DEFAULT_MAX_RESPONSE_BYTES,
            pacer,
        }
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

    /// Shares `other`'s adaptive rate-limit pacer and HTTP connection pool so
    /// multiple models or endpoints backed by the same API key coordinate
    /// cooldowns, probes, and sliding token budgets together.
    #[must_use]
    pub fn share_pacer_from(mut self, other: &DirectClient) -> DirectClient {
        self.pacer = Arc::clone(&other.pacer);
        self.http = other.http.clone();
        self
    }

    /// Fetches `/models` and scopes each model ID under this endpoint's ID.
    ///
    /// # Errors
    /// Returns an [`Error`] classified with the same status, retry, and body
    /// rules as [`crate::GatewayClient::fetch_models`].
    pub async fn fetch_models(&self) -> Result<Vec<ModelInfo>, Error> {
        const MAX_PAGES: usize = 32;

        let url = format!("{}/models", self.endpoint.base_url().url());
        let mut cursor: Option<String> = None;
        let mut all_models = Vec::new();
        for _ in 0..MAX_PAGES {
            let body = self.fetch_models_page(&url, cursor.as_deref()).await?;
            let (mut page_models, next_cursor) = parse_direct_models_body(&self.endpoint, &body)?;
            all_models.append(&mut page_models);
            match next_cursor {
                Some(next) if !next.is_empty() && cursor.as_deref() != Some(next.as_str()) => {
                    cursor = Some(next);
                }
                _ => break,
            }
        }
        Ok(all_models)
    }

    fn with_endpoint_headers(&self, request: RequestBuilder) -> RequestBuilder {
        let request = match self.dialect() {
            Dialect::Anthropic => request.header("anthropic-version", ANTHROPIC_VERSION),
            Dialect::OpenAi | Dialect::Gemini => request,
        };
        let Some(key) = self.endpoint.key() else {
            return request;
        };
        match self.dialect() {
            Dialect::OpenAi => request.bearer_auth(key.expose_secret()),
            Dialect::Anthropic => request.header("x-api-key", key.expose_secret()),
            Dialect::Gemini => request.header("x-goog-api-key", key.expose_secret()),
        }
    }

    async fn fetch_models_page(&self, url: &str, cursor: Option<&str>) -> Result<Vec<u8>, Error> {
        let timeout = self.receive_timeout;
        let mut response = {
            let mut attempt = 0;
            loop {
                let req = self.with_endpoint_headers(self.http.get(url));
                let req = match self.dialect() {
                    Dialect::OpenAi => req,
                    Dialect::Anthropic => {
                        let req = req.query(&[("limit", "1000")]);
                        match cursor {
                            Some(after_id) => req.query(&[("after_id", after_id)]),
                            None => req,
                        }
                    }
                    Dialect::Gemini => {
                        let req = req.query(&[("pageSize", "1000")]);
                        match cursor {
                            Some(page_token) => req.query(&[("pageToken", page_token)]),
                            None => req,
                        }
                    }
                };
                let mut response = time::timeout(timeout, req.send())
                    .await
                    .map_err(from_elapsed)?
                    .map_err(direct_http_error)?;
                let status = response.status();
                if status.is_success() {
                    break response;
                }
                let headers = response.headers().clone();
                let mut buffer = Vec::with_capacity(MAX_ERROR_BODY_CHARS);
                while buffer.len() < MAX_RETRY_BODY_BYTES {
                    match time::timeout(timeout, response.chunk())
                        .await
                        .map_err(from_elapsed)?
                        .map_err(direct_http_error)?
                    {
                        Some(chunk) => {
                            let take = (MAX_RETRY_BODY_BYTES - buffer.len()).min(chunk.len());
                            buffer.extend_from_slice(&chunk[..take]);
                            if take < chunk.len() {
                                break;
                            }
                        }
                        None => break,
                    }
                }
                let error = classify_model_http_failure(
                    status.as_u16(),
                    &headers,
                    &buffer,
                    MAX_ERROR_BODY_CHARS,
                );
                if is_retryable_model_failure(status.as_u16(), error.code)
                    && let Some(delay) = model_retry_delay(attempt, &headers, &buffer)
                {
                    attempt += 1;
                    time::sleep(delay).await;
                    continue;
                }
                return Err(error);
            }
        };

        let content_length = response.content_length();
        read_body_capped(
            async move || {
                time::timeout(timeout, response.chunk())
                    .await
                    .map_err(from_elapsed)?
                    .map_err(direct_http_error)
            },
            content_length,
            self.max_response_bytes,
            "model list body",
        )
        .await
    }

    /// The configured route to the provider.
    #[must_use]
    pub fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    /// The [`ModelId`] this direct client serves (`<endpoint>/<model>`).
    #[must_use]
    pub fn model_id(&self) -> &ModelId {
        &self.model_id
    }

    pub(crate) fn model_info(&self) -> ModelInfo {
        let provider = self.endpoint.provider();
        let desc = format!(
            "Direct {} model `{}`",
            provider.display_name,
            self.model_id.name()
        );
        let (thinking, max_output) = match provider.dialect {
            Dialect::Gemini => (ThinkingMode::Switchable, Some(GEMINI_MAX_OUTPUT)),
            Dialect::OpenAi | Dialect::Anthropic => (ThinkingMode::Never, None),
        };
        ModelInfo::new(self.model_id.clone(), desc, self.context_window, thinking)
            .with_kind(Some(ModelKind::Chat))
            .with_provider(provider.name.clone())
            .with_max_output(max_output)
            .with_parallel_tool_calls(true)
    }

    /// The canonical provider slug this client targets.
    #[must_use]
    pub fn provider(&self) -> &str {
        &self.endpoint.provider().name
    }

    /// The wire dialect this client speaks.
    #[must_use]
    pub fn dialect(&self) -> Dialect {
        self.endpoint.dialect()
    }

    #[cfg(test)]
    pub(crate) fn pacer(&self) -> &TokenRatePacer {
        &self.pacer
    }

    /// Sends one streaming chat round to the configured provider and
    /// reassembles the reply into a [`Completion`]. An empty model in
    /// `options` selects the client's configured upstream model.
    ///
    /// # Errors
    /// Returns an [`Error`] classified with the same rules as
    /// [`crate::GatewayClient::complete`]. HTTP 401 and 403 set
    /// [`ErrorFact::Reason`] to `provider_rejected_key` and [`ErrorFact::Name`]
    /// to the provider's key environment variable.
    pub async fn complete<M: Serialize + Sync>(
        &self,
        messages: &[M],
        tools: Option<&[Arc<ToolInfo>]>,
        options: &CompletionOptions,
        on_delta: impl Fn(Delta),
    ) -> Result<Completion, Error> {
        let defaults;
        let options = if options.model().is_empty() {
            defaults = options.clone().with_model(self.model_id.name());
            &defaults
        } else {
            options
        };
        let model_name = options.model();
        let request_body = build_request_body(messages, tools, options)?;
        let Some(chat_map) = request_body.as_object() else {
            return Err(Error::specific(
                ErrorCode::InvalidValue,
                "built chat request body was not a JSON object",
            ));
        };

        let base_url = self.endpoint.base_url().url();
        let (url, raw_json) = match self.dialect() {
            Dialect::OpenAi => {
                let body = strip_openai_provider_fields(&request_body);
                (
                    format!("{base_url}/chat/completions"),
                    serde_json::to_vec(body.as_ref()),
                )
            }
            Dialect::Anthropic => {
                let body = Value::Object(anthropic_request(chat_map, model_name));
                (format!("{base_url}/messages"), serde_json::to_vec(&body))
            }
            Dialect::Gemini => {
                let body = Value::Object(gemini_request(chat_map));
                (
                    gemini_address(base_url, model_name, true)?,
                    serde_json::to_vec(&body),
                )
            }
        };
        let body_bytes = Bytes::from(raw_json.map_err(|err| {
            Error::specific(
                ErrorCode::InvalidValue,
                "failed to serialize outbound request body",
            )
            .with_cause(&err)
        })?);
        let est_prompt_tokens = estimate_prompt_tokens(body_bytes.len());

        let timeout = self.receive_timeout;
        let (response, started, mut permit) = {
            let mut attempt = 0;
            loop {
                let mut permit = self.pacer.acquire(est_prompt_tokens).await;
                let started = Instant::now();
                let req = self
                    .with_endpoint_headers(self.http.post(&url))
                    .header(reqwest::header::CONTENT_TYPE, "application/json")
                    .body(body_bytes.clone());

                let response = time::timeout(timeout, req.send())
                    .await
                    .map_err(from_elapsed)?
                    .map_err(direct_http_error)?;

                let status = response.status();
                if status.is_success() {
                    permit.note_headers_received(response.headers());
                    break (response, started, permit);
                }
                if matches!(status.as_u16(), 401 | 403) {
                    // A rejection body can echo the credential or private API root.
                    // The status alone identifies the failure and releases the probe.
                    let error = classify_http_failure(status.as_u16(), "", "(body omitted)", false);
                    let error = with_fact(error, ErrorFact::Reason, "provider_rejected_key");
                    return Err(with_fact(
                        error,
                        ErrorFact::Name,
                        self.endpoint.provider().key_env.clone(),
                    ));
                }

                let headers = response.headers().clone();
                let busy = matches!(status.as_u16(), 429 | 503 | 529);
                if busy && let Some(delay) = extract_retry_delay(&headers, &[]) {
                    permit.note_retry_after(delay);
                }
                let content_length = response.content_length();
                let mut response = response;
                let raw_body = read_body_capped(
                    async move || {
                        time::timeout(timeout, response.chunk())
                            .await
                            .map_err(from_elapsed)?
                            .map_err(direct_http_error)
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
                    permit.release_with_rate_limit(
                        status.as_u16(),
                        delay,
                        &headers,
                        &raw_body,
                        est_prompt_tokens,
                    );
                    time::sleep(delay).await;
                    continue;
                }
                if busy || matches!(error.code, ErrorCode::RateLimited | ErrorCode::Overloaded) {
                    let fallback_delay = extract_retry_delay(&headers, &raw_body)
                        .unwrap_or_else(|| Duration::from_secs(1_u64 << attempt.min(6)))
                        .min(MAX_MODEL_RETRY_DELAY);
                    permit.release_with_rate_limit(
                        status.as_u16(),
                        fallback_delay,
                        &headers,
                        &raw_body,
                        est_prompt_tokens,
                    );
                } else {
                    permit.release();
                }
                return Err(error);
            }
        };

        let created = unix_seconds();
        let result = match self.dialect() {
            Dialect::OpenAi => {
                let mut response = response;
                read_completion_stream(
                    async move || {
                        time::timeout(timeout, response.chunk())
                            .await
                            .map_err(from_elapsed)?
                            .map_err(direct_http_error)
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
        };
        if let Ok(completion) = &result {
            permit.reconcile_completion(completion);
        }
        result
    }
}

fn direct_http_error(error: reqwest::Error) -> Error {
    from_reqwest(error.without_url())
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
                    .map_err(direct_http_error)?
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

#[derive(Deserialize)]
struct AnthropicModelWire {
    id: String,
    #[serde(default)]
    display_name: Option<String>,
    #[serde(default)]
    max_input_tokens: Option<u32>,
    #[serde(default)]
    max_tokens: Option<u32>,
}

#[derive(Deserialize)]
struct AnthropicModelsPage {
    data: Vec<AnthropicModelWire>,
    #[serde(default)]
    has_more: bool,
    #[serde(default)]
    last_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GeminiModelWire {
    name: String,
    #[serde(default)]
    display_name: Option<String>,
    #[serde(default)]
    input_token_limit: Option<u32>,
    #[serde(default)]
    output_token_limit: Option<u32>,
    #[serde(default)]
    supported_generation_methods: Vec<String>,
    #[serde(default)]
    thinking: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GeminiModelsPage {
    #[serde(default)]
    models: Vec<GeminiModelWire>,
    #[serde(default)]
    next_page_token: Option<String>,
}

fn parse_direct_models_body(
    endpoint: &Endpoint,
    body: &[u8],
) -> Result<(Vec<ModelInfo>, Option<String>), Error> {
    let provider = &endpoint.provider().name;
    match endpoint.dialect() {
        Dialect::OpenAi => {
            let list: ModelsListResponse = serde_json::from_slice(body).map_err(|error| {
                Error::malformed("model list response was not valid JSON").with_cause(&error)
            })?;
            let mut models = Vec::with_capacity(list.data.len());
            for entry in list.data {
                let id = ModelId::new(endpoint.id(), &entry.id).map_err(|error| {
                    Error::malformed("model catalog entry has an invalid id").with_cause(&error)
                })?;
                let context = match entry.context {
                    None => Some(DEFAULT_CONTEXT_WINDOW),
                    Some(raw) => Some(NonZeroU32::new(raw).ok_or_else(|| {
                        malformed_detail("a model declares a zero-token context window", id.name())
                    })?),
                };
                let thinking = entry.thinking.or(Some(ThinkingMode::Never));
                let desc = if entry.description.is_empty() {
                    entry.id.clone()
                } else {
                    entry.description.clone()
                };
                let info = ModelInfo::new(id, desc, context, thinking);
                let mut enriched =
                    apply_entry_metadata(info, entry)?.with_provider(provider.clone());
                if enriched.kind.is_none() {
                    enriched = enriched.with_kind(Some(ModelKind::Chat));
                }
                models.push(enriched);
            }
            Ok((models, None))
        }
        Dialect::Anthropic => {
            let page: AnthropicModelsPage = serde_json::from_slice(body).map_err(|error| {
                Error::malformed("model list response was not valid JSON").with_cause(&error)
            })?;
            let next_cursor = if page.has_more {
                page.last_id.filter(|s| !s.is_empty())
            } else {
                None
            };
            let mut models = Vec::with_capacity(page.data.len());
            for item in page.data {
                let id = ModelId::new(endpoint.id(), &item.id).map_err(|error| {
                    Error::malformed("model catalog entry has an invalid id").with_cause(&error)
                })?;
                let context = item
                    .max_input_tokens
                    .and_then(NonZeroU32::new)
                    .or(Some(DEFAULT_CONTEXT_WINDOW));
                let max_out = item.max_tokens.and_then(NonZeroU32::new);
                let desc = item.display_name.unwrap_or_else(|| item.id.clone());
                models.push(
                    ModelInfo::new(id, desc, context, Some(ThinkingMode::Never))
                        .with_kind(Some(ModelKind::Chat))
                        .with_provider(provider.clone())
                        .with_max_output(max_out)
                        .with_parallel_tool_calls(true),
                );
            }
            Ok((models, next_cursor))
        }
        Dialect::Gemini => {
            let page: GeminiModelsPage = serde_json::from_slice(body).map_err(|error| {
                Error::malformed("model list response was not valid JSON").with_cause(&error)
            })?;
            let next_cursor = page.next_page_token.filter(|s| !s.is_empty());
            let mut models = Vec::with_capacity(page.models.len());
            for item in page.models {
                if !item.supported_generation_methods.is_empty()
                    && !item
                        .supported_generation_methods
                        .iter()
                        .any(|m| m == "generateContent" || m == "embedContent")
                {
                    continue;
                }
                let slug = item.name.strip_prefix("models/").unwrap_or(&item.name);
                let id = ModelId::new(endpoint.id(), slug).map_err(|error| {
                    Error::malformed("model catalog entry has an invalid id").with_cause(&error)
                })?;
                let kind = if item
                    .supported_generation_methods
                    .iter()
                    .any(|m| m == "embedContent")
                    && !item
                        .supported_generation_methods
                        .iter()
                        .any(|m| m == "generateContent")
                {
                    ModelKind::Embedding
                } else {
                    ModelKind::Chat
                };
                let context = item
                    .input_token_limit
                    .and_then(NonZeroU32::new)
                    .or(Some(GEMINI_CONTEXT_WINDOW));
                let max_out = item
                    .output_token_limit
                    .and_then(NonZeroU32::new)
                    .or(Some(GEMINI_MAX_OUTPUT));
                let thinking = if item.thinking
                    || slug.starts_with("gemini-2.5")
                    || slug.starts_with("gemini-3")
                {
                    ThinkingMode::Switchable
                } else {
                    ThinkingMode::Never
                };
                let desc = item.display_name.unwrap_or_else(|| slug.to_owned());
                models.push(
                    ModelInfo::new(id, desc, context, Some(thinking))
                        .with_kind(Some(kind))
                        .with_provider(provider.clone())
                        .with_max_output(max_out)
                        .with_parallel_tool_calls(true),
                );
            }
            Ok((models, next_cursor))
        }
    }
}

impl InferenceBroker for DirectClient {
    fn models(&self) -> BoxFuture<'static, Result<ModelCatalog, Error>> {
        let info = self.model_info();
        Box::pin(async move { ModelCatalog::new(vec![info]) })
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
#[path = "direct-tests.rs"]
mod tests;
