//! Unified web search client supporting both the Runvil Gateway
//! (`/v1/tools/web_search`) and direct Brave Web Search, with shared
//! slot-reservation rate limiting.

mod brave;
mod resource;

use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use runvil_types::{Error, ErrorCode};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use self::brave::{canonicalize_web_url, clean_web_url};
use self::resource::BackendKind;
pub use self::resource::{DEFAULT_BRAVE_BASE_URL, WEB_SEARCH_RESOURCE, WebSearchResource};
use crate::gateway::SecretString;
use crate::retry::{MAX_RETRY_BODY_BYTES, search_retry_delay};

/// Maximum accepted `query` length in characters (Brave's documented cap).
const MAX_QUERY_LEN: usize = 400;

/// Inclusive upper bound on requested result `count`.
const MAX_COUNT: u32 = 20;

/// Maximum length in characters for free-form string parameters (`country`,
/// `search_lang`, and domain entries).
const MAX_STRING_LEN: usize = 128;

/// Maximum number of hostnames in `include_domains` or `exclude_domains`.
const MAX_DOMAINS: usize = 20;

/// Largest error body read from an upstream failure response, in bytes.
const MAX_ERROR_BODY: usize = 2000;

/// Largest successful response body accepted from a Gateway `/tools/web_search`
/// call (256 KiB).
const MAX_GATEWAY_RESPONSE_BYTES: usize = 256 * 1024;

/// Default end-to-end deadline per search call.
const DEFAULT_SEARCH_TIMEOUT: Duration = Duration::from_secs(30);

/// Default spacing between direct Brave Search calls (`1.0` request/second).
const DEFAULT_BRAVE_INTERVAL: Duration = Duration::from_secs(1);

/// Minimum interval pacer between consecutive outbound search calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RateLimit {
    interval: Duration,
}

impl RateLimit {
    /// Builds a rate limit allowing at most `rps` requests per second.
    ///
    /// # Errors
    /// Returns [`ErrorCode::InvalidValue`] if `rps` is non-finite, `<= 0.0`,
    /// or overflows [`Duration`].
    pub fn per_second(rps: f64) -> Result<RateLimit, Error> {
        if !rps.is_finite() || rps <= 0.0 {
            return Err(Error::setup(
                "invalid_config",
                "rate limit requests per second must be a positive finite number",
            ));
        }
        let interval = Duration::try_from_secs_f64(1.0 / rps).map_err(|_| {
            Error::setup(
                "invalid_config",
                "rate limit requests per second is out of range",
            )
        })?;
        RateLimit::every(interval)
    }

    /// Builds a rate limit enforcing at least `interval` between consecutive
    /// request slots.
    ///
    /// # Errors
    /// Returns [`ErrorCode::InvalidValue`] if `interval` is zero.
    pub fn every(interval: Duration) -> Result<RateLimit, Error> {
        if interval.is_zero() {
            return Err(Error::setup(
                "invalid_config",
                "rate limit interval must be greater than zero",
            ));
        }
        Ok(RateLimit { interval })
    }

    /// Returns the minimum spacing between consecutive slots.
    #[must_use]
    pub const fn interval(self) -> Duration {
        self.interval
    }
}

/// Freshness window filter for [`SearchRequest`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SearchFreshness {
    /// Past day (`"pd"`).
    Pd,
    /// Past week (`"pw"`).
    Pw,
    /// Past month (`"pm"`).
    Pm,
    /// Past year (`"py"`).
    Py,
}

impl SearchFreshness {
    /// Returns the wire token (`"pd"`, `"pw"`, `"pm"`, or `"py"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            SearchFreshness::Pd => "pd",
            SearchFreshness::Pw => "pw",
            SearchFreshness::Pm => "pm",
            SearchFreshness::Py => "py",
        }
    }
}

/// SafeSearch filtering level for [`SearchRequest`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SafeSearch {
    /// Filtering turned off (`"off"`).
    Off,
    /// Moderate filtering (`"moderate"`).
    Moderate,
    /// Strict filtering (`"strict"`).
    Strict,
}

impl SafeSearch {
    /// Returns the wire token (`"off"`, `"moderate"`, or `"strict"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            SafeSearch::Off => "off",
            SafeSearch::Moderate => "moderate",
            SafeSearch::Strict => "strict",
        }
    }
}

/// Validated web-search arguments matching the Gateway `/v1/tools/web_search`
/// request body.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SearchRequest {
    /// The search query.
    pub query: String,
    /// Maximum number of results (`1..=20`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub count: Option<u32>,
    /// Freshness filter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub freshness: Option<SearchFreshness>,
    /// Country code for the search.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub country: Option<String>,
    /// Search language code.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub search_lang: Option<String>,
    /// SafeSearch level.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub safesearch: Option<SafeSearch>,
    /// Only keep results from these hostnames.
    #[serde(default, skip_serializing_if = "is_none_or_empty")]
    pub include_domains: Option<Vec<String>>,
    /// Drop results from these hostnames.
    #[serde(default, skip_serializing_if = "is_none_or_empty")]
    pub exclude_domains: Option<Vec<String>>,
}

#[expect(
    clippy::ref_option,
    reason = "serde passes `skip_serializing_if` a reference to the Option field"
)]
fn is_none_or_empty(domains: &Option<Vec<String>>) -> bool {
    domains.as_ref().is_none_or(Vec::is_empty)
}

impl SearchRequest {
    /// Builds a search request with `query` and all optional filters unset.
    #[must_use]
    pub fn new(query: impl Into<String>) -> SearchRequest {
        SearchRequest {
            query: query.into(),
            count: None,
            freshness: None,
            country: None,
            search_lang: None,
            safesearch: None,
            include_domains: None,
            exclude_domains: None,
        }
    }

    /// Deserializes and validates raw JSON tool arguments.
    ///
    /// # Errors
    /// Returns [`ErrorCode::ToolInvalidArguments`] when `args` contains unknown
    /// fields, wrong field types, or out-of-bounds values.
    pub fn from_args(args: Value) -> Result<SearchRequest, Error> {
        let request: SearchRequest = serde_json::from_value(args).map_err(|_| {
            tool_error(
                ErrorCode::ToolInvalidArguments,
                "web_search: invalid arguments",
            )
        })?;
        request.validate()?;
        Ok(request)
    }

    /// Validates query length, result count, country/language lengths, and
    /// domain filter lists.
    ///
    /// # Errors
    /// Returns [`ErrorCode::ToolInvalidArguments`] naming the violated bound.
    pub fn validate(&self) -> Result<(), Error> {
        let invalid = |msg: String| tool_error(ErrorCode::ToolInvalidArguments, msg);
        if self.query.trim().is_empty() {
            return Err(invalid("web_search: query must not be empty".to_owned()));
        }
        if self.query.chars().count() > MAX_QUERY_LEN {
            return Err(invalid(format!(
                "web_search: query exceeds {MAX_QUERY_LEN} characters"
            )));
        }
        if let Some(count) = self.count
            && !(1..=MAX_COUNT).contains(&count)
        {
            return Err(invalid(format!(
                "web_search: count must be between 1 and {MAX_COUNT}"
            )));
        }
        for (field, value) in [
            ("country", &self.country),
            ("search_lang", &self.search_lang),
        ] {
            if let Some(value) = value
                && (value.trim().is_empty() || value.chars().count() > MAX_STRING_LEN)
            {
                return Err(invalid(format!(
                    "web_search: {field} must be 1..={MAX_STRING_LEN} characters"
                )));
            }
        }
        for (field, domains) in [
            ("include_domains", &self.include_domains),
            ("exclude_domains", &self.exclude_domains),
        ] {
            if let Some(domains) = domains {
                if domains.len() > MAX_DOMAINS {
                    return Err(invalid(format!(
                        "web_search: {field} may list at most {MAX_DOMAINS} hostnames"
                    )));
                }
                for domain in domains {
                    let bad = domain.trim().is_empty()
                        || domain.chars().count() > MAX_STRING_LEN
                        || domain.contains('/')
                        || domain.chars().any(|c| c.is_whitespace() || c.is_control());
                    if bad {
                        return Err(invalid(format!(
                            "web_search: {field} contains an invalid hostname"
                        )));
                    }
                }
            }
        }
        Ok(())
    }
}

/// Cleaned web-search response matching the Gateway `/v1/tools/web_search`
/// reply shape.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct SearchResults {
    /// Normalized query string.
    pub query: String,
    /// Ordered result entries.
    pub results: Vec<SearchResult>,
}

/// One cleaned result entry inside [`SearchResults`].
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct SearchResult {
    /// Result title (`""` when absent).
    #[serde(default)]
    pub title: String,
    /// Result URL.
    pub url: String,
    /// Short snippet or description (`""` when absent).
    #[serde(default)]
    pub description: String,
    /// Relative or published age, when reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub age: Option<String>,
    /// Site display name or derived hostname, when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub site_name: Option<String>,
    /// Additional snippets, omitted when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_snippets: Vec<String>,
}

#[derive(Clone, Copy, Debug)]
enum PacingPolicy {
    /// Default policy: `1.0` req/s on direct Brave (unless overridden by
    /// `backend.rate_limit()`), and unpaced on Gateway (unless `backend.rate_limit()`
    /// is set).
    Default,
    /// Client-level rate limit applied unless `backend.rate_limit()` sets its own.
    Fixed(RateLimit),
    /// Client-side pacing disabled (`without_rate_limit()`).
    Disabled,
}

#[derive(Default)]
struct SlotState {
    next_slot: Option<tokio::time::Instant>,
    cooldown_until: Option<tokio::time::Instant>,
}

/// Shared HTTP client for Gateway and direct Brave web searches, with a
/// clone-shared slot-reservation rate limiter.
#[derive(Clone)]
pub struct WebSearchClient {
    gateway_http: Result<reqwest::Client, Error>,
    brave_http: Result<reqwest::Client, Error>,
    timeout: Duration,
    pacing: PacingPolicy,
    next_slot: Arc<Mutex<SlotState>>,
}

impl fmt::Debug for WebSearchClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WebSearchClient")
            .field("timeout", &self.timeout)
            .field("pacing", &self.pacing)
            .finish_non_exhaustive()
    }
}

impl Default for WebSearchClient {
    fn default() -> Self {
        Self::new()
    }
}

impl WebSearchClient {
    /// Builds a [`WebSearchClient`] with a 30-second timeout, rustls TLS,
    /// system proxy support, and default pacing (`1.0` req/s on direct Brave,
    /// unpaced on Gateway).
    ///
    /// # Errors
    /// Returns [`ErrorCode::Transport`] if the underlying TLS HTTP client
    /// cannot be initialized.
    pub fn try_new() -> Result<WebSearchClient, Error> {
        let gateway_http = build_http_client(reqwest::redirect::Policy::default(), true)?;
        let brave_http = build_http_client(reqwest::redirect::Policy::none(), true)?;
        Ok(WebSearchClient {
            gateway_http: Ok(gateway_http),
            brave_http: Ok(brave_http),
            timeout: DEFAULT_SEARCH_TIMEOUT,
            pacing: PacingPolicy::Default,
            next_slot: Arc::new(Mutex::new(SlotState::default())),
        })
    }

    /// Builds a [`WebSearchClient`] with default settings.
    #[must_use]
    pub fn new() -> WebSearchClient {
        if let Ok(client) = Self::try_new() {
            return client;
        }
        Self::new_fallback()
    }

    fn new_fallback() -> WebSearchClient {
        WebSearchClient {
            gateway_http: build_http_client(reqwest::redirect::Policy::default(), false),
            brave_http: build_http_client(reqwest::redirect::Policy::none(), false),
            timeout: DEFAULT_SEARCH_TIMEOUT,
            pacing: PacingPolicy::Default,
            next_slot: Arc::new(Mutex::new(SlotState::default())),
        }
    }

    /// Overrides the per-search deadline (headers plus body).
    #[must_use]
    pub fn with_timeout(mut self, timeout: Duration) -> WebSearchClient {
        self.timeout = timeout;
        self
    }

    /// Sets a client-side [`RateLimit`] shared across all clones of this client.
    #[must_use]
    pub fn with_rate_limit(mut self, limit: RateLimit) -> WebSearchClient {
        self.pacing = PacingPolicy::Fixed(limit);
        self
    }

    /// Disables client-side rate limiting on this client handle.
    #[must_use]
    pub fn without_rate_limit(mut self) -> WebSearchClient {
        self.pacing = PacingPolicy::Disabled;
        self
    }

    fn effective_rate_limit(&self, backend: &WebSearchResource) -> Option<RateLimit> {
        match self.pacing {
            PacingPolicy::Disabled => None,
            PacingPolicy::Fixed(limit) => Some(backend.rate_limit().unwrap_or(limit)),
            PacingPolicy::Default => {
                if let Some(limit) = backend.rate_limit() {
                    Some(limit)
                } else if backend.is_brave() {
                    Some(RateLimit {
                        interval: DEFAULT_BRAVE_INTERVAL,
                    })
                } else {
                    None
                }
            }
        }
    }

    async fn acquire_slot(&self, limit: RateLimit) {
        loop {
            let wait_until = {
                let mut state = self
                    .next_slot
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                let now = tokio::time::Instant::now();
                let floor = state
                    .cooldown_until
                    .filter(|&until| until > now)
                    .unwrap_or(now);
                let slot = match state.next_slot {
                    Some(scheduled) if scheduled > floor => scheduled,
                    _ => floor,
                };
                state.next_slot = slot.checked_add(limit.interval);
                (slot > now).then_some(slot)
            };
            let Some(deadline) = wait_until else {
                return;
            };
            tokio::time::sleep_until(deadline).await;
            let cooled = {
                let state = self
                    .next_slot
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                state.cooldown_until.is_none_or(|until| until <= deadline)
            };
            if cooled {
                return;
            }
        }
    }

    async fn wait_active_cooldown(&self) {
        if matches!(self.pacing, PacingPolicy::Disabled) {
            return;
        }
        loop {
            let deadline = {
                let state = self
                    .next_slot
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                let now = tokio::time::Instant::now();
                state.cooldown_until.filter(|&until| until > now)
            };
            let Some(until) = deadline else {
                return;
            };
            tokio::time::sleep_until(until).await;
        }
    }

    pub(super) fn note_cooldown(&self, delay: Duration, interval: Option<Duration>) {
        if matches!(self.pacing, PacingPolicy::Disabled) {
            return;
        }
        let now = tokio::time::Instant::now();
        let Some(resume_at) = now.checked_add(delay) else {
            return;
        };
        let after_retry = interval
            .and_then(|step| resume_at.checked_add(step))
            .unwrap_or(resume_at);
        let mut state = self
            .next_slot
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if state.cooldown_until.is_none_or(|until| until < resume_at) {
            state.cooldown_until = Some(resume_at);
        }
        if state
            .next_slot
            .is_none_or(|scheduled| scheduled < after_retry)
        {
            state.next_slot = Some(after_retry);
        }
    }

    /// Executes `request` against `backend` (either a Runvil Gateway or direct
    /// Brave Search), applying validation and rate limiting before sending.
    ///
    /// # Errors
    /// Returns [`Error`] with [`ErrorCode::ToolInvalidArguments`] for invalid
    /// caller parameters, [`ErrorCode::Timeout`] when the deadline elapses,
    /// [`ErrorCode::Transport`] for connection or read failures, and
    /// [`ErrorCode::ToolBackend`] for non-2xx upstream responses or malformed
    /// payloads. Never exposes `api_key` in `prose`, `message`, or `Debug`.
    pub async fn search(
        &self,
        backend: &WebSearchResource,
        request: &SearchRequest,
    ) -> Result<SearchResults, Error> {
        let limit = self.effective_rate_limit(backend);
        match &backend.backend {
            BackendKind::Gateway { url, api_key } => {
                request.validate()?;
                if let Some(limit) = limit {
                    self.acquire_slot(limit).await;
                } else {
                    self.wait_active_cooldown().await;
                }
                self.search_gateway(
                    url,
                    api_key.as_ref().map(SecretString::expose_secret),
                    request,
                    limit,
                )
                .await
            }
            BackendKind::Brave { base_url, api_key } => {
                let prepared = brave::validate_brave_request(request)?;
                if let Some(limit) = limit {
                    self.acquire_slot(limit).await;
                } else {
                    self.wait_active_cooldown().await;
                }
                brave::execute_brave_search(
                    self,
                    base_url,
                    api_key.expose_secret(),
                    &prepared,
                    limit,
                )
                .await
            }
        }
    }

    async fn search_gateway(
        &self,
        url: &str,
        api_key: Option<&str>,
        request: &SearchRequest,
        limit: Option<RateLimit>,
    ) -> Result<SearchResults, Error> {
        let gateway_http = self.gateway_http.as_ref().map_err(Clone::clone)?;
        let started = tokio::time::Instant::now();
        let interval = limit.map(RateLimit::interval);
        let exchange = async {
            let mut attempt = 0;
            loop {
                let mut post = gateway_http.post(url).json(request);
                if let Some(key) = api_key.filter(|key| !key.is_empty()) {
                    post = post.bearer_auth(key);
                }
                let response = post.send().await.map_err(|err| {
                    if err.is_timeout() {
                        tool_error(ErrorCode::Timeout, "web_search: request timed out")
                    } else {
                        tool_error(ErrorCode::Transport, "web_search: request failed")
                    }
                })?;

                let status = response.status();
                if !status.is_success() {
                    let code = status.as_u16();
                    let headers = response.headers().clone();
                    let prose = format!("web_search: backend returned {code}");
                    let raw_opt = read_bounded_bytes(response, MAX_RETRY_BODY_BYTES).await;
                    let raw_slice = raw_opt.as_deref().unwrap_or(&[]);
                    let remaining = self.timeout.saturating_sub(started.elapsed());
                    if let Some(delay) =
                        search_retry_delay(attempt, code, &headers, raw_slice, remaining)
                    {
                        attempt += 1;
                        if matches!(code, 429 | 503) {
                            self.note_cooldown(delay, interval);
                        }
                        tokio::time::sleep(delay).await;
                        continue;
                    }
                    return match raw_opt {
                        Some(raw) => {
                            let capped = &raw[..raw.len().min(MAX_ERROR_BODY)];
                            let rendered = if capped.is_empty() {
                                "(empty body)".to_owned()
                            } else if let Some(key) = api_key {
                                sanitize_diagnostic(&brave::redact_error_body(code, capped, key))
                            } else {
                                sanitize_diagnostic(&String::from_utf8_lossy(capped))
                            };
                            Err(Error::new(
                                ErrorCode::ToolBackend,
                                format!("web_search: backend returned {code}: {rendered}"),
                                prose,
                            ))
                        }
                        None => Err(Error::new(
                            ErrorCode::ToolBackend,
                            format!(
                                "web_search: backend returned {code}, and its error body could not be read"
                            ),
                            prose,
                        )),
                    };
                }

                let body = read_capped(response, MAX_GATEWAY_RESPONSE_BYTES).await?;
                let results: SearchResults = serde_json::from_str(&body).map_err(|_| {
                    tool_error(
                        ErrorCode::ToolBackend,
                        "web_search: malformed search response",
                    )
                })?;
                if let Some(index) = results
                    .results
                    .iter()
                    .position(|item| item.url.trim().is_empty())
                {
                    return Err(tool_error(
                        ErrorCode::ToolBackend,
                        format!(
                            "web_search: malformed search response: result {index} has an empty url"
                        ),
                    ));
                }
                return Ok(results);
            }
        };

        tokio::time::timeout(self.timeout, exchange)
            .await
            .map_err(|_| tool_error(ErrorCode::Timeout, "web_search: request timed out"))?
    }
}

fn build_http_client(
    redirect: reqwest::redirect::Policy,
    use_system_proxy: bool,
) -> Result<reqwest::Client, Error> {
    let mut builder = reqwest::Client::builder()
        .tls_backend_rustls()
        .redirect(redirect);
    if !use_system_proxy {
        builder = builder.no_proxy();
    }
    builder.build().map_err(|err| {
        Error::specific(ErrorCode::Transport, "failed to initialize HTTP client").with_cause(&err)
    })
}

fn tool_error(code: ErrorCode, text: impl Into<String>) -> Error {
    let text = text.into();
    Error::new(code, text.clone(), text)
}

fn sanitize_diagnostic(body: &str) -> String {
    let mut out = String::with_capacity(body.len());
    for ch in body.chars() {
        match ch {
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            ch if ch.is_control() => {
                use std::fmt::Write as _;
                let _ = write!(out, "\\u{{{:04x}}}", u32::from(ch));
            }
            ch => out.push(ch),
        }
    }
    out
}

pub(super) async fn read_bounded_bytes(
    mut response: reqwest::Response,
    limit: usize,
) -> Option<Vec<u8>> {
    let mut buffer: Vec<u8> = Vec::new();
    while buffer.len() < limit {
        let chunk = response.chunk().await.ok()?;
        let Some(chunk) = chunk else { break };
        let take = (limit - buffer.len()).min(chunk.len());
        buffer.extend_from_slice(&chunk[..take]);
        if take < chunk.len() {
            break;
        }
    }
    Some(buffer)
}

async fn read_capped(mut response: reqwest::Response, limit: usize) -> Result<String, Error> {
    let mut buffer: Vec<u8> = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|err| {
        if err.is_timeout() {
            tool_error(ErrorCode::Timeout, "web_search: request timed out")
        } else {
            tool_error(ErrorCode::Transport, "web_search: reading response failed")
        }
    })? {
        if buffer.len() + chunk.len() > limit {
            return Err(tool_error(
                ErrorCode::ToolBackend,
                format!("web_search: response body exceeded {limit} bytes"),
            ));
        }
        buffer.extend_from_slice(&chunk);
    }
    String::from_utf8(buffer).map_err(|_| {
        tool_error(
            ErrorCode::ToolBackend,
            "web_search: response body was not valid UTF-8",
        )
    })
}

#[cfg(test)]
#[path = "search-tests.rs"]
mod tests;
