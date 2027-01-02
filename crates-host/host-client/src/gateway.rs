//! Lossless Runvil Gateway inference client speaking `POST /runvil/v1/infer`
//! and `GET /v1/models`.

mod wire;

use std::collections::HashSet;
use std::fmt;
use std::num::NonZeroU64;
use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;

use reqwest::{Client as HttpClient, RequestBuilder, header};
use runvil_context::{InferenceBroker, InferenceRequest, InferenceResponse};
use runvil_types::{
    BoxFuture, Error, ModelCatalog, ModelId, ModelRole, ModelSelection, RoleAssignment,
    SecretString, StreamEventSink, classify_http_failure, escape_controls, phrase,
};
use tokio::time;

pub use self::wire::{
    GatewayErrorResponse, InferWireEvent, InferWireRequest, ModelsListEntry, ModelsListResponse,
    ROUTE_INFER, ROUTE_MODELS, decode_sse_event, encode_sse_event,
};

use self::wire::GatewaySseDecoder;
use crate::BaseUrl;
use crate::pool::BrokerPool;
use crate::retry::extract_retry_delay;
use crate::transport::{
    DEFAULT_MAX_RESPONSE_BYTES, DEFAULT_RECEIVE_TIMEOUT, MAX_ERROR_BODY_CHARS, from_elapsed,
    from_reqwest,
};
use crate::wire::stream::read_body_capped;

/// Configuration for a [`GatewayBroker`] targeting a local `runvil serve`
/// daemon or a remote Runvil Gateway.
///
/// The bearer token is redacted from `Debug` output and never written to
/// errors or logs.
#[derive(Clone)]
pub struct GatewayConfig {
    base_url: BaseUrl,
    token: Option<SecretString>,
    receive_timeout: Duration,
    max_response_bytes: u64,
    catalog: ModelCatalog,
    selection: ModelSelection,
}

impl fmt::Debug for GatewayConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GatewayConfig")
            .field("base_url", &self.base_url.url())
            .field("has_token", &self.token.is_some())
            .field("receive_timeout", &self.receive_timeout)
            .field("max_response_bytes", &self.max_response_bytes)
            .field("models", &self.catalog.models().len())
            .field("has_selection", &self.selection.selected_model.is_some())
            .field("roles", &self.selection.roles.len())
            .finish_non_exhaustive()
    }
}

impl GatewayConfig {
    /// Creates a gateway configuration for an already validated [`BaseUrl`].
    #[must_use]
    pub fn new(base_url: BaseUrl) -> Self {
        Self {
            base_url,
            token: None,
            receive_timeout: DEFAULT_RECEIVE_TIMEOUT,
            max_response_bytes: DEFAULT_MAX_RESPONSE_BYTES,
            catalog: ModelCatalog::empty(),
            selection: ModelSelection::default(),
        }
    }

    /// Parses and validates `url` as a gateway [`BaseUrl`].
    ///
    /// # Errors
    /// Returns [`ErrorCode::InvalidValue`](runvil_types::ErrorCode::InvalidValue)
    /// when `url` is not a clean `http` or `https` base URL.
    pub fn from_url(url: &str) -> Result<Self, Error> {
        Ok(Self::new(BaseUrl::new(url)?))
    }

    /// Sets the bearer token sent in the `Authorization` header.
    #[must_use]
    pub fn with_token(mut self, token: SecretString) -> Self {
        self.token = Some(token);
        self
    }

    /// Sets or clears the optional bearer token.
    #[must_use]
    pub fn with_optional_token(mut self, token: Option<SecretString>) -> Self {
        self.token = token;
        self
    }

    /// Overrides the per-receive timeout and maximum response byte cap.
    /// The defaults are 120 seconds and 16 MiB.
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

    /// Seeds the initial in-memory [`ModelCatalog`] served by
    /// [`InferenceBroker::catalog`].
    #[must_use]
    pub fn with_catalog(mut self, catalog: ModelCatalog) -> Self {
        self.catalog = catalog;
        self
    }

    /// Seeds the initial in-memory [`ModelSelection`] served by
    /// [`InferenceBroker::model_selection`].
    #[must_use]
    pub fn with_model_selection(mut self, selection: ModelSelection) -> Self {
        self.selection = selection;
        self
    }

    /// Returns the normalized gateway base URL.
    #[must_use]
    pub fn base_url(&self) -> &BaseUrl {
        &self.base_url
    }

    /// Returns whether a bearer token is configured.
    #[must_use]
    pub fn has_token(&self) -> bool {
        self.token.is_some()
    }

    /// Returns the per-receive timeout.
    #[must_use]
    pub fn receive_timeout(&self) -> Duration {
        self.receive_timeout
    }

    /// Returns the response byte ceiling.
    #[must_use]
    pub fn max_response_bytes(&self) -> u64 {
        self.max_response_bytes
    }

    /// Builds a [`GatewayBroker`] without contacting the server.
    ///
    /// # Errors
    /// Returns [`Error`] if HTTP client initialization fails.
    pub fn build(self) -> Result<GatewayBroker, Error> {
        GatewayBroker::new(self)
    }
}

#[derive(Debug)]
struct CachedModels {
    catalog: ModelCatalog,
    selection: ModelSelection,
}

// A truncated selector can itself select another deployment. Omit suspect
// descriptors, but never shorten a role list or silently change a default.
fn filter_unconfirmed(list: &mut ModelsListResponse, require_listing: bool) -> Result<(), Error> {
    let runpod = |name: &str| name.eq_ignore_ascii_case("runpod");
    let mut excluded = HashSet::new();
    list.data.retain(|entry| {
        let id = entry.runvil.id();
        if runpod(id.server())
            || entry.runvil.provider().is_some_and(runpod)
            || entry.owned_by.as_deref().is_some_and(runpod)
        {
            excluded.insert(id.clone());
            return false;
        }
        true
    });
    let ambiguous = |id: &ModelId| runpod(id.server()) || excluded.contains(id);
    let inherited = list.selection.as_ref().is_some_and(|selection| {
        selection.selected_model.as_ref().is_some_and(ambiguous)
            || selection.roles.values().any(|assignment| match assignment {
                RoleAssignment::Scalar(member) => ambiguous(&member.id),
                RoleAssignment::List(members) => members.iter().any(|m| ambiguous(&m.id)),
            })
    });
    if inherited || (require_listing && !excluded.is_empty() && list.data.is_empty()) {
        let message = "The gateway did not confirm complete RunPod deployment selectors. \
                       Let active jobs finish, then restart the daemon with the matching CLI and retry.";
        return Err(Error::malformed(message).with_prose(message));
    }
    Ok(())
}

/// An [`InferenceBroker`] that routes model turns over `POST /runvil/v1/infer`
/// and model discovery over `GET /v1/models`.
///
/// [`InferenceBroker::catalog`] and [`InferenceBroker::model_selection`] always
/// read from memory without performing network I/O. Use
/// [`GatewayBroker::connect`] or [`GatewayBroker::refresh_catalog`] to populate
/// that snapshot from `GET /v1/models`.
#[derive(Clone)]
pub struct GatewayBroker {
    http: HttpClient,
    base_url: BaseUrl,
    token: Option<SecretString>,
    receive_timeout: Duration,
    max_response_bytes: u64,
    cached: Arc<RwLock<CachedModels>>,
}

impl fmt::Debug for GatewayBroker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let model_count = self
            .cached
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .catalog
            .models()
            .len();
        f.debug_struct("GatewayBroker")
            .field("base_url", &self.base_url.url())
            .field("has_token", &self.token.is_some())
            .field("models", &model_count)
            .finish_non_exhaustive()
    }
}

impl GatewayBroker {
    /// Builds a [`GatewayBroker`] with its own HTTP client and the catalog and
    /// selection seeded in `config` (no network call).
    ///
    /// # Errors
    /// Returns [`Error`] if HTTP client initialization fails.
    pub fn new(config: GatewayConfig) -> Result<Self, Error> {
        let http = BrokerPool::default().http_client()?;
        Ok(Self::from_http(config, http))
    }

    pub(crate) fn from_http(config: GatewayConfig, http: HttpClient) -> Self {
        Self {
            http,
            base_url: config.base_url,
            token: config.token,
            receive_timeout: config.receive_timeout,
            max_response_bytes: config.max_response_bytes,
            cached: Arc::new(RwLock::new(CachedModels {
                catalog: config.catalog,
                selection: config.selection,
            })),
        }
    }

    /// Builds a [`GatewayBroker`] and populates its in-memory [`ModelCatalog`]
    /// and [`ModelSelection`] from `GET /v1/models`.
    ///
    /// # Errors
    /// Returns [`Error`] if HTTP setup fails or `GET /v1/models` fails or
    /// returns a malformed listing.
    pub async fn connect(config: GatewayConfig) -> Result<Self, Error> {
        let broker = Self::new(config)?;
        broker.refresh_catalog().await?;
        Ok(broker)
    }

    /// Returns the normalized gateway base URL.
    #[must_use]
    pub fn base_url(&self) -> &BaseUrl {
        &self.base_url
    }

    /// Queries `GET /v1/models` with optional `provider` and `discover` query
    /// parameters without mutating the cached in-memory catalog.
    ///
    /// # Errors
    /// Returns [`Error`] on an invalid `provider` filter, transport, timeout,
    /// HTTP failure, byte-cap overflow, non-JSON content type, or a malformed
    /// models response. Mixed listings omit unconfirmed RunPod entries. A
    /// wholly unconfirmed listing or an ambiguous assignment fails the query.
    pub async fn fetch_models(
        &self,
        provider: Option<&str>,
        discover: Option<bool>,
    ) -> Result<ModelsListResponse, Error> {
        let (mut list, verified) = self.request_models(provider, discover).await?;
        if !verified {
            filter_unconfirmed(&mut list, true)?;
        }
        Ok(list)
    }

    /// Fetch routes for a run, keeping only the daemon roles the caller
    /// inherits. The default role also controls the selected model. The
    /// catalog can be empty when the caller supplies its own routes.
    ///
    /// # Errors
    /// As for [`Self::fetch_models`], but only inherited assignments must
    /// have confirmed selectors. Unconfirmed descriptors are always omitted.
    pub async fn fetch_models_for_roles(
        &self,
        provider: Option<&str>,
        discover: Option<bool>,
        inherit: impl Fn(&ModelRole) -> bool,
    ) -> Result<ModelsListResponse, Error> {
        let (mut list, verified) = self.request_models(provider, discover).await?;
        if let Some(selection) = &mut list.selection {
            if !inherit(&ModelRole::default_role()) {
                selection.selected_model = None;
            }
            selection.roles.retain(|role, _| inherit(role));
        }
        if !verified {
            filter_unconfirmed(&mut list, false)?;
        }
        Ok(list)
    }

    async fn request_models(
        &self,
        provider: Option<&str>,
        discover: Option<bool>,
    ) -> Result<(ModelsListResponse, bool), Error> {
        if let Some(provider) = provider
            && (provider.trim().is_empty() || provider.chars().any(char::is_control))
        {
            return Err(Error::invalid_request(
                "models query provider filter must be non-blank without control characters",
            ));
        }
        let url = format!("{}{ROUTE_MODELS}", self.base_url.url());
        let mut req = self
            .http
            .get(&url)
            .header(header::ACCEPT, "application/json");
        if let Some(provider) = provider {
            req = req.query(&[("provider", provider)]);
        }
        if let Some(discover) = discover {
            req = req.query(&[("discover", if discover { "true" } else { "false" })]);
        }
        req = apply_auth(req, self.token.as_ref());

        let timeout = self.receive_timeout;
        let max_bytes = self.max_response_bytes;
        let mut response = time::timeout(timeout, req.send())
            .await
            .map_err(from_elapsed)?
            .map_err(gateway_http_error)?;

        let status = response.status();
        if !status.is_success() {
            return Err(decode_gateway_http_error(response, timeout, max_bytes).await);
        }

        if response_media_type(response.headers()).as_deref() != Some("application/json") {
            return Err(Error::malformed(
                "gateway models response must use content-type application/json",
            ));
        }

        let verified = response
            .headers()
            .get("runvil-model-identity")
            .is_some_and(|value| value == "selector-v1");
        let content_length = response.content_length();
        let body = read_body_capped(
            async move || {
                time::timeout(timeout, response.chunk())
                    .await
                    .map_err(from_elapsed)?
                    .map_err(gateway_http_error)
            },
            content_length,
            max_bytes,
            "model list body",
        )
        .await?;

        let list: ModelsListResponse = serde_json::from_slice(&body).map_err(|err| {
            Error::malformed("gateway models response was not valid JSON").with_cause(&err)
        })?;
        list.validate()?;
        Ok((list, verified))
    }

    /// Queries `GET /v1/models` and updates this broker's in-memory
    /// [`ModelCatalog`] and [`ModelSelection`] snapshot.
    ///
    /// # Errors
    /// As for [`Self::fetch_models`].
    pub async fn refresh_catalog(&self) -> Result<ModelCatalog, Error> {
        let list = self.fetch_models(None, None).await?;
        let (catalog, selection) = list.into_parts()?;
        self.store_snapshot(catalog.clone(), selection);
        Ok(catalog)
    }

    fn store_snapshot(&self, catalog: ModelCatalog, selection: ModelSelection) {
        let mut guard = self.cached.write().unwrap_or_else(PoisonError::into_inner);
        guard.catalog = catalog;
        guard.selection = selection;
    }
}

impl InferenceBroker for GatewayBroker {
    fn model_selection(&self) -> ModelSelection {
        self.cached
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .selection
            .clone()
    }

    fn catalog(&self) -> ModelCatalog {
        self.cached
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .catalog
            .clone()
    }

    fn supports_streaming(&self) -> bool {
        true
    }

    /// Sends one model turn to `POST /runvil/v1/infer`.
    ///
    /// When `on_event` is `Some`, requests `stream: true` with
    /// `Accept: text/event-stream`, requires a `text/event-stream` response,
    /// forwards each [`InferWireEvent::Event`] inline in order, and resolves
    /// on the terminal [`InferWireEvent::Response`] or [`InferWireEvent::Error`].
    ///
    /// When `on_event` is `None`, requests `stream: false` with
    /// `Accept: application/json`, requires an `application/json` response, and
    /// decodes the [`InferenceResponse`] directly.
    fn infer(
        &self,
        request: InferenceRequest,
        on_event: Option<StreamEventSink>,
    ) -> BoxFuture<'static, Result<InferenceResponse, Error>> {
        let stream = on_event.is_some();
        let wire_request = InferWireRequest::new(request, stream);
        let body = match serde_json::to_vec(&wire_request) {
            Ok(body) => body,
            Err(err) => {
                return Box::pin(std::future::ready(Err(Error::invalid_request(
                    "failed to serialize gateway inference request",
                )
                .with_cause(&err))));
            }
        };

        let http = self.http.clone();
        let url = format!("{}{ROUTE_INFER}", self.base_url.url());
        let token = self.token.clone();
        let timeout = self.receive_timeout;
        let max_bytes = self.max_response_bytes;

        Box::pin(async move {
            send_gateway_infer(http, url, token, body, stream, on_event, timeout, max_bytes).await
        })
    }
}

async fn send_gateway_infer(
    http: HttpClient,
    url: String,
    token: Option<SecretString>,
    body: Vec<u8>,
    stream: bool,
    on_event: Option<StreamEventSink>,
    timeout: Duration,
    max_bytes: u64,
) -> Result<InferenceResponse, Error> {
    let accept = if stream {
        "text/event-stream"
    } else {
        "application/json"
    };
    let req = apply_auth(
        http.post(&url)
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ACCEPT, accept)
            .body(body),
        token.as_ref(),
    );

    let mut response = time::timeout(timeout, req.send())
        .await
        .map_err(from_elapsed)?
        .map_err(gateway_http_error)?;

    let status = response.status();
    if !status.is_success() {
        return Err(decode_gateway_http_error(response, timeout, max_bytes).await);
    }

    let media_type = response_media_type(response.headers());
    if stream {
        if media_type.as_deref() != Some("text/event-stream") {
            return Err(Error::malformed(
                "gateway streaming inference response must use content-type text/event-stream",
            ));
        }
        let max_event_bytes = usize::try_from(max_bytes).unwrap_or(usize::MAX);
        let mut decoder = GatewaySseDecoder::new(max_event_bytes);
        let mut remaining = max_bytes;
        let emit = |event| {
            if let Some(sink) = &on_event {
                sink(event);
            }
        };
        while let Some(chunk) = time::timeout(timeout, response.chunk())
            .await
            .map_err(from_elapsed)?
            .map_err(gateway_http_error)?
        {
            remaining = remaining.checked_sub(chunk.len() as u64).ok_or_else(|| {
                Error::malformed(format!(
                    "gateway response stream exceeds the {max_bytes}-byte limit"
                ))
            })?;
            if let Some(terminal) = decoder.push(&chunk, &emit)? {
                return Ok(terminal);
            }
        }
        decoder.finish()
    } else {
        if media_type.as_deref() != Some("application/json") {
            return Err(Error::malformed(
                "gateway non-streaming inference response must use content-type application/json",
            ));
        }
        let content_length = response.content_length();
        let bytes = read_body_capped(
            async move || {
                time::timeout(timeout, response.chunk())
                    .await
                    .map_err(from_elapsed)?
                    .map_err(gateway_http_error)
            },
            content_length,
            max_bytes,
            "gateway response body",
        )
        .await?;
        serde_json::from_slice(&bytes).map_err(|err| {
            Error::malformed("gateway inference response was not valid JSON").with_cause(&err)
        })
    }
}

fn apply_auth(req: RequestBuilder, token: Option<&SecretString>) -> RequestBuilder {
    match token {
        Some(secret) => req.bearer_auth(secret.expose_secret()),
        None => req,
    }
}

fn gateway_http_error(error: reqwest::Error) -> Error {
    from_reqwest(error.without_url())
}

fn response_media_type(headers: &header::HeaderMap) -> Option<String> {
    let raw = headers.get(header::CONTENT_TYPE)?.to_str().ok()?;
    let essence = raw.split(';').next()?.trim();
    (!essence.is_empty()).then(|| essence.to_ascii_lowercase())
}

async fn decode_gateway_http_error(
    mut response: reqwest::Response,
    timeout: Duration,
    max_bytes: u64,
) -> Error {
    let status = response.status().as_u16();
    let headers = response.headers().clone();
    let content_length = response.content_length();
    let raw_body = match read_body_capped(
        async move || {
            time::timeout(timeout, response.chunk())
                .await
                .map_err(from_elapsed)?
                .map_err(gateway_http_error)
        },
        content_length,
        max_bytes,
        "gateway error body",
    )
    .await
    {
        Ok(bytes) => bytes,
        Err(err) => return err,
    };

    if let Ok(envelope) = serde_json::from_slice::<GatewayErrorResponse>(&raw_body) {
        return sanitize_gateway_error(envelope.into_error());
    }

    let raw_text = String::from_utf8_lossy(&raw_body);
    let detail = escape_controls(&raw_text, MAX_ERROR_BODY_CHARS);
    let has_retry_after = extract_retry_delay(&headers, &[]).is_some();
    classify_http_failure(status, &raw_text, &detail, has_retry_after)
}

pub(crate) fn sanitize_gateway_error(mut err: Error) -> Error {
    err.message = escape_controls(&err.message, MAX_ERROR_BODY_CHARS);
    if err.prose.trim().is_empty() {
        phrase(err.code).clone_into(&mut err.prose);
    } else {
        let escaped = escape_controls(&err.prose, MAX_ERROR_BODY_CHARS);
        if escaped.trim().is_empty() {
            phrase(err.code).clone_into(&mut err.prose);
        } else {
            err.prose = escaped;
        }
    }
    err
}

#[cfg(test)]
#[path = "gateway-tests.rs"]
mod tests;
