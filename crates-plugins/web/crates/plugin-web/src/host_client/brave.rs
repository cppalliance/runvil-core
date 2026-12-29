//! Direct Brave Web Search transport, redirect credential isolation, HTML/entity
//! text cleaning, tracking-parameter removal, domain filtering, per-host
//! deduplication, and API-key error redaction.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;

use reqwest::header::HeaderValue;
use serde_json::{Map, Value};
use url::Url;

use super::types::{Error, ErrorCode};
use super::{
    RateLimit, SafeSearch, SearchFreshness, SearchRequest, SearchResult, SearchResults,
    SearchScope, WebSearchClient, read_capped, tool_error,
};

/// Header carrying the Brave Search subscription credential.
const SUBSCRIPTION_TOKEN_HEADER: &str = "x-subscription-token";

/// Maximum results Brave's Web Search API accepts per request.
const BRAVE_MAX_COUNT: u32 = 20;

/// Default result count when the caller omits `count`.
const DEFAULT_RESULT_COUNT: u32 = 10;

/// Maximum results kept from a single hostname for result diversity.
const MAX_PER_HOST: usize = 2;

/// Maximum redirects followed for a direct Brave request.
const MAX_REDIRECTS: usize = 5;

/// Maximum raw Brave JSON response size (8 MiB).
const MAX_BRAVE_RESPONSE_BYTES: usize = 8 * 1024 * 1024;

/// Field character caps applied to cleaned Brave result text.
const MAX_TITLE_CHARS: usize = 512;
const MAX_DESCRIPTION_CHARS: usize = 512;
const MAX_SNIPPETS: usize = 3;
const MAX_SNIPPET_CHARS: usize = 480;
const MIN_OVERLAP_CHARS: usize = 30;
const MAX_AGE_CHARS: usize = 64;
const MAX_URL_CHARS: usize = 2048;

/// Unambiguous tracking query parameters stripped case-insensitively alongside `utm_*`.
const TRACKING_PARAMS: [&str; 17] = [
    "fbclid",
    "gclid",
    "srsltid",
    "msclkid",
    "yclid",
    "igshid",
    "igsh",
    "gbraid",
    "wbraid",
    "twclid",
    "ttclid",
    "li_fat_id",
    "_hsenc",
    "_hsmi",
    "mkt_tok",
    "mc_cid",
    "mc_eid",
];

/// Redaction marker replacing any occurrence of the subscription key.
const REDACTED: &str = "<redacted>";

/// Shortest prefix of a credential redacted at the truncated tail of an error.
const SHORTEST_REDACTED_TAIL: usize = 4;

/// Longest HTML entity name or numeric body inspected between `&` and `;`.
const LONGEST_ENTITY: usize = 10;

/// Named HTML character references decoded in Brave titles and snippets.
const NAMED_ENTITIES: [(&str, char); 13] = [
    ("amp", '&'),
    ("lt", '<'),
    ("gt", '>'),
    ("quot", '"'),
    ("apos", '\''),
    ("nbsp", '\u{a0}'),
    ("lsquo", '\u{2018}'),
    ("rsquo", '\u{2019}'),
    ("ldquo", '\u{201c}'),
    ("rdquo", '\u{201d}'),
    ("ndash", '\u{2013}'),
    ("mdash", '\u{2014}'),
    ("hellip", '\u{2026}'),
];

/// Validated parameters ready for a direct Brave query and post-filtering.
pub(super) struct ValidatedBraveQuery {
    query: String,
    count: u32,
    max_snippets: Option<u32>,
    freshness: Option<SearchFreshness>,
    safesearch: Option<SafeSearch>,
    country: Option<String>,
    search_lang: Option<String>,
    include_domains: Vec<String>,
    exclude_domains: Vec<String>,
}

/// Validates `request` against Brave's country, language, and domain rules
/// before acquiring a rate-limit slot or opening a connection.
pub(super) fn validate_brave_request(
    request: &SearchRequest,
) -> Result<ValidatedBraveQuery, Error> {
    request.validate_bounds()?;
    let country = match &request.country {
        None => None,
        Some(code) => {
            let trimmed = code.trim();
            if trimmed.len() != 2 || !trimmed.bytes().all(|b| b.is_ascii_alphabetic()) {
                return Err(tool_error(
                    ErrorCode::ToolInvalidArguments,
                    "web_search: country must be two ASCII letters",
                ));
            }
            Some(trimmed.to_owned())
        }
    };
    let search_lang = match &request.search_lang {
        None => None,
        Some(lang) => {
            let trimmed = lang.trim();
            if !(2..=3).contains(&trimmed.len())
                || !trimmed.bytes().all(|b| b.is_ascii_alphabetic())
            {
                return Err(tool_error(
                    ErrorCode::ToolInvalidArguments,
                    "web_search: search_lang must be two or three ASCII letters",
                ));
            }
            Some(trimmed.to_owned())
        }
    };
    let include_domains = normalize_domains("include_domains", request.include_domains.as_deref())?;
    let exclude_domains = normalize_domains("exclude_domains", request.exclude_domains.as_deref())?;
    Ok(ValidatedBraveQuery {
        query: request.query.trim().to_owned(),
        count: request
            .count
            .unwrap_or(DEFAULT_RESULT_COUNT)
            .clamp(1, BRAVE_MAX_COUNT),
        max_snippets: request.max_snippets,
        freshness: request.freshness,
        safesearch: request.safesearch,
        country,
        search_lang,
        include_domains,
        exclude_domains,
    })
}

fn normalize_domains(field: &str, domains: Option<&[String]>) -> Result<Vec<String>, Error> {
    let Some(domains) = domains else {
        return Ok(Vec::new());
    };
    let mut out = Vec::with_capacity(domains.len());
    for raw in domains {
        let trimmed = raw.trim().trim_end_matches('.');
        if !is_domain(trimmed) {
            return Err(tool_error(
                ErrorCode::ToolInvalidArguments,
                format!("web_search: {field} contains an invalid hostname"),
            ));
        }
        out.push(trimmed.to_ascii_lowercase());
    }
    Ok(out)
}

fn is_domain(value: &str) -> bool {
    let valid_label = |label: &str| {
        (1..=63).contains(&label.len())
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    };
    value.len() <= 253 && value.split('.').count() >= 2 && value.split('.').all(valid_label)
}

/// Executes one direct Brave Web Search call under `client.timeout`, retrying
/// transient `429` and `502..=504` responses, stripping `X-Subscription-Token`
/// across any off-origin redirect, and redacting `api_key` from all error
/// messages.
pub(super) async fn execute_brave_search(
    client: &WebSearchClient,
    base_url: &str,
    api_key: &str,
    prepared: &ValidatedBraveQuery,
    limit: Option<RateLimit>,
    keep: impl FnMut(&SearchResult) -> bool,
) -> Result<SearchResults, Error> {
    let mut url = Url::parse(&format!("{}/web/search", base_url.trim_end_matches('/')))
        .map_err(|_| tool_error(ErrorCode::Transport, "web_search: invalid Brave base URL"))?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return Err(tool_error(
            ErrorCode::Transport,
            "web_search: invalid Brave base URL",
        ));
    }
    let fetch_count = prepared
        .count
        .saturating_mul(3)
        .min(BRAVE_MAX_COUNT)
        .clamp(1, BRAVE_MAX_COUNT);
    {
        let mut query = url.query_pairs_mut();
        query.append_pair("q", &prepared.query);
        query.append_pair("count", &fetch_count.to_string());
        if let Some(freshness) = prepared.freshness {
            query.append_pair("freshness", freshness.as_str());
        }
        if let Some(safesearch) = prepared.safesearch {
            query.append_pair("safesearch", safesearch.as_str());
        }
        if let Some(country) = &prepared.country {
            query.append_pair("country", country);
        }
        if let Some(lang) = &prepared.search_lang {
            query.append_pair("search_lang", lang);
        }
        if prepared.max_snippets != Some(0) {
            query.append_pair("extra_snippets", "true");
        }
    }

    let mut token = HeaderValue::from_str(api_key).map_err(|_| {
        tool_error(
            ErrorCode::ToolOther,
            "web_search: Brave API key cannot be encoded in an HTTP header",
        )
    })?;
    token.set_sensitive(true);

    let scope = SearchScope::brave(api_key);
    let private_path = url.path().strip_suffix("/web/search").unwrap_or_default();
    client.admit(scope, limit).await;
    let started = tokio::time::Instant::now();
    let timeout = client.timeout;
    let exchange = async {
        let mut attempt = 0;
        loop {
            let response =
                send_following_safe_redirects(&client.brave_http, url.clone(), &token, || {
                    client.admit(scope, limit)
                })
                .await?;
            if !response.status().is_success() {
                client
                    .retry(scope, started, attempt, response, api_key, private_path)
                    .await?;
                attempt += 1;
                client.admit(scope, limit).await;
                continue;
            }
            let body = read_capped(response, MAX_BRAVE_RESPONSE_BYTES).await?;
            let raw_hits = parse_brave_results(body.as_bytes())?;
            return Ok(clean_and_filter_results(prepared, raw_hits, keep));
        }
    };

    tokio::time::timeout(timeout, exchange)
        .await
        .map_err(|_| tool_error(ErrorCode::Timeout, "web_search: request timed out"))?
}

async fn send_following_safe_redirects<F: Future<Output = ()>>(
    client: &reqwest::Client,
    initial_url: Url,
    token: &HeaderValue,
    admit_redirect: impl Fn() -> F,
) -> Result<reqwest::Response, Error> {
    let origin = (
        initial_url.scheme().to_owned(),
        initial_url
            .host_str()
            .unwrap_or_default()
            .to_ascii_lowercase(),
        initial_url.port_or_known_default(),
    );
    let mut current_url = initial_url;
    let mut send_token = true;

    for hop in 0..=MAX_REDIRECTS {
        let mut builder = client
            .get(current_url.clone())
            .header(reqwest::header::ACCEPT, "application/json");
        if send_token {
            // The caller admitted the first request of this attempt. A
            // redirect that keeps the credential spends another request.
            if hop != 0 {
                admit_redirect().await;
            }
            builder = builder.header(SUBSCRIPTION_TOKEN_HEADER, token.clone());
        }
        let response = builder.send().await.map_err(|err| {
            if err.is_timeout() {
                tool_error(ErrorCode::Timeout, "web_search: request timed out")
            } else {
                tool_error(ErrorCode::Transport, "web_search: request failed")
            }
        })?;
        let status = response.status();
        if !status.is_redirection() {
            return Ok(response);
        }
        let Some(location) = response
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|v| v.to_str().ok())
        else {
            return Err(tool_error(
                ErrorCode::ToolBackend,
                "web_search: redirect omitted Location header",
            ));
        };
        let next_url = current_url.join(location).map_err(|_| {
            tool_error(
                ErrorCode::ToolBackend,
                "web_search: redirect Location was not a valid URL",
            )
        })?;
        if !matches!(next_url.scheme(), "http" | "https") || next_url.host_str().is_none() {
            return Err(tool_error(
                ErrorCode::Transport,
                "web_search: redirect targeted a disallowed URL scheme",
            ));
        }
        let same_origin = next_url.scheme() == origin.0
            && next_url
                .host_str()
                .is_some_and(|h| h.eq_ignore_ascii_case(&origin.1))
            && next_url.port_or_known_default() == origin.2;
        send_token = send_token && same_origin;
        current_url = next_url;
    }

    Err(tool_error(
        ErrorCode::Transport,
        "web_search: too many redirects",
    ))
}

#[derive(Default)]
struct RawHit {
    url: String,
    title: Option<String>,
    description: Option<String>,
    age: Option<String>,
    site_name: Option<String>,
    extra_snippets: Vec<String>,
}

fn parse_brave_results(body: &[u8]) -> Result<Vec<RawHit>, Error> {
    let malformed = || {
        tool_error(
            ErrorCode::ToolBackend,
            "web_search: malformed search response",
        )
    };
    let Ok(Value::Object(root)) = serde_json::from_slice::<Value>(body) else {
        return Err(malformed());
    };
    let Some(web_value) = root.get("web") else {
        return Ok(Vec::new());
    };
    let Value::Object(web) = web_value else {
        return Err(malformed());
    };
    let Some(results_value) = web.get("results") else {
        return Ok(Vec::new());
    };
    let Value::Array(items) = results_value else {
        return Err(malformed());
    };
    Ok(items
        .iter()
        .filter_map(Value::as_object)
        .filter_map(parse_one_hit)
        .collect())
}

fn parse_one_hit(entry: &Map<String, Value>) -> Option<RawHit> {
    let url = entry.get("url")?.as_str()?.to_owned();
    let str_field = |key: &str| entry.get(key).and_then(Value::as_str).map(str::to_owned);
    let site_name = entry
        .get("profile")
        .and_then(|p| p.get("name"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let extra_snippets = entry
        .get("extra_snippets")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    Some(RawHit {
        url,
        title: str_field("title"),
        description: str_field("description"),
        age: str_field("age"),
        site_name,
        extra_snippets,
    })
}

fn clean_and_filter_results(
    prepared: &ValidatedBraveQuery,
    raw_hits: Vec<RawHit>,
    mut keep: impl FnMut(&SearchResult) -> bool,
) -> SearchResults {
    let limit = usize::try_from(prepared.count).unwrap_or(usize::MAX);
    let mut seen_urls: HashSet<String> = HashSet::new();
    let mut per_host: HashMap<String, usize> = HashMap::new();
    let mut results: Vec<SearchResult> = raw_hits
        .into_iter()
        .filter_map(clean_hit)
        .filter(|(_, host, _)| domain_matches(host, prepared))
        .filter(|(hit, _, _)| keep(hit))
        .filter(|(hit, _, _)| seen_urls.insert(hit.url.clone()))
        .filter(|(_, _, host_group)| {
            let seen = per_host.entry(host_group.clone()).or_default();
            *seen += 1;
            *seen <= MAX_PER_HOST
        })
        .map(|(hit, _, _)| hit)
        .take(limit)
        .collect();
    post_process_results(&mut results, prepared.max_snippets);
    SearchResults {
        query: prepared.query.clone(),
        results,
    }
}

fn clean_hit(raw: RawHit) -> Option<(SearchResult, String, String)> {
    let clean_opt = |text: Option<String>, cap: usize| clean_text(&text.unwrap_or_default(), cap);
    let non_empty = |text: String| (!text.is_empty()).then_some(text);

    let mut parsed = Url::parse(raw.url.trim()).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    clean_web_url(&mut parsed);
    let host = parsed
        .host_str()?
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if host.is_empty() {
        return None;
    }
    let url = String::from(parsed);
    if url.chars().count() > MAX_URL_CHARS {
        return None;
    }

    let title = clean_opt(raw.title, MAX_TITLE_CHARS);
    let description =
        clean_snippet_text(&raw.description.unwrap_or_default(), MAX_DESCRIPTION_CHARS);
    let age = non_empty(clean_opt(raw.age, MAX_AGE_CHARS));
    let profile_site = non_empty(clean_opt(raw.site_name, usize::MAX));
    let host_group = host
        .strip_prefix("www.")
        .filter(|rest| !rest.is_empty())
        .unwrap_or(&host)
        .to_owned();
    let site_name = profile_site.filter(|name| !is_redundant_site_name(name, &host_group, &title));
    let extra_snippets = raw
        .extra_snippets
        .iter()
        .take(MAX_SNIPPETS)
        .map(|snippet| clean_snippet_text(snippet, MAX_SNIPPET_CHARS))
        .filter(|snippet| !snippet.is_empty())
        .collect();

    Some((
        SearchResult {
            title,
            url,
            description,
            age,
            site_name,
            extra_snippets,
        },
        host,
        host_group,
    ))
}

pub(super) fn is_redundant_site_name(name: &str, host_group: &str, title: &str) -> bool {
    let lower = name.trim().to_lowercase();
    if lower == host_group {
        return true;
    }
    if host_group
        .split('.')
        .next()
        .is_some_and(|label| !label.is_empty() && lower == label)
    {
        return true;
    }
    [" - ", " | ", " : "].iter().any(|sep| {
        title
            .rsplit_once(sep)
            .is_some_and(|(_, suffix)| suffix.trim().to_lowercase() == lower)
    })
}

/// Applies intra-hit snippet deduplication, rank-tiered snippet slicing (or
/// `max_snippets_override`), and description-vs-snippet deduplication.
fn post_process_results(results: &mut [SearchResult], max_snippets_override: Option<u32>) {
    for (idx, hit) in results.iter_mut().enumerate() {
        let cap = match max_snippets_override {
            Some(k) => usize::try_from(k).unwrap_or(usize::MAX).min(MAX_SNIPPETS),
            None => match idx + 1 {
                1..=3 => 2,
                4..=6 => 1,
                _ => 0,
            },
        };
        let mut kept: Vec<(String, String)> = Vec::new();
        for snippet in std::mem::take(&mut hit.extra_snippets) {
            let cand_norm = normalize_probe(&snippet);
            if cand_norm.is_empty() {
                continue;
            }
            let cand_len = cand_norm.chars().count();
            if kept.iter().any(|(_, existing)| {
                existing.chars().count() >= cand_len && is_covered_by(&cand_norm, existing)
            }) {
                continue;
            }
            let mut replaced = None;
            let mut pos = 0;
            while pos < kept.len() {
                let existing_len = kept[pos].1.chars().count();
                if cand_len > existing_len && is_covered_by(&kept[pos].1, &cand_norm) {
                    if replaced.is_none() {
                        kept[pos] = (snippet.clone(), cand_norm.clone());
                        replaced = Some(pos);
                        pos += 1;
                    } else {
                        kept.remove(pos);
                    }
                } else {
                    pos += 1;
                }
            }
            if replaced.is_none() {
                kept.push((snippet, cand_norm));
            }
        }
        // Slice to the rank cap before clearing description so a hit with no
        // surviving snippets always keeps its description.
        kept.truncate(cap);
        if !kept.is_empty() {
            let desc_norm = normalize_probe(&hit.description);
            let desc_len = desc_norm.chars().count();
            if !desc_norm.is_empty() {
                if kept.iter().any(|(_, snip_norm)| {
                    snip_norm.chars().count() >= desc_len && is_covered_by(&desc_norm, snip_norm)
                }) {
                    hit.description.clear();
                } else {
                    kept.retain(|(_, snip_norm)| {
                        !(desc_len > snip_norm.chars().count()
                            && is_covered_by(snip_norm, &desc_norm))
                    });
                }
            }
        }
        hit.extra_snippets = kept.into_iter().map(|(snippet, _)| snippet).collect();
    }
}

fn normalize_probe(text: &str) -> String {
    let collapsed = text
        .split_ascii_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    collapsed
        .trim_end_matches(['.', '\u{2026}', ' '])
        .to_owned()
}

fn is_covered_by(shorter_norm: &str, longer_norm: &str) -> bool {
    if shorter_norm == longer_norm {
        return true;
    }
    let shorter_len = shorter_norm.chars().count();
    if shorter_len < MIN_OVERLAP_CHARS {
        return false;
    }
    if longer_norm.contains(shorter_norm) {
        return true;
    }
    let prefix_len = shorter_len.saturating_mul(80) / 100;
    let prefix_end = shorter_norm
        .char_indices()
        .nth(prefix_len)
        .map_or(shorter_norm.len(), |(idx, _)| idx);
    longer_norm.contains(&shorter_norm[..prefix_end])
}

fn domain_matches(host: &str, prepared: &ValidatedBraveQuery) -> bool {
    let within = |domain: &String| {
        host == domain
            || host
                .strip_suffix(domain.as_str())
                .is_some_and(|prefix| prefix.ends_with('.'))
    };
    (prepared.include_domains.is_empty() || prepared.include_domains.iter().any(within))
        && !prepared.exclude_domains.iter().any(within)
}

/// Cleans a parsed web [`Url`] in place for citation and deduplication:
/// removes `#fragment`, strips default `http:80` / `https:443` ports, ensures
/// an `http`/`https` authority root path is `/`, and case-insensitively drops
/// unambiguous tracking query parameters (`utm_*`, `fbclid`, `gclid`,
/// `srsltid`, `msclkid`, `yclid`, `igshid`, `igsh`, `gbraid`, `wbraid`,
/// `twclid`, `ttclid`, `li_fat_id`, `_hsenc`, `_hsmi`, `mkt_tok`, `mc_cid`,
/// `mc_eid`), omitting `?` when no query parameters remain.
pub fn clean_web_url(url: &mut Url) {
    url.set_fragment(None);
    if matches!(
        (url.scheme(), url.port()),
        ("http", Some(80)) | ("https", Some(443))
    ) {
        let _ = url.set_port(None);
    }
    if matches!(url.scheme(), "http" | "https") && url.path().is_empty() {
        url.set_path("/");
    }
    if let Some(raw_query) = url.query() {
        let kept: Vec<&str> = raw_query
            .split('&')
            .filter(|pair| {
                let name = pair.split_once('=').map_or(*pair, |(name, _)| name);
                !name.is_empty() && !is_tracking_param(name)
            })
            .collect();
        if kept.is_empty() {
            url.set_query(None);
        } else {
            let joined = kept.join("&");
            if joined != raw_query {
                url.set_query(Some(&joined));
            }
        }
    }
}

/// Parses `raw` as an `http` or `https` URL with a non-empty host, applies
/// [`clean_web_url`], and returns the canonicalized URL string.
#[must_use]
pub fn canonicalize_web_url(raw: &str) -> Option<String> {
    let mut parsed = Url::parse(raw.trim()).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    if parsed
        .host_str()
        .map(|host| host.trim_end_matches('.'))
        .is_none_or(str::is_empty)
    {
        return None;
    }
    clean_web_url(&mut parsed);
    Some(parsed.into())
}

fn is_tracking_param(name: &str) -> bool {
    name.as_bytes()
        .get(..4)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"utm_"))
        || TRACKING_PARAMS
            .iter()
            .any(|known| name.eq_ignore_ascii_case(known))
}

fn clean_text(raw: &str, limit: usize) -> String {
    let collapsed = strip_markup(raw)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    truncate_clean(&decode_entities(&collapsed), limit)
}

fn clean_snippet_text(raw: &str, limit: usize) -> String {
    let decoded = decode_entities(&strip_markup(raw));
    let stripped = strip_numeric_footnotes(&decoded);
    let collapsed = stripped.split_whitespace().collect::<Vec<_>>().join(" ");
    truncate_clean(&collapsed, limit)
}

/// Removes inline numeric citation brackets `[N]` (1..=4 ASCII digits) while
/// leaving non-numeric brackets such as `[PDF]` or `[sic]` intact.
fn strip_numeric_footnotes(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'[' {
            let mut j = i + 1;
            while j < bytes.len() && bytes[j].is_ascii_digit() && j - (i + 1) < 4 {
                j += 1;
            }
            let digits = j - (i + 1);
            if (1..=4).contains(&digits) && j < bytes.len() && bytes[j] == b']' {
                i = j + 1;
                continue;
            }
        }
        let Some(ch) = text[i..].chars().next() else {
            break;
        };
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Truncates `text` to at most `limit` characters, reserving 3 chars for
/// `"..."` and preferring a sentence terminator (>= 65% of budget) or ASCII
/// whitespace (>= 70% of budget) over a mid-word cut.
pub(super) fn truncate_clean(text: &str, limit: usize) -> String {
    if limit == 0 {
        return String::new();
    }
    if text.chars().count() <= limit {
        return text.to_owned();
    }
    if limit <= 3 {
        return ".".repeat(limit);
    }
    let budget = limit - 3;
    let head: String = text.chars().take(budget).collect();
    let tail = &text[head.len()..];
    let sentence_floor = budget.saturating_mul(65) / 100;
    let word_floor = budget.saturating_mul(70) / 100;

    let trailing_sentence =
        (head.ends_with(['.', '!', '?']) && tail.starts_with(' ') && budget >= sentence_floor)
            .then_some(head.len());
    let sentence_cut = head
        .char_indices()
        .enumerate()
        .filter_map(|(char_idx, (byte_idx, ch))| {
            let end_bytes = byte_idx + ch.len_utf8();
            if matches!(ch, '.' | '!' | '?')
                && head[end_bytes..].starts_with(' ')
                && char_idx + 1 >= sentence_floor
            {
                Some(end_bytes)
            } else {
                None
            }
        })
        .last();

    let cut = trailing_sentence
        .or(sentence_cut)
        .or_else(|| {
            if tail
                .chars()
                .next()
                .is_some_and(|ch| ch.is_ascii_whitespace())
                && budget >= word_floor
            {
                return Some(head.len());
            }
            head.char_indices()
                .enumerate()
                .filter_map(|(char_idx, (byte_idx, ch))| {
                    (ch.is_ascii_whitespace() && char_idx >= word_floor).then_some(byte_idx)
                })
                .last()
        })
        .unwrap_or(head.len());

    let mut out = head[..cut]
        .trim_end_matches(|ch: char| {
            ch.is_ascii_whitespace() || matches!(ch, ',' | ';' | ':' | '-')
        })
        .to_owned();
    if out.is_empty() {
        out = head;
    }
    out.push_str("...");
    out
}

fn strip_markup(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(at) = rest.find('<') {
        let (before, from) = rest.split_at(at);
        out.push_str(before);
        let opens_tag = from
            .chars()
            .nth(1)
            .is_some_and(|next| next.is_ascii_alphabetic() || matches!(next, '/' | '!' | '?'));
        if !opens_tag {
            out.push('<');
            rest = from.get(1..).unwrap_or_default();
            continue;
        }
        let Some(end) = from.find('>') else {
            rest = from;
            break;
        };
        rest = from.get(end + 1..).unwrap_or_default();
    }
    out.push_str(rest);
    out
}

fn decode_entities(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('&') {
        let (before, from) = rest.split_at(at);
        out.push_str(before);
        let after = from.get(1..).unwrap_or_default();
        let decoded = after
            .char_indices()
            .take(LONGEST_ENTITY + 1)
            .find(|&(_, ch)| ch == ';')
            .and_then(|(end, _)| Some((resolve_entity(after.get(..end)?)?, end)));
        if let Some((ch, end)) = decoded {
            out.push(ch);
            rest = after.get(end + 1..).unwrap_or_default();
        } else {
            out.push('&');
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

fn resolve_entity(name: &str) -> Option<char> {
    if let Some(number) = name.strip_prefix('#') {
        if number.contains('+') {
            return None;
        }
        let code = match number.strip_prefix(['x', 'X']) {
            Some(hex) => u32::from_str_radix(hex, 16).ok()?,
            None => number.parse().ok()?,
        };
        return char::from_u32(code).filter(|ch| !ch.is_control());
    }
    NAMED_ENTITIES
        .iter()
        .find(|(known, _)| *known == name)
        .map(|&(_, ch)| ch)
}

/// Extracts and redacts any literal, JSON-escaped, percent-encoded, or
/// truncated-tail occurrence of `key` in a non-2xx Brave error payload.
pub(super) fn redact_error_body(
    status_code: u16,
    body: &[u8],
    key: &str,
    private_path: &str,
) -> String {
    let json_message = if let Ok(v) = serde_json::from_slice::<Value>(body) {
        v.get("error")
            .and_then(|e| e.get("message").or_else(|| e.get("detail")))
            .and_then(Value::as_str)
            .map(str::to_owned)
    } else {
        None
    };
    let extracted = json_message.unwrap_or_else(|| String::from_utf8_lossy(body).into_owned());
    let text = if extracted.trim().is_empty() {
        format!("(empty body, status {status_code})")
    } else {
        extracted
    };
    redact_secret(redact_secret(text, key), private_path.trim_matches('/'))
}

fn redact_secret(mut text: String, key: &str) -> String {
    if key.is_empty() {
        return text;
    }
    let forms = secret_forms(key);
    for form in &forms {
        text = text.replace(form.as_str(), REDACTED);
    }
    let tail = forms
        .iter()
        .filter_map(|form| {
            (SHORTEST_REDACTED_TAIL..form.len())
                .rev()
                .filter(|end| form.is_char_boundary(*end))
                .find(|end| text.ends_with(&form[..*end]))
        })
        .max();
    if let Some(tail_len) = tail {
        text.truncate(text.len() - tail_len);
        text.push_str(REDACTED);
    }
    text
}

fn secret_forms(key: &str) -> Vec<String> {
    let escaped = serde_json::to_string(key).unwrap_or_default();
    let escaped = escaped
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
        .unwrap_or(key)
        .to_owned();
    let percent_encoded = |lower: bool| {
        key.bytes().fold(String::new(), |mut acc, byte| {
            if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
                acc.push(char::from(byte));
            } else if lower {
                let _ = write!(acc, "%{byte:02x}");
            } else {
                let _ = write!(acc, "%{byte:02X}");
            }
            acc
        })
    };
    let mut forms = vec![key.to_owned()];
    for candidate in [escaped, percent_encoded(false), percent_encoded(true)] {
        if !forms.contains(&candidate) {
            forms.push(candidate);
        }
    }
    forms
}
