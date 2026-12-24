//! The HTTP transport: the gateway client, catalog fetching, and bounded SSE
//! response reading.
//!
//! The request body, the stream reassembly, and the read loop that applies
//! the byte cap and measures the timing are the shared wire code in
//! `wire` and `runvil-types`; this file owns only what touches the wire:
//! sending, the per-receive timeout, the chunk closure, and the clock the read
//! loop is handed.

use std::fmt;
use std::num::{NonZeroU32, NonZeroU64};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use reqwest::Client;
use runvil_types::{
    BoxFuture, Completion, CompletionOptions, Delta, Error, ErrorCode, InferenceBroker, Message,
    ModelBinding, ModelCatalog, ModelId, ModelInfo, ModelKind, PieceSink, Round, Temperature,
    ThinkingMode, ToolInfo, build_request_body, escape_controls,
};
use serde::{Deserialize, Serialize};
use tokio::time;
use tokio::time::error::Elapsed;

use crate::gateway::{GatewayEndpoint, SecretString};
use crate::pacer::{ModelPacers, estimate_prompt_tokens};
use crate::retry::{
    MAX_MODEL_RETRY_DELAY, MAX_RETRY_BODY_BYTES, classify_model_http_failure, extract_retry_delay,
    is_retryable_model_failure, model_retry_delay,
};
use crate::wire::stream::{read_body_capped, read_completion_stream};

/// Alias for [`GatewayClient`], matching the Harness inference-broker name.
pub type GatewayBroker = GatewayClient;

/// A client that sends chat-completion and model-list requests to one gateway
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
#[derive(Debug, Deserialize)]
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
    pub(crate) images: bool,
    #[serde(default)]
    pub(crate) parallel_tool_calls: bool,
    #[serde(default)]
    pub(crate) effort_levels: Vec<String>,
    #[serde(default)]
    pub(crate) default_effort: Option<String>,
    #[serde(default)]
    pub(crate) adaptive_thinking: bool,
    #[serde(default)]
    pub(crate) voices: Vec<String>,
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
    info = info
        .with_kind(entry.kind)
        .with_max_output(max_output)
        .with_default_temperature(default_temperature)
        .with_images(entry.images)
        .with_parallel_tool_calls(entry.parallel_tool_calls)
        .with_effort_levels(entry.effort_levels)
        .with_adaptive_thinking(entry.adaptive_thinking)
        .with_voices(entry.voices);
    if let Some(provider) = entry.provider {
        info = info.with_provider(provider);
    }
    if let Some(default_effort) = entry.default_effort {
        info = info.with_default_effort(default_effort);
    }
    Ok(info)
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

    /// Sends a list of messages to the gateway and returns the model's
    /// [`Completion`].
    ///
    /// `messages` is a slice of anything that serde writes as a
    /// chat-completions message. The client checks only that the slice writes
    /// as an array of objects that each have a string `role`.
    ///
    /// The request always streams. It asks for server-sent events (SSE) and
    /// sets `stream_options.include_usage`, so the stream ends with a
    /// summary chunk that reports token usage. The client reassembles the
    /// streamed fragments into the body a buffered chat completion response
    /// would carry. It calls `on_delta` with each text or reasoning
    /// fragment, as a [`Delta`], as soon as the fragment arrives. A
    /// caller that ignores the fragments passes an empty closure.
    ///
    /// The returned [`Completion`] holds the reassembled turn, the usage and
    /// backend timings parsed from the stream, and a
    /// [`ClientTiming`](crate::ClientTiming) measured on this client's own
    /// clock: time to first token, mean inter-token latency, and end-to-end
    /// time.
    ///
    /// When `tools` is `Some` and holds at least one tool, the request
    /// carries a `tools` array with one `OpenAI` function tool per tool:
    /// an object whose `type` is `function` and whose `function` holds the
    /// tool's name, description, and parameters. The request also sets
    /// `tool_choice` to `auto`. Passing `None` or an empty slice omits the
    /// `tools` field, so the request is a plain chat completion.
    ///
    /// The request names the model that `options` names, and the returned
    /// completion is labeled with that name, whatever name the response gave.
    /// The optional `temperature`, `max_tokens`, and `thinking` settings in
    /// `options` extend the request when present.
    ///
    /// # Errors
    /// Returns an [`Error`] whose [`code`](Error::code) is always one of the
    /// following:
    /// - `Unavailable` when this client was built with [`GatewayClient::disabled`],
    ///   or when the gateway answers 401 or 403.
    /// - `InvalidValue` when `messages` does not write as an array of
    ///   objects that each have a string `role`.
    /// - `ToolSchemaInvalid` when a tool in a non-empty `tools` slice has an
    ///   invalid effective wire name, a non-object `input_schema`, or a
    ///   duplicate effective wire name.
    /// - `Timeout` when the request timeout elapses before the response
    ///   headers or the next body chunk arrive.
    /// - `Transport` on any other transport failure, such as a failed
    ///   connection, or when the stream carries a mid-stream error envelope
    ///   that names no known cause.
    /// - `ContextOverflow`, `RateLimited`, `QuotaExhausted`, `Overloaded`,
    ///   `Refused`, `ServerError`, or `Rejected` when the gateway answers
    ///   with a status outside the 2xx range.
    /// - `MalformedResponse` when the stream exceeds the response size cap,
    ///   a chunk fails to parse as usable JSON (a JSON decode error is kept
    ///   in the error's message), or the stream ends before the `[DONE]`
    ///   sentinel. It is also the code when a `length` or `content_filter`
    ///   finish reason cuts off a batch of tool calls, because partial
    ///   arguments must not run.
    /// - `EmptyReply` when the turn has zero tool calls and blank text.
    pub async fn complete<M: Serialize + Sync>(
        &self,
        messages: &[M],
        tools: Option<&[Arc<ToolInfo>]>,
        options: &CompletionOptions,
        on_delta: impl Fn(Delta),
    ) -> Result<Completion, Error> {
        let Some(http) = &self.http else {
            return Err(Error::unavailable());
        };
        let request_body = build_request_body(messages, tools, options)?;
        let body_bytes = Bytes::from(serde_json::to_vec(&request_body).map_err(|err| {
            Error::specific(
                ErrorCode::InvalidValue,
                "failed to serialize chat request body",
            )
            .with_cause(&err)
        })?);
        let est_prompt_tokens = estimate_prompt_tokens(body_bytes.len());
        let pacer = self.pacers.for_model(options.model());

        let url = format!("{}/chat/completions", self.base_url);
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
                if matches!(status.as_u16(), 429 | 503 | 529)
                    || matches!(error.code, ErrorCode::RateLimited | ErrorCode::Overloaded)
                {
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

        // The byte cap, the `[DONE]` rule, the truncation rule, the strict
        // turn normalizer, and the timing arithmetic all run inside the
        // shared read loop: one rule set for every transport. This client
        // contributes the chunks and the clock.
        let result = read_completion_stream(
            next_chunk,
            request_body,
            self.max_response_bytes,
            on_delta,
            started,
            Instant::now,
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
            let tools = (!tools.is_empty()).then_some(tools.as_slice());
            let on_delta = move |delta: Delta| {
                if let Some(sink) = on_piece.as_ref() {
                    sink(delta);
                }
            };
            client
                .complete(&messages, tools, &options, on_delta)
                .await
                .map(Box::new)
        })
    }
}

#[cfg(test)]
pub(crate) mod tests;
