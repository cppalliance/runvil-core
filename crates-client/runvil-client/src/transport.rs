//! Gateway HTTP transport, catalog fetching and bounded inference streams.

use std::fmt;
use std::num::{NonZeroU32, NonZeroU64};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use reqwest::Client;
use runvil_types::{
    BoxFuture, Error, ErrorCode, EventSink, InferenceBroker, InferenceRequest, InferenceResponse,
    ModelCatalog, ModelId, ModelInfo, ModelKind, Temperature, ThinkingMode, ThinkingOn,
    escape_controls,
};
use serde::Deserialize;
use tokio::time;
use tokio::time::error::Elapsed;

use crate::gateway::{GatewayEndpoint, SecretString};
use crate::gateway_protocol;
use crate::pacer::{ModelPacers, estimate_prompt_tokens};
use crate::retry::{
    MAX_MODEL_RETRY_DELAY, MAX_RETRY_BODY_BYTES, classify_model_http_failure, extract_retry_delay,
    is_retryable_model_failure, model_retry_delay,
};
use crate::wire::stream::read_body_capped;

/// A client that sends inference and model-list requests to one Gateway
/// URL and implements [`InferenceBroker`].
///
/// The client usually presents the gateway's shared bearer key on every
/// request. The key is optional: by default, a gateway on the same machine
/// admits keyless loopback callers. A keyless client
/// ([`GatewayClient::keyless`]) omits the `Authorization` header entirely.
#[derive(Clone)]
pub struct GatewayClient {
    /// The HTTP client, or `None` when built with [`GatewayClient::disabled`].
    http: Option<Client>,
    base_url: String,
    /// The bearer presented on every request, or `None` to present nothing.
    key: Option<SecretString>,
    /// Longest wait for the response headers, and then for each next body
    /// chunk; a stream that keeps arriving is never cut off.
    receive_timeout: Duration,
    /// Byte ceiling enforced on a response body before it is decoded.
    max_response_bytes: u64,
    /// Shared per-model adaptive rate-limit pacers across clones of this client.
    pacers: Arc<ModelPacers>,
}

/// Default longest wait for the next receive.
pub(crate) const DEFAULT_RECEIVE_TIMEOUT: Duration = Duration::from_secs(120);
/// Default response-body ceiling.
pub(crate) const DEFAULT_MAX_RESPONSE_BYTES: u64 = 16 * 1024 * 1024;
/// Maximum escaped characters kept from a non-success response body.
pub(crate) const MAX_ERROR_BODY_CHARS: usize = 2000;

/// Wire shape of one entry from gateway `GET /v1/models`.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct ModelsListEntry {
    pub(crate) id: String,
    #[serde(default)]
    pub(crate) kind: Option<ModelKind>,
    #[serde(default)]
    pub(crate) description: String,
    #[serde(default)]
    pub(crate) context: Option<u32>,
    #[serde(default)]
    pub(crate) thinking: Option<ThinkingMode>,
    #[serde(default)]
    pub(crate) provider: Option<String>,
    #[serde(default)]
    pub(crate) max_output: Option<u32>,
    #[serde(default)]
    pub(crate) default_temperature: Option<f64>,
    #[serde(default)]
    pub(crate) images: Option<bool>,
    #[serde(default)]
    pub(crate) parallel_tool_calls: Option<bool>,
    #[serde(default, alias = "reasoning_effort_levels")]
    pub(crate) effort_levels: Option<Vec<String>>,
    #[serde(default, alias = "default_reasoning_effort")]
    pub(crate) default_effort: Option<String>,
    #[serde(default)]
    pub(crate) adaptive_thinking: Option<bool>,
    #[serde(default)]
    pub(crate) voices: Vec<String>,
    #[serde(default)]
    controls: Option<serde_json::Map<String, serde_json::Value>>,
}

/// Wire shape of gateway `GET /v1/models`.
#[derive(Debug, Deserialize)]
pub(crate) struct ModelsListResponse {
    pub(crate) data: Vec<ModelsListEntry>,
}

/// A send or read that failed: `Timeout` when `error` was a timeout and
/// `Transport` otherwise, with `error` appended to the message as its cause.
#[expect(
    clippy::needless_pass_by_value,
    reason = "a `map_err` adapter takes the error by value"
)]
pub(crate) fn from_reqwest(error: reqwest::Error) -> Error {
    let code = if error.is_timeout() {
        ErrorCode::Timeout
    } else {
        ErrorCode::Transport
    };
    Error::phrased(code).with_cause(&error)
}

/// A receive deadline that elapsed: a `Timeout` with the elapsed error
/// appended to the message as its cause.
#[expect(
    clippy::needless_pass_by_value,
    reason = "a `map_err` adapter takes the error by value"
)]
pub(crate) fn from_elapsed(error: Elapsed) -> Error {
    Error::phrased(ErrorCode::Timeout).with_cause(&error)
}

/// Builds a `MalformedResponse` failure with `specific` in both message and
/// prose, and appends bounded, control-escaped provider `detail` to the
/// message after `: ` so provider text never reaches the model.
pub(crate) fn malformed_detail(specific: &str, detail: &str) -> Error {
    Error::malformed(specific).with_detail(&escape_controls(detail, MAX_ERROR_BODY_CHARS))
}

/// Applies the optional catalog metadata fields from `entry` onto `info`,
/// rejecting a zero `max_output` or an out-of-range `default_temperature`.
pub(crate) fn apply_entry_metadata(
    mut info: ModelInfo,
    entry: ModelsListEntry,
) -> Result<ModelInfo, Error> {
    let max_output = match entry.max_output {
        None => None,
        Some(raw) => Some(NonZeroU32::new(raw).ok_or_else(|| {
            malformed_detail("a model declares a zero-token max_output", info.id().name())
        })?),
    };
    let default_temperature = match entry.default_temperature {
        None => None,
        Some(raw) => Some(Temperature::new(raw).map_err(|_| {
            malformed_detail(
                "a model declares an invalid default_temperature",
                info.id().name(),
            )
        })?),
    };
    info.kind = entry.kind.or(info.kind);
    info.thinking = entry.thinking.or(info.thinking);
    info.max_output = max_output.or(info.max_output);
    info.default_temperature = default_temperature.or(info.default_temperature);
    info.images = entry.images.unwrap_or(info.images);
    info.parallel_tool_calls = entry
        .parallel_tool_calls
        .unwrap_or(info.parallel_tool_calls);
    if let Some(levels) = entry.effort_levels {
        info.effort_levels = levels;
        if info.effort_levels.is_empty() {
            info.default_effort = None;
        }
    }
    info.adaptive_thinking = entry.adaptive_thinking.unwrap_or(info.adaptive_thinking);
    info.voices = entry.voices;
    if let Some(controls) = entry.controls {
        // Preserve pinned fields when a deployment advertises only one limit.
        let mut merged = serde_json::to_value(&info.controls)
            .map_err(|err| Error::invalid_request("invalid model controls").with_cause(&err))?;
        if let Some(fields) = merged.as_object_mut() {
            fields.extend(controls);
        }
        info.controls = serde_json::from_value(merged)
            .map_err(|_| malformed_detail("a model declares invalid controls", info.id().name()))?;
    }
    if let Some(provider) = entry.provider {
        info = info.with_provider(provider);
    }
    if let Some(default_effort) = entry.default_effort {
        info = info.with_default_effort(default_effort);
    }
    normalize_levels(&mut info);
    Ok(info)
}

/// Off is a mode, not the lowest active effort. Retain the declared order
/// for provider-specific level names with no portable ordering.
pub(crate) fn normalize_levels(info: &mut ModelInfo) {
    if info.thinking == Some(ThinkingMode::Never) {
        info.adaptive_thinking = false;
        info.controls.budget_range = None;
        info.controls.budget_below_max_tokens = false;
        info.controls.effort_with_budget = false;
        info.controls.thinking_on = ThinkingOn::Enabled;
        info.controls.default_thinking = None;
        if !info.controls.effort_when_off {
            info.effort_levels.clear();
            info.default_effort = None;
        }
    }
    let levels = &mut info.effort_levels;
    levels.retain(|name| !matches!(name.as_str(), "" | "none" | "off" | "lowest" | "highest"));
    let order = ["minimal", "low", "medium", "high", "xhigh", "max"];
    if levels.iter().all(|name| order.contains(&name.as_str())) {
        levels.sort_by_key(|name| order.iter().position(|key| key == name));
    }
    levels.dedup();
    if let Some(name) = &info.default_effort {
        if matches!(name.as_str(), "none" | "off") {
            info.controls.default_thinking = Some(false);
            info.default_effort = None;
        } else if !levels.contains(name) {
            info.default_effort = None;
        }
    }
}

/// Builds the Engine's [`ModelCatalog`] from the entries the server returned.
///
/// An entry with no context window is skipped, because it is not an inference
/// model. A zero window is refused. An entry that has a window and no thinking
/// mode is refused.
pub(crate) fn catalog_from_entries(entries: Vec<ModelsListEntry>) -> Result<ModelCatalog, Error> {
    let mut infos = Vec::with_capacity(entries.len());
    for entry in entries {
        let Some(context) = entry.context else {
            continue;
        };
        let id = ModelId::gateway(&entry.id).map_err(|error| {
            Error::malformed("model catalog entry has an invalid id").with_cause(&error)
        })?;
        let context = NonZeroU32::new(context).ok_or_else(|| {
            malformed_detail("a model declares a zero-token context window", id.name())
        })?;
        let thinking = entry.thinking.ok_or_else(|| {
            malformed_detail(
                "a model declares a context window but no thinking mode",
                id.name(),
            )
        })?;
        let info = ModelInfo::new(id, entry.description.clone(), context, thinking);
        infos.push(apply_entry_metadata(info, entry)?);
    }
    // lint-allow(flattened-error): malformed_detail bounds and control-escapes untrusted catalog text outside model prose
    ModelCatalog::new(infos).map_err(|error| {
        malformed_detail(
            "gateway returned an inconsistent model catalog",
            &error.to_string(),
        )
    })
}

impl fmt::Debug for GatewayClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // The bearer key is a credential and must never appear in Debug output,
        // logs, or panic messages. It is redacted to a fixed marker regardless of
        // whether one is set, so no length or presence signal leaks either.
        f.debug_struct("GatewayClient")
            .field("base_url", &self.base_url)
            .field("key", &"<redacted>")
            .finish_non_exhaustive()
    }
}

impl GatewayClient {
    /// Builds a client that sends requests to `endpoint` with `key` as the
    /// bearer key.
    ///
    /// The endpoint is a validated [`GatewayEndpoint`], and the key is a
    /// [`SecretString`], which keeps it redacted. [`Gateway::client`](crate::Gateway::client)
    /// builds its client this way when the Gateway has a key.
    #[must_use]
    pub fn new(endpoint: GatewayEndpoint, key: SecretString) -> GatewayClient {
        GatewayClient::http(endpoint, Some(key))
    }

    /// Builds a client whose requests omit the `Authorization` header that
    /// carries the bearer key.
    ///
    /// This client suits a gateway on the same machine, because such a
    /// gateway trusts keyless loopback callers, unless its operator set
    /// `trust_loopback = false`. On a shared machine, that trust also covers
    /// every other OS account there. Against any other gateway, the requests
    /// fail with an `Unavailable` error when the gateway answers 401.
    ///
    /// This constructor accepts an endpoint with any host, so the caller
    /// decides when a keyless client is appropriate.
    /// [`Gateway::find_env`](crate::Gateway::find_env) decides by
    /// [`GatewayEndpoint::is_loopback`].
    #[must_use]
    pub fn keyless(endpoint: GatewayEndpoint) -> GatewayClient {
        GatewayClient::http(endpoint, None)
    }

    fn http(endpoint: GatewayEndpoint, key: Option<SecretString>) -> GatewayClient {
        GatewayClient {
            http: Some(Client::new()),
            base_url: endpoint.into(),
            key,
            receive_timeout: DEFAULT_RECEIVE_TIMEOUT,
            max_response_bytes: DEFAULT_MAX_RESPONSE_BYTES,
            pacers: Arc::new(ModelPacers::default()),
        }
    }

    /// Builds an offline client, for execution paths that must stay
    /// hermetic.
    ///
    /// Any attempted model call fails with an [`Error`] with code
    /// `Unavailable`. The client reads no gateway configuration and sends no
    /// HTTP request.
    #[must_use]
    pub fn disabled() -> GatewayClient {
        GatewayClient {
            http: None,
            base_url: String::new(),
            key: None,
            receive_timeout: DEFAULT_RECEIVE_TIMEOUT,
            max_response_bytes: DEFAULT_MAX_RESPONSE_BYTES,
            pacers: Arc::new(ModelPacers::default()),
        }
    }

    /// Applies the client's request limits: a timeout for each receive and
    /// a cap on the response size.
    ///
    /// `receive_timeout` is the longest a completion request waits for its
    /// response headers, and then for each next body chunk. Every chunk that
    /// arrives restarts the wait. A long stream that keeps arriving
    /// completes, and a stream that stalls fails as a timeout.
    ///
    /// The client refuses the response body as soon as it would exceed
    /// `max_response_bytes`, before any UTF-8 or JSON decoding runs.
    #[must_use]
    pub fn with_request_limits(
        mut self,
        receive_timeout: Duration,
        max_response_bytes: NonZeroU64,
    ) -> GatewayClient {
        self.receive_timeout = receive_timeout;
        self.max_response_bytes = max_response_bytes.get();
        self
    }

    /// Fetches the raw `/models` entries from the server.
    async fn fetch_raw_models(&self) -> Result<Vec<ModelsListEntry>, Error> {
        let Some(http) = &self.http else {
            return Err(Error::unavailable());
        };
        let url = format!("{}/models", self.base_url);
        let timeout = self.receive_timeout;
        let mut response = {
            let mut attempt = 0;
            loop {
                let mut request = http.get(&url);
                if let Some(key) = &self.key {
                    request = request.bearer_auth(key.expose_secret());
                }
                let mut response = time::timeout(timeout, request.send())
                    .await
                    .map_err(from_elapsed)?
                    .map_err(from_reqwest)?;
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
                        .map_err(from_reqwest)?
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
        let body = read_body_capped(
            async move || {
                time::timeout(timeout, response.chunk())
                    .await
                    .map_err(from_elapsed)?
                    .map_err(from_reqwest)
            },
            content_length,
            self.max_response_bytes,
            "model list body",
        )
        .await?;
        let list: ModelsListResponse = serde_json::from_slice(&body).map_err(|error| {
            Error::malformed("model list response was not valid JSON").with_cause(&error)
        })?;
        Ok(list.data)
    }

    /// Fetches the model list from the server's `/models` endpoint.
    ///
    /// Every entry the server lists comes back as a [`ModelInfo`], including
    /// entries with no context window or thinking mode, which a stock
    /// OpenAI-compatible server omits.
    ///
    /// # Errors
    /// Returns an [`Error`] with code:
    /// - `Unavailable` when this client was built with [`GatewayClient::disabled`],
    ///   or when the server answers 401 or 403;
    /// - `Transport` or `Timeout` when the HTTP request or a response read fails;
    /// - the code the classifier picks when the server returns a status outside
    ///   the 2xx range;
    /// - `MalformedResponse` when the body is not a valid model list, an entry
    ///   has an invalid model id, or an entry declares a zero-token context
    ///   window.
    pub async fn fetch_models(&self) -> Result<Vec<ModelInfo>, Error> {
        let entries = self.fetch_raw_models().await?;
        let mut models = Vec::with_capacity(entries.len());
        for entry in entries {
            let id = ModelId::gateway(&entry.id).map_err(|error| {
                Error::malformed("model catalog entry has an invalid id").with_cause(&error)
            })?;
            let context = match entry.context {
                None => None,
                Some(raw) => Some(NonZeroU32::new(raw).ok_or_else(|| {
                    malformed_detail("a model declares a zero-token context window", id.name())
                })?),
            };
            let info = ModelInfo::new(id, entry.description.clone(), context, entry.thinking);
            models.push(apply_entry_metadata(info, entry)?);
        }
        Ok(models)
    }

    async fn send_turn(
        &self,
        request: InferenceRequest,
        on_event: Option<EventSink>,
    ) -> Result<InferenceResponse, Error> {
        let Some(http) = &self.http else {
            return Err(Error::unavailable());
        };
        let body_bytes = Bytes::from(gateway_protocol::encode_request(&request)?);
        let model = Arc::<str>::from(request.model().name());
        drop(request);
        let est_prompt_tokens = estimate_prompt_tokens(body_bytes.len());
        let pacer = self.pacers.get(Arc::clone(&model));
        let url = format!("{}/infer", self.base_url);
        let timeout = self.receive_timeout;
        let (mut response, started, mut permit) = {
            let mut attempt = 0;
            loop {
                let mut permit = pacer.acquire(est_prompt_tokens).await;
                let started = Instant::now();
                // No reqwest `.timeout`: it caps the whole request including the
                // body, which would cut off a long stream that is still arriving.
                // The timeout bounds the headers here and each chunk receive below.
                let mut request = http
                    .post(&url)
                    .header(reqwest::header::ACCEPT, "text/event-stream")
                    .header(reqwest::header::CONTENT_TYPE, "application/json")
                    .body(body_bytes.clone());
                if let Some(key) = &self.key {
                    request = request.bearer_auth(key.expose_secret());
                }
                let mut response = time::timeout(timeout, request.send())
                    .await
                    .map_err(from_elapsed)?
                    .map_err(from_reqwest)?;

                let status = response.status();
                if status.is_success() {
                    permit.note_headers_received(response.headers());
                    break (response, started, permit);
                }

                let headers = response.headers().clone();
                let busy = matches!(status.as_u16(), 429 | 503 | 529);
                if busy && let Some(delay) = extract_retry_delay(&headers, &[]) {
                    permit.note_retry_after(delay);
                }
                let content_length = response.content_length();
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
                // F5: classify against up to 64 KiB of raw UTF-8, while
                // keeping the diagnostic detail bounded and control-escaped so
                // a hostile payload cannot forge log lines or leak into prose.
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

        let next_chunk = async move || {
            time::timeout(timeout, response.chunk())
                .await
                .map_err(from_elapsed)?
                .map_err(from_reqwest)
        };

        // An accepted stream can already have exposed previews. A failure
        // belongs to this turn, even if the Gateway reports throttling.
        let result = gateway_protocol::read_stream(
            next_chunk,
            &body_bytes,
            &model,
            self.max_response_bytes,
            on_event,
            started,
        )
        .await;
        if let Ok(completion) = &result {
            permit.reconcile_completion(completion);
        }
        result
    }
}

impl InferenceBroker for GatewayClient {
    fn models(&self) -> BoxFuture<'static, Result<ModelCatalog, Error>> {
        let client = self.clone();
        Box::pin(async move {
            let entries = client.fetch_raw_models().await?;
            catalog_from_entries(entries)
        })
    }

    fn supports_streaming(&self) -> bool {
        true
    }

    fn infer(
        &self,
        request: InferenceRequest,
        on_event: Option<EventSink>,
    ) -> BoxFuture<'static, Result<InferenceResponse, Error>> {
        let client = self.clone();
        Box::pin(async move { client.send_turn(request, on_event).await })
    }
}

#[cfg(test)]
pub(crate) mod tests;
