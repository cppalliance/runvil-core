//! Provider endpoint client and configured model handles speaking OpenAI,
//! Anthropic Messages, and Google Gemini dialects.
//!
//! [`Client`] owns endpoint authentication, HTTP connections, pacing and model
//! discovery. [`Model`] binds one model identity and its deployment settings
//! and implements [`InferenceBroker`].

use std::collections::HashSet;
use std::fmt;
use std::future::IntoFuture;
use std::num::{NonZeroU32, NonZeroU64};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use bytes::Bytes;
use host_providers::{
    BaseUrl, Dialect, Endpoint, NativeStream, ProviderSpec, apply_profile, gemini_address,
    provider_by_name, resolve_model_slug,
};
use reqwest::{Client as HttpClient, RequestBuilder};
use runvil_context::{
    InferenceBroker, InferenceRequest, InferenceResponse, Projection, SharedItem,
    estimate_wire_tokens,
};
use runvil_types::{
    BoxFuture, ClientTimings, ContextWindowLayout, Error, ErrorCode, ErrorFact, InferenceOptions,
    ModelCatalog, ModelDescriptor, ModelId, ModelWorkload, SecretString, StreamBlockKind,
    StreamEvent, StreamEventSink, ThinkingActivation, ThinkingSupport, ToolOffer,
    classify_http_failure, with_fact,
};
use serde::Deserialize;
use serde_json::Value;
use tokio::time;

use crate::broker::resolve_endpoint_model;
use crate::pacer::{PacerPermit, TokenRatePacer};
use crate::pool::BrokerPool;
use crate::retry::{
    MAX_RETRY_BODY_BYTES, RejectionHeaders, classify_model_http_failure,
    is_retryable_model_failure, model_retry_delay,
};
use crate::transport::{
    MAX_ERROR_BODY_CHARS, ModelsListEntry, apply_entry_metadata, from_elapsed, from_reqwest,
    malformed_detail, normalize_levels,
};
use crate::wire::stream::{read_body_capped, read_completion_stream};

mod buffer;
mod probe;
use buffer::RequestBuffers;
pub use probe::{ProbeConsent, ToolProbeOutcome};

/// Anthropic API version header required by `POST /v1/messages`.
const ANTHROPIC_VERSION: &str = "2023-06-01";

pub(crate) fn local_info(endpoint: &Endpoint, id: ModelId) -> ModelDescriptor {
    let mut info = profiled_info(endpoint, id);
    info.kind.get_or_insert(ModelWorkload::Chat);
    info
}

fn profiled_info(endpoint: &Endpoint, id: ModelId) -> ModelDescriptor {
    let provider = endpoint.provider();
    let desc = format!("Direct {} model `{}`", provider.display_name, id.name());
    let mut info = ModelDescriptor::new(id, desc, None, None).with_provider(&provider.name);
    apply_profile(&provider.name, provider.dialect, &mut info);
    endpoint.apply_transport_defaults(&mut info);
    info
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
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

    pub(crate) fn is_empty(self) -> bool {
        self.context.is_none() && self.output.is_none()
    }
}

pub(crate) fn verified_info(
    endpoint: &Endpoint,
    id: &ModelId,
    info: ModelDescriptor,
) -> Result<ModelDescriptor, Error> {
    if info.id() != id {
        return Err(Error::setup(
            "provider_config",
            "deployment profile must match the selected model",
        ));
    }
    verified_descriptor(endpoint, info)
}

fn verified_descriptor(
    endpoint: &Endpoint,
    mut info: ModelDescriptor,
) -> Result<ModelDescriptor, Error> {
    if info.kind().is_some_and(|kind| kind != ModelWorkload::Chat) {
        return Err(Error::setup(
            "provider_config",
            "selected model does not support chat",
        ));
    }
    endpoint.validate_model_info(&info)?;
    info.provider = Some(endpoint.provider().name.clone());
    info.kind.get_or_insert(ModelWorkload::Chat);
    endpoint.apply_transport_defaults(&mut info);
    Ok(info)
}

fn effective_info(base: &Arc<ModelDescriptor>, limits: ModelLimits) -> Arc<ModelDescriptor> {
    if limits.is_empty() {
        return Arc::clone(base);
    }
    let mut info = (**base).clone();
    limits.apply(&mut info);
    Arc::new(info)
}

#[derive(Clone)]
pub(crate) struct ModelConfig {
    base: Arc<ModelDescriptor>,
    limits: ModelLimits,
    effective: Arc<ModelDescriptor>,
}

impl PartialEq for ModelConfig {
    fn eq(&self, other: &Self) -> bool {
        // `effective` is derived strictly from `base` and `limits`.
        self.base == other.base && self.limits == other.limits
    }
}

impl Eq for ModelConfig {}

impl ModelConfig {
    pub(crate) fn from_base(base: Arc<ModelDescriptor>) -> Self {
        let effective = Arc::clone(&base);
        Self {
            base,
            limits: ModelLimits::default(),
            effective,
        }
    }

    pub(crate) fn local(endpoint: &Endpoint, id: ModelId) -> Self {
        Self::from_base(Arc::new(local_info(endpoint, id)))
    }

    pub(crate) fn verified(
        endpoint: &Endpoint,
        id: &ModelId,
        info: ModelDescriptor,
    ) -> Result<Self, Error> {
        Ok(Self::from_base(Arc::new(verified_info(
            endpoint, id, info,
        )?)))
    }

    pub(crate) fn effective(&self) -> &ModelDescriptor {
        &self.effective
    }

    pub(crate) fn effective_arc(&self) -> &Arc<ModelDescriptor> {
        &self.effective
    }

    pub(crate) fn with_verified_info(
        &self,
        endpoint: &Endpoint,
        id: &ModelId,
        info: ModelDescriptor,
    ) -> Result<Self, Error> {
        let base = Arc::new(verified_info(endpoint, id, info)?);
        Ok(Self::recompute(base, self.limits))
    }

    pub(crate) fn with_context_window(&self, context: NonZeroU32) -> Self {
        let mut limits = self.limits;
        limits.context = Some(context);
        Self::recompute(Arc::clone(&self.base), limits)
    }

    pub(crate) fn with_max_output(&self, output: NonZeroU32) -> Self {
        let mut limits = self.limits;
        limits.output = Some(output);
        Self::recompute(Arc::clone(&self.base), limits)
    }

    pub(crate) fn with_overrides(
        &self,
        endpoint: &Endpoint,
        id: &ModelId,
        profile: Option<&ModelDescriptor>,
        extra: Option<ModelLimits>,
    ) -> Result<Self, Error> {
        if profile.is_none() && extra.is_none() {
            return Ok(self.clone());
        }
        let base = match profile {
            Some(info) => Arc::new(verified_info(endpoint, id, info.clone())?),
            None => Arc::clone(&self.base),
        };
        let mut limits = self.limits;
        if let Some(extra) = extra {
            if extra.context.is_some() {
                limits.context = extra.context;
            }
            if extra.output.is_some() {
                limits.output = extra.output;
            }
        }
        Ok(Self::recompute(base, limits))
    }

    fn recompute(base: Arc<ModelDescriptor>, limits: ModelLimits) -> Self {
        let effective = effective_info(&base, limits);
        Self {
            base,
            limits,
            effective,
        }
    }
}

/// An HTTP client bound to one provider [`Endpoint`].
///
/// Use [`Client::fetch_models`] or [`Client::fetch_route_models`] to list
/// available deployments without inventing a model name, then call
/// [`Client::model`] or [`Client::model_from_info`] to build lightweight
/// [`Model`] handles sharing this client's connections and rate limiter.
/// Clones and models on this endpoint reuse one request buffer for up to
/// 30 seconds after an upload finishes.
#[derive(Clone)]
pub struct Client {
    http: HttpClient,
    endpoint: Endpoint,
    receive_timeout: Duration,
    max_response_bytes: u64,
    pacer: Arc<TokenRatePacer>,
    buffers: RequestBuffers,
}

impl fmt::Debug for Client {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Client")
            .field("endpoint", &self.endpoint.id())
            .finish_non_exhaustive()
    }
}

impl Client {
    /// Creates a standalone client for `endpoint` using its own HTTP pool and
    /// rate limiter. To share connections and cooldowns across clients and
    /// brokers, use [`BrokerPool::client`].
    ///
    /// # Errors
    /// Returns [`Error`] if HTTP client initialization fails or the endpoint
    /// URL cannot be mapped to a quota key.
    pub fn new(endpoint: Endpoint) -> Result<Self, Error> {
        BrokerPool::default().client(endpoint)
    }

    pub(crate) fn from_transport(
        endpoint: Endpoint,
        http: HttpClient,
        pacer: Arc<TokenRatePacer>,
        limits: (Duration, u64),
    ) -> Self {
        Self {
            http,
            endpoint,
            receive_timeout: limits.0,
            max_response_bytes: limits.1,
            pacer,
            buffers: RequestBuffers::default(),
        }
    }

    fn with_same_transport(&self, endpoint: Endpoint) -> Self {
        Self::from_transport(
            endpoint,
            self.http.clone(),
            Arc::clone(&self.pacer),
            self.request_limits(),
        )
    }

    /// Overrides the per-receive timeout and response byte ceiling for model
    /// listings and as the default for new [`Model`] handles created from this
    /// client.
    #[must_use]
    pub fn with_request_limits(
        mut self,
        receive_timeout: Duration,
        max_response_bytes: NonZeroU64,
    ) -> Self {
        self.receive_timeout = receive_timeout;
        self.max_response_bytes = max_response_bytes.get();
        self
    }

    pub(crate) fn request_limits(&self) -> (Duration, u64) {
        (self.receive_timeout, self.max_response_bytes)
    }

    /// Shares `other`'s adaptive rate-limit pacer and HTTP connection pool
    /// while preserving this client's endpoint, credentials and request limits.
    #[must_use]
    pub fn share_pacer_from(mut self, other: &Client) -> Self {
        self.pacer = Arc::clone(&other.pacer);
        self.http = other.http.clone();
        self
    }

    /// Selects an upstream model on this endpoint using built-in defaults.
    ///
    /// `name` is the exact identifier sent to the server, including embedded
    /// slashes such as `"anthropic/claude-sonnet-4-6"` on OpenRouter.
    /// Inspect [`Model::model_info`] even for unavailable or non-chat entries.
    /// Inference rejects those entries before sending a request.
    ///
    /// # Errors
    /// Returns [`ErrorCode::InvalidValue`] if `name` is blank or contains
    /// control characters.
    pub fn model(&self, name: impl Into<String>) -> Result<Model, Error> {
        let id = ModelId::new(self.endpoint.id(), name)?;
        Ok(Model::from_parts(
            self.clone(),
            ModelConfig::local(&self.endpoint, id),
            None,
        ))
    }

    /// Selects a chat model using a verified [`ModelDescriptor`], such as an
    /// entry returned by [`Self::fetch_models`] or [`Self::fetch_route_models`].
    ///
    /// For built-in OpenAI route discovery, an `openai-responses` descriptor
    /// reuses this client's address, credential, connections and rate limiter
    /// through [`Endpoint::responses_sibling`].
    ///
    /// # Errors
    /// Rejects non-chat models, mismatched endpoints or providers, and
    /// incompatible template settings before contacting the server.
    pub fn model_from_info(&self, info: ModelDescriptor) -> Result<Model, Error> {
        if info.kind().is_some_and(|kind| kind != ModelWorkload::Chat) {
            return Err(Error::setup(
                "provider_config",
                "selected model does not support chat",
            ));
        }
        let client = if info.id().server() == self.endpoint.id() {
            self.clone()
        } else if let Some(sibling) = self.endpoint.responses_sibling()
            && info.id().server() == sibling.id()
        {
            self.with_same_transport(sibling)
        } else {
            return Err(Error::setup(
                "provider_config",
                "deployment profile must match the endpoint and provider",
            ));
        };
        let verified = verified_descriptor(&client.endpoint, info)?;
        Ok(Model::from_parts(
            client,
            ModelConfig::from_base(Arc::new(verified)),
            None,
        ))
    }

    /// Fetches `/models` and scopes each model ID under this endpoint's ID.
    /// Reported fields override pinned facts. Existing [`Model`] handles keep
    /// their current descriptors; install an updated entry with
    /// [`Self::model_from_info`] or [`Model::with_model_info`].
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
        let mut seen_cursors = HashSet::new();
        let mut seen_ids = HashSet::new();
        let mut all_models = Vec::new();
        let mut completed = false;
        for _ in 0..MAX_PAGES {
            let body = self.fetch_models_page(&url, cursor.as_deref()).await?;
            let (page_models, next_cursor) = parse_direct_models_body(&self.endpoint, &body)?;
            push_unique_models(&mut all_models, &mut seen_ids, page_models)?;
            if let Some(route) = &sibling {
                let (sibling_models, _) = parse_direct_models_body(route, &body)?;
                push_unique_models(&mut all_models, &mut seen_ids, sibling_models)?;
            }
            if let Some(next) = next_cursor {
                if !seen_cursors.insert(next.clone()) {
                    return Err(Error::malformed(
                        "model list pagination repeated a continuation token",
                    ));
                }
                cursor = Some(next);
            } else {
                completed = true;
                break;
            }
        }
        if !completed {
            return Err(Error::malformed(format!(
                "model list exceeded {MAX_PAGES} pages with more results remaining"
            )));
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
                if matches!(status.as_u16(), 401 | 403) {
                    return Err(provider_rejection_error(
                        status.as_u16(),
                        &self.endpoint,
                        None,
                    ));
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
}

/// Input accepted by [`Model::infer`]: a single prompt or conversation history.
#[derive(Debug)]
pub enum InferInput<'a> {
    /// A single borrowed user prompt.
    Text(&'a str),
    /// A single owned user prompt.
    OwnedText(String),
    /// Borrowed conversation history.
    Messages(&'a [SharedItem]),
    /// Owned conversation history.
    OwnedMessages(Vec<SharedItem>),
}

impl<'a> From<&'a str> for InferInput<'a> {
    fn from(text: &'a str) -> Self {
        Self::Text(text)
    }
}

impl<'a> From<&'a String> for InferInput<'a> {
    fn from(text: &'a String) -> Self {
        Self::Text(text.as_str())
    }
}

impl From<String> for InferInput<'_> {
    fn from(text: String) -> Self {
        Self::OwnedText(text)
    }
}

impl<'a> From<&'a Projection> for InferInput<'a> {
    fn from(projection: &'a Projection) -> Self {
        Self::Messages(projection.as_ref())
    }
}

impl<'a> From<&'a [SharedItem]> for InferInput<'a> {
    fn from(messages: &'a [SharedItem]) -> Self {
        Self::Messages(messages)
    }
}

impl<'a> From<&'a Vec<SharedItem>> for InferInput<'a> {
    fn from(messages: &'a Vec<SharedItem>) -> Self {
        Self::Messages(messages.as_slice())
    }
}

impl<'a, const N: usize> From<&'a [SharedItem; N]> for InferInput<'a> {
    fn from(messages: &'a [SharedItem; N]) -> Self {
        Self::Messages(messages.as_slice())
    }
}

impl<'a> From<&'a Arc<[SharedItem]>> for InferInput<'a> {
    fn from(messages: &'a Arc<[SharedItem]>) -> Self {
        Self::Messages(messages.as_ref())
    }
}

impl From<Vec<SharedItem>> for InferInput<'_> {
    fn from(messages: Vec<SharedItem>) -> Self {
        Self::OwnedMessages(messages)
    }
}

/// Pending call returned by [`Model::infer`].
///
/// Awaiting it (or calling [`IntoFuture::into_future`]) validates and
/// serializes the request synchronously before returning an owned `'static`
/// future, so borrowed messages and tools can be dropped before polling.
#[must_use = "futures do nothing unless you `.await` or poll them"]
pub struct InferCall<'a> {
    model: &'a Model,
    input: InferInput<'a>,
    tools: &'a [ToolOffer],
    options: InferenceOptions,
    on_event: Option<StreamEventSink>,
}

impl fmt::Debug for InferCall<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InferCall")
            .field("model", &self.model.model_id().name())
            .field("tool_count", &self.tools.len())
            .field("has_on_event", &self.on_event.is_some())
            .finish_non_exhaustive()
    }
}

impl<'a> InferCall<'a> {
    /// Offers tools for this model turn.
    pub fn tools(mut self, tools: &'a [ToolOffer]) -> Self {
        self.tools = tools;
        self
    }

    /// Sets sampling, output and reasoning options for this turn.
    pub fn options(mut self, options: InferenceOptions) -> Self {
        self.options = options;
        self
    }

    /// Delivers live stream previews to `sink` until the turn ends or drops.
    pub fn on_event(mut self, sink: StreamEventSink) -> Self {
        self.on_event = Some(sink);
        self
    }
}

impl IntoFuture for InferCall<'_> {
    type Output = Result<InferenceResponse, Error>;
    type IntoFuture = BoxFuture<'static, Result<InferenceResponse, Error>>;

    fn into_future(self) -> Self::IntoFuture {
        let prepared = match self.input {
            InferInput::Text(text) => {
                let single = SharedItem::user(text);
                self.model
                    .prepare_parts(std::slice::from_ref(&single), self.tools, &self.options)
            }
            InferInput::OwnedText(text) => {
                let single = SharedItem::user(text);
                self.model
                    .prepare_parts(std::slice::from_ref(&single), self.tools, &self.options)
            }
            InferInput::Messages(messages) => {
                self.model
                    .prepare_parts(messages, self.tools, &self.options)
            }
            InferInput::OwnedMessages(messages) => {
                self.model
                    .prepare_parts(&messages, self.tools, &self.options)
            }
        };
        let prepared = match prepared {
            Ok(prepared) => prepared,
            Err(error) => return Box::pin(std::future::ready(Err(error))),
        };
        let client = self.model.client.clone();
        let selector = self.model.selector.clone();
        let on_event = self.on_event;
        Box::pin(async move { send_prepared(client, selector, prepared, on_event).await })
    }
}

pub(crate) struct PreparedRequest {
    model_name: String,
    url: String,
    body_bytes: Bytes,
    est_prompt_tokens: u64,
}

impl PreparedRequest {
    async fn post(&self, client: &Client, http: &HttpClient) -> Result<reqwest::Response, Error> {
        let req = client
            .with_endpoint_headers(http.post(&self.url))
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(self.body_bytes.clone());
        InferencePhase::Headers
            .receive(client.receive_timeout, req.send())
            .await
    }
}

/// One configured model handle bound to a provider [`Client`].
///
/// Clones share HTTP connections, pacing and immutable deployment metadata.
/// Implements [`InferenceBroker`] for Harness runs and provides
/// [`Model::infer`] for standalone calls.
#[derive(Clone)]
pub struct Model {
    client: Client,
    config: ModelConfig,
    selector: Option<Arc<str>>,
}

impl fmt::Debug for Model {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Model")
            .field("endpoint", &self.client.endpoint.id())
            .field("model", &self.model_id().name())
            .finish_non_exhaustive()
    }
}

impl Model {
    /// Builds a model handle from a [`ProviderSpec`], an upstream model name,
    /// and the provider's API key.
    ///
    /// # Errors
    /// Returns [`Error`] if `spec.name` is not a valid endpoint ID, `model` is
    /// blank or contains control characters, or HTTP setup fails.
    pub fn new(
        spec: &ProviderSpec,
        model: impl Into<String>,
        key: SecretString,
    ) -> Result<Self, Error> {
        Self::from_endpoint(
            Endpoint::from_provider(Arc::new(spec.clone()), Some(key))?,
            model,
        )
    }

    /// Builds a model handle from a `<provider>/<model>` slug such as
    /// `"anthropic/claude-sonnet-4-6"` and the provider's API key.
    ///
    /// # Errors
    /// Returns [`Error`] if `slug` does not name a built-in provider and
    /// non-empty upstream model, or HTTP setup fails.
    pub fn from_slug(slug: &str, key: SecretString) -> Result<Self, Error> {
        let Some((spec, upstream)) = resolve_model_slug(slug) else {
            return Err(Error::specific(
                ErrorCode::InvalidValue,
                format!("unknown direct provider model slug `{slug}`"),
            ));
        };
        let model = Self::from_endpoint(Endpoint::from_provider(spec, Some(key))?, upstream)?;
        Ok(model.with_selector(Some(Arc::from(slug))))
    }

    /// Builds a model handle targeting an explicit `base_url` and [`Dialect`],
    /// useful for custom compatible endpoints and local mocks.
    ///
    /// # Errors
    /// Returns [`Error`] for an invalid endpoint ID, model name, HTTP(S) API
    /// root, or HTTP setup failure.
    pub fn with_endpoint(
        provider: impl Into<String>,
        dialect: Dialect,
        base_url: &str,
        model: impl Into<String>,
        key: SecretString,
    ) -> Result<Self, Error> {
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

    /// Selects an upstream model on `endpoint` using a standalone [`Client`].
    ///
    /// # Errors
    /// Returns [`Error`] if `model` is blank or contains control characters, or
    /// HTTP setup fails.
    pub fn from_endpoint(endpoint: Endpoint, model: impl Into<String>) -> Result<Self, Error> {
        Client::new(endpoint)?.model(model)
    }

    /// Resolves a user-supplied `<endpoint>/<model>` selector against
    /// `endpoints` using the same rules as [`crate::Broker::builder`].
    ///
    /// # Errors
    /// Rejects unknown, ambiguous or malformed selectors, missing remote keys,
    /// and HTTP setup failures.
    pub fn resolve(endpoints: &[Endpoint], selector: &str) -> Result<Self, Error> {
        let (endpoint, id) = resolve_endpoint_model(endpoints, selector)?;
        let client = Client::new(endpoint)?;
        let config = ModelConfig::local(client.endpoint(), id);
        Ok(Self::from_parts(client, config, Some(Arc::from(selector))))
    }

    pub(crate) fn from_parts(
        client: Client,
        config: ModelConfig,
        selector: Option<Arc<str>>,
    ) -> Self {
        Self {
            client,
            config,
            selector,
        }
    }

    pub(crate) fn with_selector(mut self, selector: Option<Arc<str>>) -> Self {
        self.selector = selector;
        self
    }

    pub(crate) fn selector(&self) -> Option<&Arc<str>> {
        self.selector.as_ref()
    }

    pub(crate) fn config(&self) -> &ModelConfig {
        &self.config
    }

    pub(crate) fn request_limits(&self) -> (Duration, u64) {
        self.client.request_limits()
    }

    pub(crate) fn rebind_to_client(
        client: Client,
        config: ModelConfig,
        selector: Arc<str>,
    ) -> Self {
        Self {
            client,
            config,
            selector: Some(selector),
        }
    }

    /// Starts one model turn from prompt text or conversation history.
    ///
    /// Chain `.tools(...)`, `.options(...)` or `.on_event(...)` and `.await`
    /// the result. To call the [`InferenceBroker`] trait method with an owned
    /// [`InferenceRequest`] on a concrete `Model`, write
    /// `InferenceBroker::infer(&model, request, sink)`.
    pub fn infer<'a>(&'a self, input: impl Into<InferInput<'a>>) -> InferCall<'a> {
        InferCall {
            model: self,
            input: input.into(),
            tools: &[],
            options: InferenceOptions::default(),
            on_event: None,
        }
    }

    /// Installs a verified deployment snapshot, retaining local token caps.
    ///
    /// # Errors
    /// Rejects a different model, endpoint or provider, non-chat models, and
    /// incompatible template settings.
    pub fn with_model_info(mut self, info: ModelDescriptor) -> Result<Self, Error> {
        self.config =
            self.config
                .with_verified_info(&self.client.endpoint, self.model_id(), info)?;
        Ok(self)
    }

    /// Supplies a verified local context window or lowers a known one.
    #[must_use]
    pub fn with_context_window(mut self, context_window: NonZeroU32) -> Self {
        self.config = self.config.with_context_window(context_window);
        self
    }

    /// Supplies a local generation ceiling or lowers a known one.
    #[must_use]
    pub fn with_max_output(mut self, max_output: NonZeroU32) -> Self {
        self.config = self.config.with_max_output(max_output);
        self
    }

    /// Overrides the per-receive timeout and response byte ceiling on this
    /// handle only.
    #[must_use]
    pub fn with_request_limits(
        mut self,
        receive_timeout: Duration,
        max_response_bytes: NonZeroU64,
    ) -> Self {
        self.client = self
            .client
            .with_request_limits(receive_timeout, max_response_bytes);
        self
    }

    /// Shares `other`'s adaptive rate-limit pacer and HTTP connection pool
    /// while preserving this model's endpoint, credentials and limits.
    #[must_use]
    pub fn share_pacer_from(mut self, other: &Model) -> Self {
        self.client = self.client.share_pacer_from(&other.client);
        self
    }

    /// The configured route to the provider.
    #[must_use]
    pub fn endpoint(&self) -> &Endpoint {
        self.client.endpoint()
    }

    /// The [`ModelId`] this handle serves (`<endpoint>/<model>`).
    #[must_use]
    pub fn model_id(&self) -> &ModelId {
        self.config.effective().id()
    }

    /// The effective deployment descriptor used for validation and inference.
    #[must_use]
    pub fn model_info(&self) -> &ModelDescriptor {
        self.config.effective()
    }

    /// The canonical provider slug this handle targets.
    #[must_use]
    pub fn provider(&self) -> &str {
        self.client.provider()
    }

    /// The wire dialect this handle speaks.
    #[must_use]
    pub fn dialect(&self) -> Dialect {
        self.client.dialect()
    }

    #[cfg(test)]
    pub(crate) fn pacer(&self) -> &TokenRatePacer {
        self.client.pacer()
    }

    fn finish_prepare(&self, body_bytes: Bytes) -> Result<PreparedRequest, Error> {
        let base_url = self.client.endpoint.base_url().url();
        let url = match self.dialect() {
            Dialect::OpenAi => format!("{base_url}/chat/completions"),
            Dialect::OpenAiResponses => format!("{base_url}/responses"),
            Dialect::Anthropic => format!("{base_url}/messages"),
            Dialect::Gemini => gemini_address(base_url, self.model_id().name(), true)?,
        };
        let est_prompt_tokens = estimate_wire_tokens(body_bytes.len());
        Ok(PreparedRequest {
            model_name: self.model_id().name().to_owned(),
            url,
            body_bytes,
            est_prompt_tokens,
        })
    }

    pub(crate) fn prepare_parts(
        &self,
        messages: &[SharedItem],
        tools: &[ToolOffer],
        options: &InferenceOptions,
    ) -> Result<PreparedRequest, Error> {
        let body = self.client.buffers.encode(|out| {
            self.client.endpoint.encode_parts_into(
                self.model_info(),
                self.model_id(),
                messages,
                tools,
                options,
                out,
            )
        })?;
        self.finish_prepare(body)
    }

    pub(crate) fn prepare_request(
        &self,
        request: InferenceRequest,
    ) -> Result<PreparedRequest, Error> {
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
        let body = self.client.buffers.encode(|out| {
            self.client.endpoint.encode_request_shared_into(
                self.config.effective_arc(),
                request,
                out,
            )
        })?;
        self.finish_prepare(body)
    }

    pub(crate) fn dispatch_prepared(
        &self,
        prepared: PreparedRequest,
        on_event: Option<StreamEventSink>,
    ) -> BoxFuture<'static, Result<InferenceResponse, Error>> {
        let client = self.client.clone();
        let selector = self.selector.clone();
        Box::pin(async move { send_prepared(client, selector, prepared, on_event).await })
    }
}

pub(crate) async fn send_prepared(
    client: Client,
    selector: Option<Arc<str>>,
    prepared: PreparedRequest,
    on_event: Option<StreamEventSink>,
) -> Result<InferenceResponse, Error> {
    let est_prompt_tokens = prepared.est_prompt_tokens;
    let (mut response, started, mut permit) = {
        let mut attempt = 0;
        loop {
            let mut permit = client.pacer.acquire(est_prompt_tokens).await;
            let started = Instant::now();
            let response = prepared.post(&client, &client.http).await?;

            let status = response.status();
            if status.is_success() {
                permit.note_headers_received(response.headers());
                break (response, started, permit);
            }
            let rejection = Rejection::new(&client, &response, permit, selector.as_deref())?;
            let raw_body = read_rejection(&client, response).await?;
            let (error, retry_at) = rejection.finish(&raw_body, Some(attempt), client.dialect());
            let Some(retry_at) = retry_at else {
                return Err(error);
            };
            attempt += 1;
            time::sleep_until(retry_at).await;
        }
    };

    // An accepted stream can already have exposed previews. Read it
    // outside the retry loop, including when no callback was requested.
    drop(prepared.body_bytes);
    let timeout = client.receive_timeout;
    let next_chunk = async move || {
        InferencePhase::ReplyBody
            .receive(timeout, response.chunk())
            .await
    };
    read_reply(
        &client,
        prepared.model_name,
        next_chunk,
        on_event,
        started,
        &mut permit,
    )
    .await
}

// Publish known waits before reading the body. Cancellation rolls back the
// reservation but leaves the header cooldown in place for sibling requests.
struct Rejection<'a> {
    headers: RejectionHeaders,
    permit: PacerPermit<'a>,
}

impl<'a> Rejection<'a> {
    fn new(
        client: &Client,
        response: &reqwest::Response,
        permit: PacerPermit<'a>,
        selector: Option<&str>,
    ) -> Result<Self, Error> {
        let status = response.status().as_u16();
        if matches!(status, 401 | 403) {
            return Err(provider_rejection_error(
                status,
                client.endpoint(),
                selector,
            ));
        }
        let headers = RejectionHeaders {
            status,
            received: time::Instant::now(),
            wall: SystemTime::now(),
            headers: response.headers().clone(),
        };
        if let Some(delay) = headers.busy_delay() {
            permit.note_retry_after(headers.received, delay);
        }
        Ok(Self { headers, permit })
    }

    fn finish(
        self,
        body: &[u8],
        attempt: Option<u32>,
        dialect: Dialect,
    ) -> (Error, Option<time::Instant>) {
        let private = attempt.is_none() || dialect == Dialect::OpenAiResponses;
        let mut error = self
            .headers
            .classify(body, if private { 0 } else { MAX_ERROR_BODY_CHARS });
        if private {
            error.message.clone_from(&error.prose);
        }
        let retry_at = self
            .headers
            .wait(error.code, body, attempt)
            .and_then(|wait| {
                self.permit
                    .release_with_rate_limit(&self.headers, wait.cooldown_until, body);
                wait.retry_at
            });
        (error, retry_at)
    }
}

async fn read_rejection(
    client: &Client,
    mut response: reqwest::Response,
) -> Result<Vec<u8>, Error> {
    let content_length = response.content_length();
    let timeout = client.receive_timeout;
    read_body_capped(
        async move || {
            InferencePhase::ErrorBody
                .receive(timeout, response.chunk())
                .await
        },
        content_length,
        client.max_response_bytes,
        "response body",
    )
    .await
}

async fn read_reply(
    client: &Client,
    model_name: String,
    next_chunk: impl AsyncFnMut() -> Result<Option<Bytes>, Error>,
    on_event: Option<StreamEventSink>,
    started: Instant,
    permit: &mut PacerPermit<'_>,
) -> Result<InferenceResponse, Error> {
    let max_response_bytes = client.max_response_bytes;
    let emit = move |event| {
        if let Some(sink) = &on_event {
            sink(event);
        }
    };
    let reply = match client.dialect() {
        Dialect::OpenAi => {
            read_completion_stream(
                next_chunk,
                client.provider(),
                model_name,
                max_response_bytes,
                emit,
                started,
                Instant::now,
            )
            .await?
        }
        Dialect::Anthropic | Dialect::Gemini | Dialect::OpenAiResponses => {
            let decoder = match NativeStream::for_endpoint(&client.endpoint, &model_name) {
                Ok(decoder) => decoder,
                Err(err) => {
                    permit.release();
                    return Err(err);
                }
            };
            read_native_stream(next_chunk, decoder, max_response_bytes, emit, started).await?
        }
    };
    permit.reconcile_completion(&reply);
    Ok(reply)
}

fn provider_rejection_error(status: u16, endpoint: &Endpoint, selector: Option<&str>) -> Error {
    // A rejection body can echo the credential or private API root.
    // The status alone identifies the failure and releases the probe.
    let error = classify_http_failure(status, "", "(body omitted)", false);
    let error = with_fact(error, ErrorFact::Reason, "provider_rejected_key");
    let error = with_fact(error, ErrorFact::HttpStatus, u64::from(status));
    let error = with_fact(error, ErrorFact::Name, endpoint.provider().key_env.clone());
    match selector {
        Some(path) => with_fact(error, ErrorFact::Path, path),
        None => error,
    }
}

fn direct_http_error(error: reqwest::Error) -> Error {
    from_reqwest(error.without_url())
}

enum InferencePhase {
    Headers,
    ErrorBody,
    ReplyBody,
}

impl InferencePhase {
    async fn receive<T>(
        self,
        timeout: Duration,
        operation: impl Future<Output = reqwest::Result<T>>,
    ) -> Result<T, Error> {
        match time::timeout(timeout, operation).await {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(error)) if error.is_timeout() => Err(self.timeout_error(&error.without_url())),
            Ok(Err(error)) => Err(direct_http_error(error)),
            Err(error) => Err(self.timeout_error(&error)),
        }
    }

    fn timeout_error(self, cause: &(dyn std::error::Error + 'static)) -> Error {
        let (reason, detail) = match self {
            Self::Headers => (
                "inference_headers",
                "Timed out waiting for the model to respond.",
            ),
            Self::ErrorBody => (
                "inference_error_body",
                "Timed out reading the server's error response.",
            ),
            Self::ReplyBody => (
                "inference_reply_body",
                "Timed out while receiving the model's answer.",
            ),
        };
        with_fact(
            Error::from_text(ErrorCode::Timeout, detail).with_cause(cause),
            ErrorFact::Reason,
            reason,
        )
    }
}

// The native SSE decoder replaces malformed characters. Check the original
// bytes too, keeping just the unfinished character between reads.
fn check_native_utf8(mut bytes: &[u8], partial: &mut Vec<u8>) -> Result<(), std::str::Utf8Error> {
    while !partial.is_empty() {
        let Some((&next, rest)) = bytes.split_first() else {
            return Ok(());
        };
        partial.push(next);
        bytes = rest;
        match std::str::from_utf8(partial) {
            Ok(_) => partial.clear(),
            Err(error) => {
                if error.error_len().is_some() {
                    return Err(error);
                }
            }
        }
    }
    if let Err(error) = std::str::from_utf8(bytes) {
        if error.error_len().is_some() {
            return Err(error);
        }
        partial.extend_from_slice(&bytes[error.valid_up_to()..]);
    }
    Ok(())
}

async fn read_native_stream(
    mut next_chunk: impl AsyncFnMut() -> Result<Option<Bytes>, Error>,
    mut decoder: NativeStream,
    max_bytes: u64,
    emit: impl Fn(StreamEvent),
    started: Instant,
) -> Result<InferenceResponse, Error> {
    let mut remaining = max_bytes;
    let mut partial = Vec::new();
    let invalid_utf8 = |err| Error::malformed("provider stream was not UTF-8").with_cause(&err);
    let mut first = None;
    let mut last = None;
    let mut pieces = 0_u32;
    // Gemini can report token counts after it finishes generating text.
    // Let HTTP tell us when the body ends, regardless of how reads split events.
    while let Some(chunk) = next_chunk().await? {
        remaining = remaining.checked_sub(chunk.len() as u64).ok_or_else(|| {
            Error::malformed(format!(
                "response stream exceeds the {max_bytes}-byte limit"
            ))
        })?;
        let arrived = Instant::now();
        check_native_utf8(&chunk, &mut partial).map_err(invalid_utf8)?;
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
    std::str::from_utf8(&partial).map_err(invalid_utf8)?;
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
    Ok(reply)
}

#[derive(Deserialize)]
struct CompatiblePage {
    data: Vec<CompatibleModel>,
    #[serde(default)]
    has_more: Option<bool>,
    #[serde(default)]
    last_id: Option<String>,
    #[serde(default)]
    next_page_token: Option<String>,
    #[serde(default)]
    next_cursor: Option<String>,
    #[serde(default)]
    after_id: Option<String>,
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
    Ok(profiled_info(endpoint, id))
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
        if info.kind.is_none() {
            info.kind = Some(ModelWorkload::Chat);
        }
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
        if info.kind.is_none() {
            info.kind = Some(ModelWorkload::Chat);
        }
        if info.display_name.is_none()
            && let Some(name) = self
                .display_name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        {
            info.display_name = Some(name.to_owned());
        }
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
    data: Option<Value>,
    #[serde(default)]
    next_page_token: Option<String>,
}

fn push_unique_models(
    all_models: &mut Vec<ModelDescriptor>,
    seen_ids: &mut HashSet<ModelId>,
    models: Vec<ModelDescriptor>,
) -> Result<(), Error> {
    for model in models {
        if !seen_ids.insert(model.id().clone()) {
            return Err(Error::malformed(format!(
                "model list contained duplicate model `{}/{}`",
                model.id().server(),
                model.id().name()
            )));
        }
        all_models.push(model);
    }
    Ok(())
}

fn has_nonempty_token(value: Option<&str>) -> bool {
    value.is_some_and(|s| !s.trim().is_empty())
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
            let unsupported_cursor = list.has_more == Some(true)
                || (list.has_more.is_none() && has_nonempty_token(list.last_id.as_deref()))
                || has_nonempty_token(list.next_page_token.as_deref())
                || has_nonempty_token(list.next_cursor.as_deref())
                || has_nonempty_token(list.after_id.as_deref());
            if unsupported_cursor {
                return Err(Error::malformed(
                    "model list response requested unsupported pagination",
                ));
            }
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
                let Some(id) = page.last_id.filter(|s| !s.trim().is_empty()) else {
                    return Err(Error::malformed(
                        "model list response set has_more without a continuation token",
                    ));
                };
                Some(id)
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
            if page.data.is_some() {
                return Err(Error::malformed(
                    "model list response used an unexpected envelope",
                ));
            }
            let next_cursor = match page.next_page_token {
                None => None,
                Some(s) if s.is_empty() => None,
                Some(s) if s.trim().is_empty() => {
                    return Err(Error::malformed(
                        "model list response contained a blank continuation token",
                    ));
                }
                Some(s) => Some(s),
            };
            let mut models = Vec::with_capacity(page.models.len());
            for item in page.models {
                let slug = item.name.strip_prefix("models/").unwrap_or(&item.name);
                let mut info = discovered_info(endpoint, slug)?;
                // generateContent is shared by multiple workloads. Preserve
                // known non-chat profiles, and never assume chat when the
                // live method list explicitly omits generation.
                if matches!(info.kind, None | Some(ModelWorkload::Chat)) {
                    let methods = &item.supported_generation_methods;
                    info.kind = Some(
                        if methods.is_empty() || methods.iter().any(|m| m == "generateContent") {
                            ModelWorkload::Chat
                        } else if methods.iter().any(|m| m == "embedContent") {
                            ModelWorkload::Embedding
                        } else {
                            continue;
                        },
                    );
                }
                if info.display_name.is_none()
                    && let Some(name) = item
                        .display_name
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                {
                    info.display_name = Some(name.to_owned());
                }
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

impl InferenceBroker for Model {
    fn model_selection(&self) -> runvil_types::ModelSelection {
        runvil_types::ModelSelection {
            selected_model: Some(self.model_id().clone()),
            roles: std::collections::BTreeMap::new(),
        }
    }

    #[expect(
        clippy::expect_used,
        reason = "catalog construction rejects only duplicate model IDs"
    )]
    fn catalog(&self) -> ModelCatalog {
        ModelCatalog::new([self.model_info().clone()]).expect("a single model has a unique ID")
    }

    fn supports_streaming(&self) -> bool {
        true
    }

    fn infer(
        &self,
        request: InferenceRequest,
        on_event: Option<StreamEventSink>,
    ) -> BoxFuture<'static, Result<InferenceResponse, Error>> {
        match self.prepare_request(request) {
            Ok(prepared) => self.dispatch_prepared(prepared, on_event),
            Err(error) => Box::pin(std::future::ready(Err(error))),
        }
    }
}

#[cfg(test)]
#[path = "direct-tests.rs"]
mod tests;
