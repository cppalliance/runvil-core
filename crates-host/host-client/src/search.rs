//! Brave Web Search with shared per-key pacing.

mod brave;
mod resource;

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use host_resources::HostResources;
use runvil_types::{Error, ErrorCode, ErrorFact, with_fact};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::time::Instant;

pub use self::brave::{canonicalize_web_url, clean_web_url};
pub use self::resource::{DEFAULT_BRAVE_BASE_URL, WEB_SEARCH_RESOURCE, WebSearchResource};
use crate::retry::{
    MAX_RETRY_BODY_BYTES, extract_retry_delay, search_rate_limit_reason, search_retry_delay,
};

/// Canonical route path for rate-limited web search forwarding.
pub const ROUTE_SEARCH: &str = "/runvil/v1/search";

/// Maximum accepted `query` length in characters (Brave's documented cap).
const MAX_QUERY_LEN: usize = 400;

/// Inclusive upper bound on requested result `count`.
const MAX_COUNT: u32 = 20;

/// Inclusive upper bound on requested `max_snippets`.
const MAX_SNIPPETS: u32 = 3;

/// Maximum length in characters for free-form string parameters (`country`,
/// `search_lang`, and domain entries).
const MAX_STRING_LEN: usize = 128;

/// Maximum number of hostnames in `include_domains` or `exclude_domains`.
const MAX_DOMAINS: usize = 20;

/// Largest error body read from an upstream failure response, in bytes.
const MAX_ERROR_BODY: usize = 2000;

/// Default end-to-end deadline per search call.
const DEFAULT_SEARCH_TIMEOUT: Duration = Duration::from_secs(30);

/// Default spacing between direct Brave Search calls (`1.0` request/second).
const DEFAULT_BRAVE_INTERVAL: Duration = Duration::from_secs(1);

/// A search failure grouped by what went wrong. Each variant keeps the
/// redacted message from the search client for the caller to report.
#[derive(Debug, PartialEq, Eq)]
pub enum SearchFailure {
    /// The caller supplied invalid search arguments.
    InvalidArguments(String),
    /// The search service was unavailable or the request timed out.
    Transport(String),
    /// The backend rejected the request or returned an invalid response.
    Backend(String),
    /// Another failure, such as an invalid search resource.
    Other(String),
}

impl From<Error> for SearchFailure {
    fn from(error: Error) -> Self {
        match error.code {
            ErrorCode::ToolInvalidArguments => Self::InvalidArguments(error.message),
            ErrorCode::Transport | ErrorCode::Timeout => Self::Transport(error.message),
            ErrorCode::ToolBackend => Self::Backend(error.message),
            _ => Self::Other(error.message),
        }
    }
}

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
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub enum SearchFreshness {
    /// Past day (`"pd"`).
    #[serde(rename = "pd")]
    PastDay,
    /// Past week (`"pw"`).
    #[serde(rename = "pw")]
    PastWeek,
    /// Past month (`"pm"`).
    #[serde(rename = "pm")]
    PastMonth,
    /// Past year (`"py"`).
    #[serde(rename = "py")]
    PastYear,
}

impl SearchFreshness {
    /// Returns the wire token (`"pd"`, `"pw"`, `"pm"`, or `"py"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            SearchFreshness::PastDay => "pd",
            SearchFreshness::PastWeek => "pw",
            SearchFreshness::PastMonth => "pm",
            SearchFreshness::PastYear => "py",
        }
    }
}

/// SafeSearch filtering level for [`SearchRequest`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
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

/// Validated web-search arguments.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct SearchRequest {
    /// The search query.
    pub query: String,
    /// Maximum number of results (`1..=20`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub count: Option<u32>,
    /// Maximum extra snippets per result (`0..=3`); unset uses rank-tiered caps.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_snippets: Option<u32>,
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
            max_snippets: None,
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

    /// Validates query length, result count, country and language codes, and
    /// domain filter hostnames using the same rules applied before sending.
    ///
    /// # Errors
    /// Returns [`ErrorCode::ToolInvalidArguments`] naming the violated rule.
    pub fn validate(&self) -> Result<(), Error> {
        brave::validate_brave_request(self).map(|_| ())
    }

    pub(super) fn validate_bounds(&self) -> Result<(), Error> {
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
        if let Some(max_snippets) = self.max_snippets
            && max_snippets > MAX_SNIPPETS
        {
            return Err(invalid(format!(
                "web_search: max_snippets must be between 0 and {MAX_SNIPPETS}"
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

/// Cleaned web-search results for the caller.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct SearchResults {
    /// Normalized query string.
    pub query: String,
    /// Ordered result entries.
    pub results: Vec<SearchResult>,
}

/// One cleaned result entry inside [`SearchResults`].
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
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
    /// Site display name when present and non-redundant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub site_name: Option<String>,
    /// Additional snippets, omitted when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_snippets: Vec<String>,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct SearchScope([u8; 32]);

impl SearchScope {
    fn brave(key: &str) -> Self {
        Self(Sha256::digest(key.as_bytes()).into())
    }
}

/// Shared HTTP client for Brave web searches.
///
/// Clones share a connection pool and one send deadline per Brave key.
/// Changing the API root or rate preserves any remaining wait. A new key
/// starts independently.
/// Dropping a waiting request consumes no slot. Retries and authenticated
/// Brave redirects compete with other requests. A `Retry-After` delay or
/// HTTP date can outlast the rejected call.
#[derive(Clone)]
pub struct WebSearchClient {
    brave_http: reqwest::Client,
    timeout: Duration,
    pacing: Option<RateLimit>,
    deadlines: Arc<Mutex<HashMap<SearchScope, Instant>>>,
}

impl fmt::Debug for WebSearchClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WebSearchClient")
            .field("timeout", &self.timeout)
            .field("pacing", &self.pacing)
            .finish_non_exhaustive()
    }
}

impl WebSearchClient {
    /// Builds a [`WebSearchClient`] with a 30-second timeout, rustls TLS,
    /// system proxy support and one request per second per key.
    ///
    /// # Errors
    /// Returns [`ErrorCode::Transport`] if HTTP setup fails. Calling
    /// `try_new` again retries setup with the same system proxy policy.
    pub fn try_new() -> Result<WebSearchClient, Error> {
        Self::from_builder(reqwest::Client::builder())
    }

    fn from_builder(builder: reqwest::ClientBuilder) -> Result<WebSearchClient, Error> {
        let brave_http = builder
            .tls_backend_rustls()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|err| {
                Error::specific(ErrorCode::Transport, "failed to initialize HTTP client")
                    .with_cause(&err)
            })?;
        Ok(WebSearchClient {
            brave_http,
            timeout: DEFAULT_SEARCH_TIMEOUT,
            pacing: Some(RateLimit {
                interval: DEFAULT_BRAVE_INTERVAL,
            }),
            deadlines: Arc::default(),
        })
    }

    /// Overrides the exchange deadline, including retry waits. The initial
    /// wait for admission happens before the exchange starts.
    #[must_use]
    pub fn with_timeout(mut self, timeout: Duration) -> WebSearchClient {
        self.timeout = timeout;
        self
    }

    /// Sets this handle's default [`RateLimit`]. A resource's explicit
    /// rate takes precedence. All clones still respect the same deadlines.
    #[must_use]
    pub fn with_rate_limit(mut self, limit: RateLimit) -> WebSearchClient {
        self.pacing = Some(limit);
        self
    }

    /// Bypass shared spacing and cooldowns on this handle. The individual
    /// request still observes retry backoff and the exchange timeout.
    #[must_use]
    pub fn without_rate_limit(mut self) -> WebSearchClient {
        self.pacing = None;
        self
    }

    // Charge only the task that can send now. A sleep may be interrupted
    // by cancellation or outlast a change to the shared cooldown.
    async fn admit(&self, scope: SearchScope, limit: Option<RateLimit>) {
        if self.pacing.is_none() {
            return;
        }
        loop {
            let deadline = {
                let mut deadlines = self
                    .deadlines
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                let now = Instant::now();
                deadlines.retain(|_, until| *until > now);
                let Some(&until) = deadlines.get(&scope) else {
                    if let Some(next) = limit.and_then(|rate| now.checked_add(rate.interval)) {
                        deadlines.insert(scope, next);
                    }
                    return;
                };
                until
            };
            tokio::time::sleep_until(deadline).await;
        }
    }

    fn defer(&self, scope: SearchScope, from: Instant, delay: Duration) {
        if self.pacing.is_none() {
            return;
        }
        if let Some(until) = from.checked_add(delay) {
            let mut deadlines = self
                .deadlines
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let deadline = deadlines.entry(scope).or_insert(until);
            *deadline = (*deadline).max(until);
        }
    }

    // A server deadline belongs to all callers, even when this request
    // cannot retry. Publish it before the first fallible body read.
    async fn retry(
        &self,
        scope: SearchScope,
        started: Instant,
        attempt: u32,
        response: reqwest::Response,
        key: &str,
        private_path: &str,
    ) -> Result<(), Error> {
        let received = Instant::now();
        let code = response.status().as_u16();
        let busy = matches!(code, 429 | 503);
        let headers = response.headers().clone();
        if busy && let Some(delay) = extract_retry_delay(&headers, &[]) {
            self.defer(scope, received, delay);
        }
        let raw = read_bounded_bytes(response, MAX_RETRY_BODY_BYTES).await;
        let body = raw.as_deref().unwrap_or_default();
        let remaining = self.timeout.saturating_sub(started.elapsed());
        if let Some(delay) = search_retry_delay(attempt, code, &headers, body, remaining) {
            if busy {
                self.defer(scope, Instant::now(), delay);
            }
            tokio::time::sleep(delay).await;
            return Ok(());
        }
        if busy && let Some(delay) = extract_retry_delay(&headers, body) {
            self.defer(scope, received, delay);
        }
        let prose = format!("web_search: backend returned {code}");
        let reason = (code == 429).then(|| search_rate_limit_reason(&headers, body));
        let tag_reason = |err: Error| match reason {
            Some(reason) => with_fact(err, ErrorFact::Reason, reason),
            None => err,
        };
        let Some(bytes) = raw else {
            return Err(tag_reason(Error::new(
                ErrorCode::ToolBackend,
                format!("{prose}, and its error body could not be read"),
                prose,
            )));
        };
        let capped = &bytes[..bytes.len().min(MAX_ERROR_BODY)];
        let detail = if capped.is_empty() {
            "(empty body)".to_owned()
        } else {
            brave::redact_error_body(code, capped, key, private_path)
        };
        Err(tag_reason(Error::new(
            ErrorCode::ToolBackend,
            format!("{prose}: {}", sanitize_diagnostic(&detail)),
            prose,
        )))
    }

    /// Validates the request and applies the rate limit before sending it to Brave.
    ///
    /// An omitted `web` or `web.results` section or an empty results array
    /// means an empty search. A present section must have the expected type:
    /// an object for `web` and an array for `web.results`. Unusable entries
    /// in the array are skipped.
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
        self.search_filtered(backend, request, |_| true).await
    }

    /// Searches as in [`Self::search`], keeping only hits accepted by `keep`.
    ///
    /// `keep` sees cleaned hits that pass the domain filters, in response
    /// order. Only accepted hits take part in URL deduplication, the
    /// two-result limit per site and the requested `count`. The client
    /// uses later hits in the same response without fetching another page.
    ///
    /// ```text
    /// let client = WebSearchClient::try_new()?;
    /// let backend = WebSearchResource::from_resources_json(resources)?;
    /// let request = SearchRequest::new("rust async");
    /// let hits = client
    ///     .search_filtered(&backend, &request, |hit| !hit.title.is_empty())
    ///     .await?;
    /// ```
    ///
    /// # Errors
    /// Returns the same errors as [`Self::search`].
    pub async fn search_filtered(
        &self,
        backend: &WebSearchResource,
        request: &SearchRequest,
        keep: impl FnMut(&SearchResult) -> bool,
    ) -> Result<SearchResults, Error> {
        let prepared = brave::validate_brave_request(request)?;
        let limit = self
            .pacing
            .map(|default| backend.rate_limit().unwrap_or(default));
        brave::execute_brave_search(
            self,
            &backend.base_url,
            backend.api_key.expose_secret(),
            &prepared,
            limit,
            keep,
        )
        .await
    }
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

/// Offers Brave Search to trusted C Plugins under `runvil/web-search`.
/// Each receiving Plugin can read the subscription key when a call starts.
///
/// `current` is evaluated once at the start of each C tool call and must
/// return immediately. Returning `None` omits `runvil/web-search` from that call.
///
/// # Errors
/// Returns [`ErrorCode::InvalidValue`] with reason `duplicate_name` when
/// `resources` already offers `runvil/web-search`, leaving `resources` unchanged.
pub fn provide_web_search(
    resources: &mut HostResources,
    current: impl Fn() -> Option<WebSearchResource> + Send + Sync + 'static,
) -> Result<(), Error> {
    resources.provide(WEB_SEARCH_RESOURCE, move || web_search_entry(&current))
}

fn web_search_entry(current: &impl Fn() -> Option<WebSearchResource>) -> Option<Value> {
    serde_json::to_value(current()?).ok()
}

#[cfg(test)]
#[path = "search-tests.rs"]
mod tests;
