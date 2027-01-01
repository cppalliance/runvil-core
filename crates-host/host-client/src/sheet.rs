//! Bounded, unauthenticated HTTPS fetcher for `cloud-provider-models.json.gz`.
//!
//! Spawns no background tasks and attaches no credentials or cookies. GitHub
//! Releases redirects downloads to `release-assets.githubusercontent.com`, so
//! redirects are followed up to a small bound while enforcing HTTPS (allowing
//! loopback HTTP only when the caller explicitly passes a loopback test URL).

use std::time::Duration;

use host_providers::ModelSheet;
use reqwest::header::{ETAG, HeaderValue, IF_NONE_MATCH};
use reqwest::redirect::Policy;
use runvil_types::{Error, classify_http_failure};
use tokio::time;
use url::{Host, Url};

use crate::transport::{from_elapsed, from_reqwest};
use crate::wire::stream::read_body_capped;

/// Stable rolling-release URL for the deterministic gzipped schema v2 sheet.
pub const DEFAULT_MODEL_SHEET_URL: &str = "https://github.com/cppalliance/runvil-cloud-providers/releases/download/models/cloud-provider-models.json.gz";

const MAX_COMPRESSED_SHEET_BYTES: u64 = 2 * 1024 * 1024;
const MAX_REDIRECTS: usize = 5;

/// Outcome of fetching a schema v2 model sheet with an optional ETag.
#[derive(Debug, Clone)]
pub enum ModelSheetFetch {
    /// Upstream returned HTTP 304; the cached sheet remains current.
    NotModified,
    /// Upstream returned a validated schema v2 sheet alongside its untouched
    /// gzipped wire bytes and optional `ETag` header value.
    Updated {
        /// Parsed and validated schema v2 sheet.
        sheet: ModelSheet,
        /// Exact compressed response bytes ready for atomic cache storage.
        raw_gzip: Vec<u8>,
        /// Optional `ETag` header returned by the server for conditional retries.
        etag: Option<String>,
    },
}

/// Fetches and validates a gzip-compressed schema v2 model sheet from `url`.
///
/// Sends `If-None-Match` when `etag` is supplied, enforces a 2 MiB ceiling on
/// the compressed body, and validates the payload via [`ModelSheet::parse_gzip`]
/// (16 MiB decompressed cap) before returning [`ModelSheetFetch::Updated`].
///
/// # Errors
/// Returns [`Error`] for an invalid or non-HTTPS URL (except loopback HTTP for
/// tests), redirect policy violations, transport or timeout failures, non-2xx
/// responses other than 304, oversize bodies, or invalid gzip/sheet payloads.
pub async fn fetch_model_sheet(
    url: &str,
    etag: Option<&str>,
    timeout: Duration,
) -> Result<ModelSheetFetch, Error> {
    let parsed = validate_sheet_url(url)?;
    let allow_loopback_http = parsed.scheme() == "http" && is_loopback_url(&parsed);
    let redirect = Policy::custom(move |attempt| {
        if attempt.previous().len() >= MAX_REDIRECTS {
            return attempt.error("model sheet download exceeded redirect limit");
        }
        let next = attempt.url();
        let allowed_scheme = next.scheme() == "https"
            || (allow_loopback_http && next.scheme() == "http" && is_loopback_url(next));
        if !allowed_scheme || !next.username().is_empty() || next.password().is_some() {
            return attempt.error("model sheet redirect target was rejected");
        }
        attempt.follow()
    });
    let client = reqwest::Client::builder()
        .tls_backend_rustls()
        .redirect(redirect)
        .build()
        .map_err(|err| from_reqwest(err.without_url()))?;

    let mut req = client.get(parsed);
    if let Some(value) = etag.map(str::trim).filter(|s| !s.is_empty())
        && let Ok(header) = HeaderValue::from_str(value)
    {
        req = req.header(IF_NONE_MATCH, header);
    }

    let mut response = time::timeout(timeout, req.send())
        .await
        .map_err(from_elapsed)?
        .map_err(|err| from_reqwest(err.without_url()))?;

    let status = response.status();
    if status == reqwest::StatusCode::NOT_MODIFIED {
        return Ok(ModelSheetFetch::NotModified);
    }
    if !status.is_success() {
        return Err(classify_http_failure(
            status.as_u16(),
            "",
            "(body omitted)",
            false,
        ));
    }

    let response_etag = response
        .headers()
        .get(ETAG)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let content_length = response.content_length();
    let raw_gzip = read_body_capped(
        async move || {
            time::timeout(timeout, response.chunk())
                .await
                .map_err(from_elapsed)?
                .map_err(|err| from_reqwest(err.without_url()))
        },
        content_length,
        MAX_COMPRESSED_SHEET_BYTES,
        "model sheet body",
    )
    .await?;

    let sheet = ModelSheet::parse_gzip(&raw_gzip)?;
    Ok(ModelSheetFetch::Updated {
        sheet,
        raw_gzip,
        etag: response_etag,
    })
}

fn validate_sheet_url(raw: &str) -> Result<Url, Error> {
    let parsed = Url::parse(raw.trim()).map_err(|err| {
        Error::setup(
            "invalid_config",
            format!("model sheet URL is not a valid URL: {err}"),
        )
    })?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(Error::setup(
            "invalid_config",
            "model sheet URL must not embed credentials",
        ));
    }
    if parsed.fragment().is_some() {
        return Err(Error::setup(
            "invalid_config",
            "model sheet URL must not contain a fragment",
        ));
    }
    let allowed =
        parsed.scheme() == "https" || (parsed.scheme() == "http" && is_loopback_url(&parsed));
    if !allowed {
        return Err(Error::setup(
            "invalid_config",
            "model sheet URL must use https (or loopback http for local tests)",
        ));
    }
    Ok(parsed)
}

fn is_loopback_url(url: &Url) -> bool {
    match url.host() {
        Some(Host::Domain(domain)) => domain.trim_end_matches('.') == "localhost",
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

#[cfg(test)]
#[path = "sheet-tests.rs"]
mod tests;
