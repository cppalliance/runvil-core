//! Shared pre-stream HTTP retry eligibility, server retry-delay extraction,
//! and bounded exponential backoff with jitter.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reqwest::header::{HeaderMap, RETRY_AFTER};
use runvil_types::{Error, ErrorCode, classify_http_failure, escape_controls};
use serde_json::Value;

/// Maximum retry attempts for model completion and catalog requests (4 total attempts).
pub(crate) const MAX_MODEL_RETRIES: u32 = 3;

/// Maximum retry attempts for web search requests (3 total attempts).
pub(crate) const MAX_SEARCH_RETRIES: u32 = 2;

/// Largest raw error payload inspected for structured JSON retry hints (64 KiB).
pub(crate) const MAX_RETRY_BODY_BYTES: usize = 64 * 1024;

/// Longest server-hinted wait honored on model or catalog calls; longer hints fail fast.
pub(crate) const MAX_MODEL_RETRY_DELAY: Duration = Duration::from_secs(65);

/// Longest retry sleep permitted on a web search call.
const MAX_SEARCH_RETRY_DELAY: Duration = Duration::from_secs(10);

/// Longest `Retry-After` header treated as a short-horizon rate-limit signal.
const MAX_TRANSIENT_HEADER_DELAY: Duration = Duration::from_secs(300);

/// Reports whether `headers` includes `x-should-retry: false` (case-insensitive),
/// signaling a non-retryable billing, policy, or hard quota failure.
pub(crate) fn has_explicit_no_retry(headers: &HeaderMap) -> bool {
    headers.get_all("x-should-retry").iter().any(|val| {
        val.to_str()
            .is_ok_and(|raw| raw.trim().eq_ignore_ascii_case("false"))
    })
}

/// Reports whether `headers` includes a `retry-after-ms` or `retry-after`
/// header within the transient 300-second horizon and permits retries.
pub(crate) fn has_short_retry_after(headers: &HeaderMap) -> bool {
    !has_explicit_no_retry(headers)
        && extract_explicit_retry_after(headers, SystemTime::now())
            .is_some_and(|delay| delay <= MAX_TRANSIENT_HEADER_DELAY)
}

/// Classifies a non-2xx model or catalog HTTP response against up to
/// [`MAX_RETRY_BODY_BYTES`] (64 KiB) of raw UTF-8 body text while keeping at
/// most `max_detail_chars` of control-escaped diagnostic detail on [`Error`].
pub(crate) fn classify_model_http_failure(
    status: u16,
    headers: &HeaderMap,
    raw_body: &[u8],
    max_detail_chars: usize,
) -> Error {
    let bounded = &raw_body[..raw_body.len().min(MAX_RETRY_BODY_BYTES)];
    let raw_text = String::from_utf8_lossy(bounded);
    let detail = escape_controls(&raw_text, max_detail_chars);
    classify_http_failure(status, &raw_text, &detail, has_short_retry_after(headers))
}

/// Returns whether a failed model or catalog HTTP response is eligible for a
/// pre-stream retry.
pub(crate) fn is_retryable_model_failure(status: u16, code: ErrorCode) -> bool {
    matches!(code, ErrorCode::RateLimited | ErrorCode::Overloaded)
        || (code == ErrorCode::ServerError && matches!(status, 502 | 504))
}

/// Computes the sleep duration before retrying a model or catalog request on
/// `attempt` (`0..MAX_MODEL_RETRIES`), or `None` when retries are exhausted or
/// the server requested a wait above 65 seconds.
pub(crate) fn model_retry_delay(
    attempt: u32,
    headers: &HeaderMap,
    raw_body: &[u8],
) -> Option<Duration> {
    model_retry_delay_seeded(attempt, headers, raw_body, next_jitter_raw(attempt))
}

fn model_retry_delay_seeded(
    attempt: u32,
    headers: &HeaderMap,
    raw_body: &[u8],
    jitter_raw: u64,
) -> Option<Duration> {
    if attempt >= MAX_MODEL_RETRIES || has_explicit_no_retry(headers) {
        return None;
    }
    if let Some(hint) = extract_retry_delay(headers, raw_body) {
        if hint > MAX_MODEL_RETRY_DELAY {
            return None;
        }
        let pad_ms = 250 + (jitter_raw % 500);
        return hint.checked_add(Duration::from_millis(pad_ms));
    }
    let base = Duration::from_secs(1_u64 << attempt);
    let jitter_ms = jitter_raw % 500;
    base.checked_add(Duration::from_millis(jitter_ms))
}

/// Returns whether Brave's `X-RateLimit-Remaining` header indicates the monthly
/// quota bucket (second comma-separated segment) is exhausted.
pub(crate) fn brave_monthly_quota_exhausted(headers: &HeaderMap) -> bool {
    header_str(headers, "x-ratelimit-remaining")
        .and_then(|raw| raw.split(',').nth(1))
        .is_some_and(|segment| segment.trim() == "0")
}

/// Computes the sleep duration before retrying a web search request on
/// `attempt` (`0..MAX_SEARCH_RETRIES`), or `None` when the status/body is not
/// retryable, retries are exhausted, or the sleep exceeds 10 seconds or the
/// remaining search timeout budget.
pub(crate) fn search_retry_delay(
    attempt: u32,
    status: u16,
    headers: &HeaderMap,
    raw_body: &[u8],
    remaining_budget: Duration,
) -> Option<Duration> {
    search_retry_delay_seeded(
        attempt,
        status,
        headers,
        raw_body,
        remaining_budget,
        next_jitter_raw(attempt),
    )
}

fn search_retry_delay_seeded(
    attempt: u32,
    status: u16,
    headers: &HeaderMap,
    raw_body: &[u8],
    remaining_budget: Duration,
    jitter_raw: u64,
) -> Option<Duration> {
    if attempt >= MAX_SEARCH_RETRIES || has_explicit_no_retry(headers) {
        return None;
    }
    match status {
        429 => {
            if brave_monthly_quota_exhausted(headers) {
                return None;
            }
            let bounded = &raw_body[..raw_body.len().min(MAX_RETRY_BODY_BYTES)];
            let raw_text = String::from_utf8_lossy(bounded);
            let classified = classify_http_failure(
                429,
                &raw_text,
                "(empty body)",
                has_short_retry_after(headers),
            );
            if classified.code == ErrorCode::QuotaExhausted {
                return None;
            }
        }
        502..=504 => {}
        _ => return None,
    }

    let sleep = if let Some(hint) = extract_retry_delay(headers, raw_body) {
        if hint > MAX_SEARCH_RETRY_DELAY {
            return None;
        }
        let pad_ms = 100 + (jitter_raw % 150);
        hint.saturating_add(Duration::from_millis(pad_ms))
            .min(MAX_SEARCH_RETRY_DELAY)
    } else {
        let base = Duration::from_secs(1_u64 << attempt);
        let jitter_ms = jitter_raw % 250;
        base.saturating_add(Duration::from_millis(jitter_ms))
    };

    (sleep <= MAX_SEARCH_RETRY_DELAY && sleep < remaining_budget).then_some(sleep)
}

/// Extracts a server-suggested retry wait from HTTP headers and raw error body
/// bytes (before 2,000-character diagnostic truncation).
///
/// Priority order:
/// 1. `retry-after-ms` header (milliseconds).
/// 2. `retry-after` header (numeric seconds or an HTTP date).
/// 3. JSON body (`<= 64 KiB`): maximum of `error.details[*].retryDelay` and
///    `"retry in ..."` / `"try again in ..."` in `error.message`.
/// 4. Rate-limit reset headers (`x-ratelimit-reset-tokens` or
///    `x-ratelimit-reset-requests` when paired `remaining == "0"`, or first
///    segment of `x-ratelimit-reset` when first segment of
///    `x-ratelimit-remaining` is `"0"`).
pub(crate) fn extract_retry_delay(headers: &HeaderMap, raw_body: &[u8]) -> Option<Duration> {
    extract_retry_delay_at(headers, raw_body, SystemTime::now())
}

fn extract_retry_delay_at(
    headers: &HeaderMap,
    raw_body: &[u8],
    wall_now: SystemTime,
) -> Option<Duration> {
    if let Some(explicit) = extract_explicit_retry_after(headers, wall_now) {
        return Some(explicit);
    }
    if let Some(from_body) = extract_json_body_retry_delay(raw_body) {
        return Some(from_body);
    }
    extract_ratelimit_reset_delay(headers, wall_now)
}

fn extract_explicit_retry_after(headers: &HeaderMap, wall_now: SystemTime) -> Option<Duration> {
    if let Some(ms_raw) = header_str(headers, "retry-after-ms")
        && let Ok(ms) = ms_raw.trim().parse::<f64>()
        && ms.is_finite()
        && ms >= 0.0
        && let Ok(delay) = Duration::try_from_secs_f64(ms / 1_000.0)
    {
        return Some(delay);
    }
    let raw = headers.get(RETRY_AFTER)?.to_str().ok()?.trim();
    if let Ok(secs) = raw.parse::<f64>() {
        return Duration::try_from_secs_f64(secs).ok();
    }
    let deadline = httpdate::parse_http_date(raw).ok()?;
    Some(deadline.duration_since(wall_now).unwrap_or_default())
}

fn extract_json_body_retry_delay(raw_body: &[u8]) -> Option<Duration> {
    if raw_body.is_empty() || raw_body.len() > MAX_RETRY_BODY_BYTES {
        return None;
    }
    let parsed: Value = serde_json::from_slice(raw_body).ok()?;
    let error_obj = match &parsed {
        Value::Object(map) => map.get("error").unwrap_or(&parsed),
        Value::Array(items) => items
            .first()
            .and_then(|first| first.get("error").or(Some(first)))?,
        _ => return None,
    };

    let mut max_delay: Option<Duration> = None;
    let mut record = |candidate: Duration| {
        max_delay = Some(max_delay.map_or(candidate, |prev| prev.max(candidate)));
    };

    if let Some(details) = error_obj.get("details").and_then(Value::as_array) {
        for detail in details {
            if let Some(raw_delay) = detail.get("retryDelay").and_then(Value::as_str)
                && let Some(delay) = parse_go_duration_or_secs(raw_delay)
            {
                record(delay);
            }
        }
    }

    if let Some(message) = error_obj.get("message").and_then(Value::as_str)
        && let Some(delay) = extract_prose_retry_delay(message)
    {
        record(delay);
    }

    max_delay
}

fn extract_ratelimit_reset_delay(headers: &HeaderMap, wall_now: SystemTime) -> Option<Duration> {
    let mut max_bucket: Option<Duration> = None;
    for (rem_name, reset_name) in [
        ("x-ratelimit-remaining-tokens", "x-ratelimit-reset-tokens"),
        (
            "x-ratelimit-remaining-requests",
            "x-ratelimit-reset-requests",
        ),
        (
            "anthropic-ratelimit-input-tokens-remaining",
            "anthropic-ratelimit-input-tokens-reset",
        ),
        (
            "anthropic-ratelimit-tokens-remaining",
            "anthropic-ratelimit-tokens-reset",
        ),
        (
            "anthropic-ratelimit-requests-remaining",
            "anthropic-ratelimit-requests-reset",
        ),
    ] {
        if header_str(headers, rem_name).map(str::trim) == Some("0")
            && let Some(reset_raw) = header_str(headers, reset_name)
            && let Some(delay) = crate::pacer::parse_reset_duration(reset_raw, wall_now)
        {
            max_bucket = Some(max_bucket.map_or(delay, |prev| prev.max(delay)));
        }
    }
    if max_bucket.is_some() {
        return max_bucket;
    }

    if let Some(remaining) = header_str(headers, "x-ratelimit-remaining")
        && remaining.split(',').next().map(str::trim) == Some("0")
        && let Some(reset) = header_str(headers, "x-ratelimit-reset")
        && let Some(first_reset) = reset.split(',').next()
    {
        return crate::pacer::parse_reset_duration(first_reset, wall_now);
    }

    None
}

fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|value| value.to_str().ok())
}

/// Parses a Go-style duration string (such as `"1m2.5s"`, `"650ms"`, `"32s"`)
/// or a plain non-negative float number of seconds (such as `"1"`, `"2.5"`).
pub(crate) fn parse_go_duration_or_secs(raw: &str) -> Option<Duration> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.starts_with('-') {
        return None;
    }
    if let Ok(secs) = trimmed.parse::<f64>() {
        return (secs.is_finite() && secs >= 0.0)
            .then(|| Duration::try_from_secs_f64(secs).ok())
            .flatten();
    }

    let mut rest = trimmed;
    let mut total_secs = 0.0_f64;
    let mut parts = 0_usize;
    while !rest.is_empty() {
        let (num, after_num) = parse_float_prefix(rest)?;
        let (scale, tail) = if let Some(t) = after_num.strip_prefix("ms") {
            (1e-3, t)
        } else if let Some(t) = after_num
            .strip_prefix("us")
            .or_else(|| after_num.strip_prefix("\u{00b5}s"))
            .or_else(|| after_num.strip_prefix("\u{03bc}s"))
        {
            (1e-6, t)
        } else if let Some(t) = after_num.strip_prefix("ns") {
            (1e-9, t)
        } else if let Some(t) = after_num.strip_prefix('s') {
            (1.0, t)
        } else if let Some(t) = after_num.strip_prefix('m') {
            (60.0, t)
        } else {
            let t = after_num.strip_prefix('h')?;
            (3_600.0, t)
        };
        total_secs += num * scale;
        parts += 1;
        rest = tail;
    }
    (parts > 0)
        .then(|| Duration::try_from_secs_f64(total_secs).ok())
        .flatten()
}

fn extract_prose_retry_delay(message: &str) -> Option<Duration> {
    let lower = message.to_lowercase();
    let mut max_secs: Option<f64> = None;
    for marker in ["retry in ", "try again in "] {
        for (idx, matched) in lower.match_indices(marker) {
            if let Some(secs) = parse_prose_duration_secs(&lower[idx + matched.len()..]) {
                max_secs = Some(max_secs.map_or(secs, |prev| prev.max(secs)));
            }
        }
    }
    max_secs.and_then(|secs| Duration::try_from_secs_f64(secs).ok())
}

fn parse_prose_duration_secs(text: &str) -> Option<f64> {
    let mut rest = text.trim_start();
    let mut total = 0.0_f64;
    let mut matched = false;
    while !rest.is_empty() {
        let Some((num, after_num)) = parse_float_prefix(rest) else {
            break;
        };
        let after_space = after_num.strip_prefix(' ').unwrap_or(after_num);
        let (scale, tail) = if let Some(t) =
            strip_prose_unit(after_space, &["milliseconds", "millisecond", "ms"])
        {
            (1e-3, t)
        } else if let Some(t) =
            strip_prose_unit(after_space, &["seconds", "second", "secs", "sec", "s"])
        {
            (1.0, t)
        } else if let Some(t) =
            strip_prose_unit(after_space, &["minutes", "minute", "mins", "min", "m"])
        {
            (60.0, t)
        } else if let Some(t) = strip_prose_unit(after_space, &["hours", "hour", "hrs", "hr", "h"])
        {
            (3_600.0, t)
        } else {
            break;
        };
        total += num * scale;
        matched = true;
        rest = tail;
    }
    matched.then_some(total)
}

fn strip_prose_unit<'a>(text: &'a str, units: &[&str]) -> Option<&'a str> {
    for &unit in units {
        if let Some(tail) = text.strip_prefix(unit)
            && !tail.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
        {
            return Some(tail);
        }
    }
    None
}

fn parse_float_prefix(text: &str) -> Option<(f64, &str)> {
    let int_len = text
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(text.len());
    if int_len == 0 {
        return None;
    }
    let after_int = &text[int_len..];
    let total_len = if let Some(after_dot) = after_int.strip_prefix('.') {
        let frac_len = after_dot
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(after_dot.len());
        if frac_len > 0 {
            int_len + 1 + frac_len
        } else {
            int_len
        }
    } else {
        int_len
    };
    let value: f64 = text[..total_len].parse().ok()?;
    (value.is_finite() && value >= 0.0).then_some((value, &text[total_len..]))
}

pub(crate) fn next_jitter_raw(attempt: u32) -> u64 {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::from(d.subsec_nanos()));
    let count = SEQ.fetch_add(1, Ordering::Relaxed);
    let mut z = nanos
        .wrapping_add(count.wrapping_mul(0x9E37_79B9_7F4A_7C15))
        .wrapping_add(u64::from(attempt).wrapping_mul(0xBF58_476D_1CE4_E5B9));
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

#[cfg(test)]
mod tests {
    use reqwest::header::{HeaderMap, HeaderValue};

    use super::*;

    #[test]
    fn retry_after_date_uses_the_receipt_clock_and_preserves_millisecond_priority() {
        let mut headers = HeaderMap::new();
        headers.insert(
            RETRY_AFTER,
            HeaderValue::from_static("Thu, 01 Jan 1970 00:01:00 GMT"),
        );
        let delay = |headers: &HeaderMap, seconds| {
            extract_retry_delay_at(headers, b"", UNIX_EPOCH + Duration::from_secs(seconds))
        };
        assert_eq!(delay(&headers, 25), Some(Duration::from_secs(35)));
        assert_eq!(delay(&headers, 61), Some(Duration::ZERO));
        headers.insert("retry-after-ms", HeaderValue::from_static("500"));
        assert_eq!(delay(&headers, 25), Some(Duration::from_millis(500)));
    }

    #[test]
    fn extract_retry_delay_follows_priority_and_takes_max_across_gemini_body_fields() {
        // Priority 1 beats Priority 2.
        let mut both_headers = HeaderMap::new();
        both_headers.insert("retry-after-ms", HeaderValue::from_static("1250"));
        both_headers.insert("retry-after", HeaderValue::from_static("9"));
        assert_eq!(
            extract_retry_delay(&both_headers, b""),
            Some(Duration::from_millis(1250))
        );

        // Priority 2 numeric float seconds.
        let mut sec_headers = HeaderMap::new();
        sec_headers.insert("retry-after", HeaderValue::from_static("2.5"));
        assert_eq!(
            extract_retry_delay(&sec_headers, b""),
            Some(Duration::from_millis(2500))
        );

        // Priority 3: Gemini JSON body after > 2,000-char padding takes max(32.28s, 32s) = 32.28s.
        let filler = "x".repeat(2500);
        let gemini_body = serde_json::json!({
            "error": {
                "code": 429,
                "message": format!("You exceeded your current quota ({filler}). Please retry in 32.28s."),
                "details": [
                    {
                        "@type": "type.googleapis.com/google.rpc.RetryInfo",
                        "retryDelay": "32s"
                    }
                ]
            }
        })
        .to_string();
        assert!(gemini_body.len() > 2500);
        let extracted = extract_retry_delay(&HeaderMap::new(), gemini_body.as_bytes()).unwrap();
        assert_eq!(extracted, Duration::from_millis(32_280));

        // Also works when RetryInfo is larger than prose or when wrapped in a JSON array.
        let array_body = serde_json::json!([{
            "error": {
                "message": "Please try again in 450ms.",
                "details": [{ "retryDelay": "1.5s" }]
            }
        }])
        .to_string();
        assert_eq!(
            extract_retry_delay(&HeaderMap::new(), array_body.as_bytes()),
            Some(Duration::from_millis(1500))
        );

        // Priority 4: Go-style x-ratelimit-reset-tokens when remaining == "0".
        let mut rl_headers = HeaderMap::new();
        rl_headers.insert(
            "x-ratelimit-remaining-tokens",
            HeaderValue::from_static("0"),
        );
        rl_headers.insert(
            "x-ratelimit-reset-tokens",
            HeaderValue::from_static("1m2.5s"),
        );
        rl_headers.insert(
            "x-ratelimit-remaining-requests",
            HeaderValue::from_static("10"),
        );
        rl_headers.insert(
            "x-ratelimit-reset-requests",
            HeaderValue::from_static("99s"),
        );
        assert_eq!(
            extract_retry_delay(&rl_headers, b""),
            Some(Duration::from_millis(62_500))
        );

        // Brave-style comma-separated x-ratelimit-remaining / x-ratelimit-reset.
        let mut brave_headers = HeaderMap::new();
        brave_headers.insert(
            "x-ratelimit-remaining",
            HeaderValue::from_static("0, 14999"),
        );
        brave_headers.insert("x-ratelimit-reset", HeaderValue::from_static("2, 2419200"));
        assert_eq!(
            extract_retry_delay(&brave_headers, b""),
            Some(Duration::from_secs(2))
        );

        // OpenRouter x-ratelimit-reset in epoch milliseconds (> 1_000_000_000_000) vs seconds.
        let wall = UNIX_EPOCH + Duration::from_secs(1_797_800_000);
        let mut openrouter_ms = HeaderMap::new();
        openrouter_ms.insert("x-ratelimit-remaining", HeaderValue::from_static("0"));
        openrouter_ms.insert(
            "x-ratelimit-reset",
            HeaderValue::from_static("1797800004750"),
        );
        assert_eq!(
            extract_retry_delay_at(&openrouter_ms, b"", wall),
            Some(Duration::from_millis(4_750))
        );

        let mut openrouter_secs = HeaderMap::new();
        openrouter_secs.insert("x-ratelimit-remaining", HeaderValue::from_static("0"));
        openrouter_secs.insert("x-ratelimit-reset", HeaderValue::from_static("1797800007"));
        assert_eq!(
            extract_retry_delay_at(&openrouter_secs, b"", wall),
            Some(Duration::from_secs(7))
        );
    }

    #[test]
    fn model_schedule_caps_at_65s_pads_hints_and_backs_off_exponentially() {
        let empty = HeaderMap::new();
        // Unhinted exponential: 1s, 2s, 4s + jitter (seed 120 -> +120ms), then None on attempt 3.
        assert_eq!(
            model_retry_delay_seeded(0, &empty, b"", 120),
            Some(Duration::from_millis(1120))
        );
        assert_eq!(
            model_retry_delay_seeded(1, &empty, b"", 120),
            Some(Duration::from_millis(2120))
        );
        assert_eq!(
            model_retry_delay_seeded(2, &empty, b"", 120),
            Some(Duration::from_millis(4120))
        );
        assert_eq!(model_retry_delay_seeded(3, &empty, b"", 120), None);

        // Server hint <= 65s adds 250ms + (seed % 500) safety pad.
        let mut ok_hint = HeaderMap::new();
        ok_hint.insert("retry-after", HeaderValue::from_static("65"));
        assert_eq!(
            model_retry_delay_seeded(0, &ok_hint, b"", 100),
            Some(Duration::from_millis(65_350))
        );

        // Server hint > 65s fails immediately without sleeping.
        let mut too_long = HeaderMap::new();
        too_long.insert("retry-after", HeaderValue::from_static("66"));
        assert_eq!(model_retry_delay_seeded(0, &too_long, b"", 100), None);

        // `x-should-retry: false` (case-insensitive) fast-fails even with short Retry-After.
        for val in ["false", "FALSE", " False "] {
            let mut no_retry = HeaderMap::new();
            no_retry.insert("retry-after", HeaderValue::from_static("1"));
            no_retry.insert(
                "x-should-retry",
                HeaderValue::from_str(val).expect("header"),
            );
            assert!(has_explicit_no_retry(&no_retry));
            assert!(!has_short_retry_after(&no_retry));
            assert_eq!(model_retry_delay_seeded(0, &no_retry, b"", 100), None);
        }

        // Eligibility checks.
        assert!(is_retryable_model_failure(429, ErrorCode::RateLimited));
        assert!(!is_retryable_model_failure(429, ErrorCode::QuotaExhausted));
        assert!(is_retryable_model_failure(503, ErrorCode::Overloaded));
        assert!(is_retryable_model_failure(529, ErrorCode::Overloaded));
        assert!(is_retryable_model_failure(500, ErrorCode::Overloaded));
        assert!(is_retryable_model_failure(502, ErrorCode::ServerError));
        assert!(is_retryable_model_failure(504, ErrorCode::ServerError));
        assert!(!is_retryable_model_failure(500, ErrorCode::ServerError));
        assert!(!is_retryable_model_failure(401, ErrorCode::Unavailable));
        assert!(!is_retryable_model_failure(400, ErrorCode::ContextOverflow));
    }

    #[test]
    fn search_schedule_rejects_monthly_quota_respects_10s_and_budget() {
        let mut monthly_zero = HeaderMap::new();
        monthly_zero.insert("x-ratelimit-remaining", HeaderValue::from_static("0, 0"));
        monthly_zero.insert("x-ratelimit-reset", HeaderValue::from_static("1, 86400"));
        assert_eq!(
            search_retry_delay_seeded(0, 429, &monthly_zero, b"", Duration::from_secs(30), 0),
            None
        );

        let mut per_sec_zero = HeaderMap::new();
        per_sec_zero.insert("x-ratelimit-remaining", HeaderValue::from_static("0, 100"));
        per_sec_zero.insert("x-ratelimit-reset", HeaderValue::from_static("1, 86400"));
        assert_eq!(
            search_retry_delay_seeded(0, 429, &per_sec_zero, b"", Duration::from_secs(30), 50),
            Some(Duration::from_millis(1150))
        );

        // Rejects if sleep does not fit remaining timeout budget.
        assert_eq!(
            search_retry_delay_seeded(0, 429, &per_sec_zero, b"", Duration::from_millis(900), 50),
            None
        );

        // Retries a > 2,500-char 429 body whose quota/billing prose precedes transient markers past char 2,000.
        let filler = "v".repeat(2600);
        let long_search_429 = format!(
            r#"{{"error":{{"code":429,"message":"You exceeded your current quota, please check your plan and billing details ({filler}). Please retry in 2s.","details":[{{"@type":"type.googleapis.com/google.rpc.RetryInfo","retryDelay":"2s"}}]}}}}"#
        );
        assert!(!long_search_429[..2000].to_lowercase().contains("retry"));
        assert_eq!(
            search_retry_delay_seeded(
                0,
                429,
                &HeaderMap::new(),
                long_search_429.as_bytes(),
                Duration::from_secs(30),
                20
            ),
            Some(Duration::from_millis(2120))
        );
    }

    #[test]
    fn classify_model_http_failure_reads_past_2000_chars_while_bounding_detail() {
        let filler = "b".repeat(2600);
        let wire_json = format!(
            r#"{{"error":{{"code":429,"message":"You exceeded your current quota, please check your plan and billing details ({filler}).\nPlease retry in 32.28s.","status":"RESOURCE_EXHAUSTED","details":[{{"@type":"type.googleapis.com/google.rpc.QuotaFailure","violations":[{{"quotaId":"GenerateContentPaidTier2InputTokenCountPerModelPerMinute"}}]}},{{"@type":"type.googleapis.com/google.rpc.RetryInfo","retryDelay":"32s"}}]}}}}"#
        );
        assert!(wire_json[..2000].contains("quota") && wire_json[..2000].contains("billing"));
        assert!(!wire_json[..2000].to_lowercase().contains("retry"));
        assert!(!wire_json[..2000].to_lowercase().contains("minute"));

        let err = classify_model_http_failure(429, &HeaderMap::new(), wire_json.as_bytes(), 2000);
        assert_eq!(err.code, ErrorCode::RateLimited);
        let detail = err
            .message
            .strip_prefix(&format!("{}: ", err.prose))
            .expect("detail suffix");
        assert_eq!(detail.chars().count(), 2000);
        assert!(!detail.to_lowercase().contains("retryinfo"));
    }
}
