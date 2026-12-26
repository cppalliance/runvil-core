//! Direct inference client speaking OpenAI, Anthropic Messages, and
//! Google Gemini dialects.
//!
//! [`DirectClient`] applies HTTP limits and pacing to provider wire bytes.
//! Each dialect validates its own terminal signal before returning a turn.

use std::fmt;
use std::num::{NonZeroU32, NonZeroU64};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use reqwest::{Client, RequestBuilder};
use runvil_providers::{
    BaseUrl, Dialect, Endpoint, NativeStream, ProviderSpec, apply_profile, gemini_address,
    provider_by_name, resolve_model_slug,
};
use runvil_types::{
    BoxFuture, ClientTimings, ContextWindowLayout, Error, ErrorCode, ErrorFact, InferenceBroker,
    InferenceRequest, InferenceResponse, ModelCatalog, ModelDescriptor, ModelId, ModelWorkload,
    RawProviderExchange, SecretString, StreamBlockKind, StreamEvent, StreamEventSink,
    ThinkingActivation, ThinkingSupport, classify_http_failure, with_fact,
};
use serde::Deserialize;
use serde_json::Value;
use tokio::time;

use crate::pacer::{TokenRatePacer, estimate_prompt_tokens};
use crate::retry::{
    MAX_MODEL_RETRY_DELAY, MAX_RETRY_BODY_BYTES, classify_model_http_failure, extract_retry_delay,
    is_retryable_model_failure, model_retry_delay,
};
use crate::transport::{
    DEFAULT_MAX_RESPONSE_BYTES, DEFAULT_RECEIVE_TIMEOUT, MAX_ERROR_BODY_CHARS, ModelsListEntry,
    apply_entry_metadata, from_elapsed, from_reqwest, malformed_detail, normalize_levels,
};
use crate::wire::stream::{CompletionRequest, read_body_capped, read_completion_stream};

/// Anthropic API version header required by `POST /v1/messages`.
const ANTHROPIC_VERSION: &str = "2023-06-01";

pub(crate) fn local_info(endpoint: &Endpoint, id: ModelId) -> ModelDescriptor {
    let provider = endpoint.provider();
    let desc = format!("Direct {} model `{}`", provider.display_name, id.name());
    let mut info = ModelDescriptor::new(id, desc, None, None)
        .with_kind(ModelWorkload::Chat)
        .with_provider(&provider.name);
    apply_profile(&provider.name, provider.dialect, &mut info);
    endpoint.apply_transport_defaults(&mut info);
    info
}

#[derive(Clone, Copy, Default)]
pub(crate) struct ModelLimits {
    pub(crate) context: Option<NonZeroU32>,
    pub(crate) output: Option<NonZeroU32>,
}

impl ModelLimits {
    pub(crate) fn apply(self, info: &mut ModelDescriptor) {
        if let Some(cap) = self.context {
            info.context = Some(info.context.map_or(cap, |n| n.min(cap)));
        }
        if let Some(cap) = self.output {
            info.max_output = Some(info.max_output.map_or(cap, |n| n.min(cap)));
        }
        if let (Some(default), Some(limit)) =
            (&mut info.controls.default_max_tokens, info.max_output)
        {
            *default = (*default).min(limit);
        }
    }
}

pub(crate) fn verified_info(
    endpoint: &Endpoint,
    id: &ModelId,
    mut info: ModelDescriptor,
) -> Result<ModelDescriptor, Error> {
    if info.id() != id {
        return Err(Error::setup(
            "provider_config",
            "deployment profile must match the selected model",
        ));
    }
    endpoint.validate_model_info(&info)?;
    info.provider = Some(endpoint.provider().name.clone());
    info.kind.get_or_insert(ModelWorkload::Chat);
    endpoint.apply_transport_defaults(&mut info);
    Ok(info)
}

/// An inference client that talks directly to a provider endpoint
/// (Anthropic, Google Gemini, or any OpenAI-compatible API) and implements
/// [`InferenceBroker`].
#[derive(Clone)]
pub struct DirectClient {
    http: Client,
    info: Arc<ModelDescriptor>,
    endpoint: Endpoint,
    limits: ModelLimits,
    receive_timeout: Duration,
    max_response_bytes: u64,
    pacer: Arc<TokenRatePacer>,
}

impl fmt::Debug for DirectClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DirectClient")
            .field("endpoint", &self.endpoint.id())
            .field("model", &self.model_id().name())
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
        let info = local_info(&endpoint, model_id);
        Ok(Self::with_transport(
            endpoint,
            info,
            Client::new(),
            Arc::new(TokenRatePacer::new()),
        ))
    }

    pub(crate) fn with_transport(
        endpoint: Endpoint,
        info: ModelDescriptor,
        http: Client,
        pacer: Arc<TokenRatePacer>,
    ) -> Self {
        Self {
            http,
            info: Arc::new(info),
            endpoint,
            limits: ModelLimits::default(),
            receive_timeout: DEFAULT_RECEIVE_TIMEOUT,
            max_response_bytes: DEFAULT_MAX_RESPONSE_BYTES,
            pacer,
        }
    }

    /// Installs a verified deployment snapshot, retaining local token caps.
    /// Use a matching [`Self::fetch_models`] entry or clone [`Self::model_info`]
    /// and edit its facts. The snapshot replaces the previous capabilities,
    /// including disabled controls. On a compatible local server, set
    /// `info.thinking = Some(ThinkingSupport::Switchable)` and
    /// `info.controls.verified_template_switch = true` only after checking
    /// both settings as described in [`Endpoint::validate_model_info`].
    ///
    /// # Errors
    /// Rejects a different model, endpoint or provider and incompatible
    /// template settings.
    pub fn with_model_info(mut self, info: ModelDescriptor) -> Result<Self, Error> {
        let mut info = verified_info(&self.endpoint, self.model_id(), info)?;
        self.limits.apply(&mut info);
        self.info = Arc::new(info);
        Ok(self)
    }

    /// Supplies a verified local window or lowers a known one.
    #[must_use]
    pub fn with_context_window(mut self, context_window: NonZeroU32) -> DirectClient {
        self.limits.context = Some(context_window);
        self.limits.apply(Arc::make_mut(&mut self.info));
        self
    }

    /// Supplies a local generation limit or lowers a known one.
    #[must_use]
    pub fn with_max_output(mut self, max_output: NonZeroU32) -> DirectClient {
        self.limits.output = Some(max_output);
        self.limits.apply(Arc::make_mut(&mut self.info));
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
    /// Reported fields override pinned facts. This does not change the local
    /// snapshot. Install the matching entry with [`Self::with_model_info`].
    ///
    /// # Errors
    /// Returns an [`Error`] if the request fails, a page exceeds the configured
    /// limits or the provider returns a malformed listing.
    pub async fn fetch_models(&self) -> Result<Vec<ModelDescriptor>, Error> {
        self.discover(None).await
    }

    /// Include the built-in OpenAI Responses sibling in a single discovery pass.
    /// Each route applies its own profile to the original provider fields.
    ///
    /// # Errors
    /// Returns the same discovery errors as [`Self::fetch_models`].
    pub async fn fetch_route_models(&self) -> Result<Vec<ModelDescriptor>, Error> {
        self.discover(self.endpoint.responses_sibling()).await
    }

    async fn discover(&self, sibling: Option<Endpoint>) -> Result<Vec<ModelDescriptor>, Error> {
        const MAX_PAGES: usize = 32;

        let url = format!("{}/models", self.endpoint.base_url().url());
        let mut cursor: Option<String> = None;
        let mut all_models = Vec::new();
        for _ in 0..MAX_PAGES {
            let body = self.fetch_models_page(&url, cursor.as_deref()).await?;
            let (mut page_models, next_cursor) = parse_direct_models_body(&self.endpoint, &body)?;
            all_models.append(&mut page_models);
            if let Some(route) = &sibling {
                all_models.extend(parse_direct_models_body(route, &body)?.0);
            }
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
            Dialect::OpenAi | Dialect::OpenAiResponses | Dialect::Gemini => request,
        };
        let Some(key) = self.endpoint.key() else {
            return request;
        };
        match self.dialect() {
            Dialect::OpenAi | Dialect::OpenAiResponses => request.bearer_auth(key.expose_secret()),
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
                    Dialect::OpenAi | Dialect::OpenAiResponses => req,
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
        self.info.id()
    }

    /// The local snapshot used both for discovery-free startup and inference.
    #[must_use]
    pub fn model_info(&self) -> &ModelDescriptor {
        &self.info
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

    async fn send(
        &self,
        request: InferenceRequest,
        on_event: Option<StreamEventSink>,
    ) -> Result<InferenceResponse, Error> {
        if request.model() != self.model_id() {
            return Err(Error::specific(
                ErrorCode::Unavailable,
                format!(
                    "direct client serves `{}/{}`, requested `{}/{}`",
                    self.model_id().server(),
                    self.model_id().name(),
                    request.model().server(),
                    request.model().name()
                ),
            ));
        }
        let request_body = self.endpoint.encode_request(self.model_info(), request)?;
        let base_url = self.endpoint.base_url().url();
        let url = match self.dialect() {
            Dialect::OpenAi => format!("{base_url}/chat/completions"),
            Dialect::OpenAiResponses => format!("{base_url}/responses"),
            Dialect::Anthropic => format!("{base_url}/messages"),
            Dialect::Gemini => gemini_address(base_url, self.model_id().name(), true)?,
        };
        let body_bytes = Bytes::from(serde_json::to_vec(&request_body).map_err(|err| {
            Error::specific(
                ErrorCode::InvalidValue,
                "failed to serialize outbound request body",
            )
            .with_cause(&err)
        })?);
        let est_prompt_tokens = estimate_prompt_tokens(body_bytes.len());

        let timeout = self.receive_timeout;
        let (mut response, started, mut permit) = {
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
                let mut error = classify_model_http_failure(
                    status.as_u16(),
                    &headers,
                    &raw_body,
                    MAX_ERROR_BODY_CHARS,
                );
                if self.dialect() == Dialect::OpenAiResponses {
                    error.message.clone_from(&error.prose);
                }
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

        // An accepted stream can already have exposed previews. Read it
        // outside the retry loop, including when no callback was requested.
        let next_chunk = async move || {
            time::timeout(timeout, response.chunk())
                .await
                .map_err(from_elapsed)?
                .map_err(direct_http_error)
        };
        let emit = move |event| {
            if let Some(sink) = &on_event {
                sink(event);
            }
        };
        let reply = match self.dialect() {
            Dialect::OpenAi => {
                read_completion_stream(
                    next_chunk,
                    CompletionRequest::new(self.provider(), request_body),
                    self.max_response_bytes,
                    emit,
                    started,
                    Instant::now,
                )
                .await?
            }
            Dialect::Anthropic | Dialect::Gemini | Dialect::OpenAiResponses => {
                read_native_stream(
                    next_chunk,
                    NativeStream::for_endpoint(&self.endpoint, self.model_id().name())?,
                    request_body,
                    self.max_response_bytes,
                    emit,
                    started,
                )
                .await?
            }
        };
        permit.reconcile_completion(&reply);
        Ok(reply)
    }
}

fn direct_http_error(error: reqwest::Error) -> Error {
    from_reqwest(error.without_url())
}

async fn read_native_stream(
    mut next_chunk: impl AsyncFnMut() -> Result<Option<Bytes>, Error>,
    mut decoder: NativeStream,
    request_body: Value,
    max_bytes: u64,
    emit: impl Fn(StreamEvent),
    started: Instant,
) -> Result<InferenceResponse, Error> {
    let mut raw = Vec::new();
    let mut first = None;
    let mut last = None;
    let mut pieces = 0_u32;
    // Gemini can report token counts after it finishes generating text.
    // Let HTTP tell us when the body ends, regardless of how reads split events.
    while let Some(chunk) = next_chunk().await? {
        if (raw.len() as u64).saturating_add(chunk.len() as u64) > max_bytes {
            return Err(Error::malformed(format!(
                "response stream exceeds the {max_bytes}-byte limit"
            )));
        }
        raw.extend_from_slice(&chunk);
        let arrived = Instant::now();
        for event in decoder.push(&chunk)? {
            if matches!(
                event,
                StreamEvent::BlockDelta { .. }
                    | StreamEvent::BlockStart {
                        kind: StreamBlockKind::ToolCall,
                        ..
                    }
            ) {
                first.get_or_insert(arrived);
                last = Some(arrived);
                pieces += 1;
            }
            emit(event);
        }
    }
    let mut reply = decoder.finish()?;
    let millis = |duration: Duration| (duration.as_secs_f64() * 1_000_000.0).round() / 1000.0;
    let timing = ClientTimings::new(millis(started.elapsed()))
        .with_ttft_ms(first.map(|at| millis(at.duration_since(started))))
        .with_mean_itl_ms(match (first, last) {
            (Some(start), Some(end)) if pieces > 1 => {
                Some(millis(end.duration_since(start) / (pieces - 1)))
            }
            _ => None,
        });
    reply.metrics.get_or_insert_default().client = Some(timing);
    // Keep the native SSE for local debug capture, including signed blocks.
    let response_body = String::from_utf8(raw)
        .map_err(|err| Error::malformed("provider stream was not UTF-8").with_cause(&err))?;
    Ok(reply.with_raw(RawProviderExchange::new(
        request_body,
        Value::String(response_body),
    )))
}

#[derive(Deserialize)]
struct CompatiblePage {
    data: Vec<CompatibleModel>,
}

#[derive(Deserialize)]
struct CompatibleModel {
    #[serde(flatten)]
    entry: ModelsListEntry,
    context_length: Option<u32>,
    max_model_len: Option<u32>,
    max_completion_tokens: Option<u32>,
    top_provider: Option<ProviderLimits>,
    #[serde(default)]
    reasoning: Value,
}

#[derive(Deserialize)]
struct ProviderLimits {
    context_length: Option<u32>,
    max_completion_tokens: Option<u32>,
}

#[derive(Deserialize)]
struct RouterReasoning {
    supported_efforts: Option<Vec<String>>,
    default_effort: Option<String>,
    supports_max_tokens: Option<bool>,
    #[serde(alias = "mandatory")]
    required: Option<bool>,
}

fn discovered_info(endpoint: &Endpoint, name: &str) -> Result<ModelDescriptor, Error> {
    let id = ModelId::new(endpoint.id(), name).map_err(|error| {
        Error::malformed("model catalog entry has an invalid id").with_cause(&error)
    })?;
    Ok(local_info(endpoint, id))
}

fn discovered_limit(raw: Option<u32>, name: &str) -> Result<Option<NonZeroU32>, Error> {
    raw.map(|n| {
        NonZeroU32::new(n)
            .ok_or_else(|| malformed_detail("a model declares a zero-token limit", name))
    })
    .transpose()
}

impl CompatibleModel {
    fn into_info(self, endpoint: &Endpoint) -> Result<ModelDescriptor, Error> {
        let mut entry = self.entry;
        let mut info = discovered_info(endpoint, &entry.id)?;
        let provider = &endpoint.provider().name;
        info.description = if entry.description.is_empty() {
            entry.id.clone()
        } else {
            std::mem::take(&mut entry.description)
        };
        let mut context = entry.context.or(self.max_model_len).or(self.context_length);
        entry.max_output = entry.max_output.or(self.max_completion_tokens);
        if provider == "openrouter" {
            if let Some(top) = self.top_provider {
                context = top.context_length.into_iter().chain(context).min();
                entry.max_output = top
                    .max_completion_tokens
                    .into_iter()
                    .chain(entry.max_output)
                    .min();
            }
            // supported_parameters alone does not say whether reasoning
            // can be disabled or which native budget bounds are honored.
            if self.reasoning.is_object() {
                let reasoning: RouterReasoning =
                    serde_json::from_value(self.reasoning).map_err(|err| {
                        Error::malformed("invalid router reasoning metadata").with_cause(&err)
                    })?;
                entry.effort_levels = reasoning.supported_efforts.or(entry.effort_levels);
                entry.default_effort = reasoning.default_effort.or(entry.default_effort);
                if let Some(required) = reasoning.required {
                    entry.thinking = Some(if required {
                        ThinkingSupport::Always
                    } else {
                        ThinkingSupport::Switchable
                    });
                }
                if reasoning.supports_max_tokens == Some(false) {
                    info.controls.budget_range = None;
                    info.controls.budget_below_max_tokens = false;
                }
            }
        }
        info.context = discovered_limit(context, &entry.id)?.or(info.context);
        // An explicit off level plus an active level verifies a switch.
        if let Some(levels) = &entry.effort_levels
            && levels.iter().any(|s| matches!(s.as_str(), "off" | "none"))
            && levels
                .iter()
                .any(|s| !matches!(s.as_str(), "off" | "none" | ""))
        {
            info.thinking = Some(ThinkingSupport::Switchable);
        }
        // An omitted request can default to off while explicit on still
        // uses a pinned active level, if the deployment supports it.
        if matches!(entry.default_effort.as_deref(), Some("none" | "off")) {
            info.controls.default_thinking = Some(false);
            entry.default_effort = None;
        }
        // Upstream routing metadata cannot change this endpoint's encoder.
        entry.provider = None;
        let mut info = apply_entry_metadata(info, entry)?;
        info.controls.verified_template_switch = false;
        endpoint.apply_transport_defaults(&mut info);
        ModelLimits::default().apply(&mut info);
        Ok(info)
    }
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
    #[serde(default)]
    capabilities: Value,
}

fn supported(value: &Value) -> Option<bool> {
    value
        .as_bool()
        .or_else(|| value.get("supported")?.as_bool())
}

impl AnthropicModelWire {
    fn into_info(self, endpoint: &Endpoint) -> Result<ModelDescriptor, Error> {
        let mut info = discovered_info(endpoint, &self.id)?;
        info.context = discovered_limit(self.max_input_tokens, &self.id)?.or(info.context);
        info.max_output = discovered_limit(self.max_tokens, &self.id)?.or(info.max_output);
        info.description = self.display_name.unwrap_or(self.id);
        let thinking = &self.capabilities["thinking"];
        let adaptive = supported(&thinking["types"]["adaptive"]);
        let manual = supported(&thinking["types"]["enabled"]);
        let disabled = supported(&thinking["types"]["disabled"]);
        // A positive capability says the model can think, not that it
        // accepts the disabled mode. Preserve pinned facts for sparse lists.
        if supported(thinking) == Some(false) {
            info.thinking = Some(ThinkingSupport::Never);
        } else if let Some(off) = disabled
            && (adaptive == Some(true) || manual == Some(true) || info.thinking.is_some())
        {
            info.thinking = Some(if off {
                ThinkingSupport::Switchable
            } else {
                ThinkingSupport::Always
            });
        }
        info.adaptive_thinking = adaptive.unwrap_or(info.adaptive_thinking);
        if manual == Some(false) {
            info.controls.budget_range = None;
            info.controls.budget_below_max_tokens = false;
            info.controls.effort_with_budget = false;
            info.controls.thinking_on = ThinkingActivation::Enabled;
        } else if manual == Some(true) {
            let minimum = NonZeroU32::MIN.saturating_add(1023);
            info.controls.budget_below_max_tokens = true;
            info.controls.budget_range = info
                .max_output
                .and_then(|max| NonZeroU32::new(max.get() - 1))
                .filter(|&max| max >= minimum)
                .map(|max| minimum..=max);
        }
        if info.adaptive_thinking {
            info.controls.thinking_on = ThinkingActivation::Enabled;
        } else if let Some(range) = &info.controls.budget_range {
            info.controls.thinking_on = ThinkingActivation::Budget(*range.start());
        }
        let effort = &self.capabilities["effort"];
        let levels = effort.get("levels").unwrap_or(effort);
        if supported(effort) == Some(false) {
            info.effort_levels.clear();
            info.default_effort = None;
        } else {
            if let Some(map) = levels.as_object() {
                let mut advertised = Vec::new();
                let mut lists_levels = false;
                for (name, flag) in map {
                    if !matches!(name.as_str(), "supported" | "default" | "default_effort")
                        && let Some(yes) = supported(flag)
                    {
                        lists_levels = true;
                        if yes {
                            advertised.push(name.clone());
                        }
                    }
                }
                if lists_levels {
                    info.effort_levels = advertised;
                }
            } else if let Some(values) = levels.as_array() {
                info.effort_levels = values
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect();
            }
            if let Some(default) = effort["default"]
                .as_str()
                .or_else(|| effort["default_effort"].as_str())
            {
                info.default_effort = Some(default.to_owned());
            }
        }
        normalize_levels(&mut info);
        ModelLimits::default().apply(&mut info);
        Ok(info)
    }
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
    thinking: Option<bool>,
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
) -> Result<(Vec<ModelDescriptor>, Option<String>), Error> {
    match endpoint.dialect() {
        Dialect::OpenAi | Dialect::OpenAiResponses => {
            let list: CompatiblePage = serde_json::from_slice(body).map_err(|error| {
                Error::malformed("model list response was not valid JSON").with_cause(&error)
            })?;
            let models = list
                .data
                .into_iter()
                .map(|entry| entry.into_info(endpoint))
                .collect::<Result<_, _>>()?;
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
            let models = page
                .data
                .into_iter()
                .map(|item| item.into_info(endpoint))
                .collect::<Result<_, _>>()?;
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
                let mut info = discovered_info(endpoint, slug)?;
                let kind = if item
                    .supported_generation_methods
                    .iter()
                    .any(|m| m == "embedContent")
                    && !item
                        .supported_generation_methods
                        .iter()
                        .any(|m| m == "generateContent")
                {
                    ModelWorkload::Embedding
                } else {
                    ModelWorkload::Chat
                };
                info.kind = Some(kind);
                info.description = item.display_name.unwrap_or_else(|| slug.to_owned());
                if let Some(limit) = discovered_limit(item.input_token_limit, slug)? {
                    if info.context.is_some()
                        && info.controls.context_kind == ContextWindowLayout::Shared
                    {
                        // An input-only limit cannot replace a shared window.
                        info.controls.max_input = Some(limit);
                    } else {
                        info.context = Some(limit);
                        info.controls.context_kind = ContextWindowLayout::Independent;
                    }
                }
                info.max_output =
                    discovered_limit(item.output_token_limit, slug)?.or(info.max_output);
                // A positive flag alone does not verify an off switch or
                // the spelling of a native reasoning control.
                if item.thinking == Some(false) {
                    info.thinking = Some(ThinkingSupport::Never);
                }
                normalize_levels(&mut info);
                models.push(info);
            }
            Ok((models, next_cursor))
        }
    }
}

impl InferenceBroker for DirectClient {
    fn models(&self) -> BoxFuture<'static, Result<ModelCatalog, Error>> {
        let info = self.model_info().clone();
        Box::pin(async move { ModelCatalog::new(vec![info]) })
    }

    fn supports_streaming(&self) -> bool {
        true
    }

    fn infer(
        &self,
        request: InferenceRequest,
        on_event: Option<StreamEventSink>,
    ) -> BoxFuture<'static, Result<InferenceResponse, Error>> {
        let client = self.clone();
        Box::pin(async move { client.send(request, on_event).await })
    }
}

#[cfg(test)]
#[path = "direct-tests.rs"]
mod tests;
