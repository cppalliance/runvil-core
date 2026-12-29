//! Search retry eligibility, server retry-delay extraction, and jittered backoff.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reqwest::header::{HeaderMap, RETRY_AFTER};
use serde_json::Value;

/// Maximum retry attempts for web search requests (3 total attempts).
pub(crate) const MAX_SEARCH_RETRIES: u32 = 2;

/// Largest raw error payload inspected for structured JSON retry hints (64 KiB).
pub(crate) const MAX_RETRY_BODY_BYTES: usize = 64 * 1024;

/// Longest retry sleep permitted on a web search call.
const MAX_SEARCH_RETRY_DELAY: Duration = Duration::from_secs(10);

/// Longest `Retry-After` header treated as a short-horizon rate-limit signal.
const MAX_TRANSIENT_HEADER_DELAY: Duration = Duration::from_secs(300);

const MAX_TRANSIENT_429_RETRY_SECS: f64 = 300.0;

const HARD_QUOTA_PHRASES: &[&str] = &[
    "insufficient_quota",
    "perday",
    "per_day",
    "per day",
    "daily quota",
    "permonth",
    "per_month",
    "monthly quota",
    "credit balance",
    "out of credit",
    "billing hard limit",
];

const TRANSIENT_429_PHRASES: &[&str] = &[
    "retrydelay",
    "perminute",
    "per_minute",
    "per minute",
    "tokens per min",
    "requests per min",
    "persecond",
    "per_second",
    "per second",
    "per100seconds",
    "rate_limit_exceeded",
    "rate_limit_error",
];

const QUOTA_WORDS: &[&str] = &["quota", "billing", "insufficient_quota", "credit"];

fn has_explicit_no_retry(headers: &HeaderMap) -> bool {
    headers.get_all("x-should-retry").iter().any(|val| {
        val.to_str()
            .is_ok_and(|raw| raw.trim().eq_ignore_ascii_case("false"))
    })
}

fn has_short_retry_after(headers: &HeaderMap) -> bool {
    !has_explicit_no_retry(headers)
        && extract_explicit_retry_after(headers, SystemTime::now())
            .is_some_and(|delay| delay <= MAX_TRANSIENT_HEADER_DELAY)
}

fn brave_monthly_quota_exhausted(headers: &HeaderMap) -> bool {
    header_str(headers, "x-ratelimit-remaining")
        .and_then(|raw| raw.split(',').nth(1))
        .is_some_and(|segment| segment.trim() == "0")
}

/// Classifies an HTTP 429 search response as `rate_limited` or `quota_exhausted`.
pub(crate) fn search_rate_limit_reason(headers: &HeaderMap, raw_body: &[u8]) -> &'static str {
    if brave_monthly_quota_exhausted(headers) {
        return "quota_exhausted";
    }
    let bounded = &raw_body[..raw_body.len().min(MAX_RETRY_BODY_BYTES)];
    let lower = String::from_utf8_lossy(bounded).to_lowercase();
    if is_quota_exhausted_429(&lower, has_short_retry_after(headers)) {
        "quota_exhausted"
    } else {
        "rate_limited"
    }
}

fn is_quota_exhausted_429(lower: &str, has_retry_after: bool) -> bool {
    if HARD_QUOTA_PHRASES.iter().any(|p| lower.contains(p)) || has_hard_zero_quota(lower) {
        return true;
    }
    let delay = max_body_retry_seconds(lower);
    if delay.is_none_or(|secs| secs <= MAX_TRANSIENT_429_RETRY_SECS)
        && (delay.is_some()
            || has_retry_after
            || TRANSIENT_429_PHRASES.iter().any(|p| lower.contains(p)))
    {
        return false;
    }
    QUOTA_WORDS.iter().any(|w| lower.contains(w))
}

fn has_hard_zero_quota(lower: &str) -> bool {
    let zero_limit = lower.match_indices("limit: 0").any(|(idx, matched)| {
        let after = &lower[idx + matched.len()..];
        !matches!(after.chars().next(), Some('.' | '0'..='9'))
    });
    if zero_limit {
        return true;
    }
    lower.match_indices("quotavalue").any(|(idx, matched)| {
        let after = lower[idx + matched.len()..]
            .trim_start_matches('\\')
            .strip_prefix('"')
            .map(str::trim_start)
            .and_then(|s| s.strip_prefix(':'))
            .map(str::trim_start)
            .map(|s| s.trim_start_matches('\\'));
        after.is_some_and(|s| s.starts_with("\"0\""))
    })
}

fn max_body_retry_seconds(lower: &str) -> Option<f64> {
    let mut max_secs = prose_retry_seconds(lower);
    for (idx, matched) in lower.match_indices("retrydelay") {
        let after = lower[idx + matched.len()..]
            .trim_start_matches('\\')
            .strip_prefix('"')
            .map(str::trim_start)
            .and_then(|s| s.strip_prefix(':'))
            .map(str::trim_start)
            .map(|s| s.trim_start_matches('\\'))
            .and_then(|s| s.strip_prefix('"'));
        if let Some(secs) = after.and_then(parse_leading_duration_secs) {
            max_secs = Some(max_secs.map_or(secs, |prev| prev.max(secs)));
        }
    }
    max_secs
}

fn prose_retry_seconds(lower: &str) -> Option<f64> {
    let mut max_secs: Option<f64> = None;
    for marker in ["retry in ", "try again in "] {
        for (idx, matched) in lower.match_indices(marker) {
            if let Some(secs) = parse_leading_duration_secs(&lower[idx + matched.len()..]) {
                max_secs = Some(max_secs.map_or(secs, |prev| prev.max(secs)));
            }
        }
    }
    max_secs
}

fn parse_leading_duration_secs(text: &str) -> Option<f64> {
    let mut rest = text.trim_start();
    let mut total = 0.0_f64;
    let mut matched = false;
    while !rest.is_empty() {
        let Some((value, after_num)) = parse_float_prefix(rest) else {
            break;
        };
        let after_ws = after_num.trim_start();
        let (scale, tail) = if let Some(t) =
            match_unit(after_ws, &["milliseconds", "millisecond", "ms"])
        {
            (1e-3, t)
        } else if let Some(t) = match_unit(after_ws, &["seconds", "second", "secs", "sec", "s"]) {
            (1.0, t)
        } else if let Some(t) = match_unit(after_ws, &["minutes", "minute", "mins", "min", "m"]) {
            (60.0, t)
        } else if let Some(t) = match_unit(after_ws, &["hours", "hour", "hrs", "hr", "h"]) {
            (3_600.0, t)
        } else {
            break;
        };
        total += value * scale;
        matched = true;
        rest = tail.trim_start();
    }
    matched.then_some(total)
}

fn match_unit<'a>(text: &'a str, units: &[&str]) -> Option<&'a str> {
    for unit in units {
        if let Some(tail) = text.strip_prefix(unit)
            && !tail.chars().next().is_some_and(char::is_alphabetic)
        {
            return Some(tail);
        }
    }
    None
}

/// Computes the sleep duration before retrying a web search request.
pub(crate) fn search_retry_delay(
    attempt: u32,
    status: u16,
    headers: &HeaderMap,
    raw_body: &[u8],
    remaining_budget: Duration,
) -> Option<Duration> {
    let jitter_raw = next_jitter_raw(attempt);
    if attempt >= MAX_SEARCH_RETRIES || has_explicit_no_retry(headers) {
        return None;
    }
    match status {
        429 => {
            if search_rate_limit_reason(headers, raw_body) == "quota_exhausted" {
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

/// Extracts a server-suggested retry wait from HTTP headers and raw error body bytes.
pub(crate) fn extract_retry_delay(headers: &HeaderMap, raw_body: &[u8]) -> Option<Duration> {
    let wall_now = SystemTime::now();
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
        && let Some(seconds) = prose_retry_seconds(&message.to_lowercase())
        && let Ok(delay) = Duration::try_from_secs_f64(seconds)
    {
        record(delay);
    }

    max_delay
}

fn extract_ratelimit_reset_delay(headers: &HeaderMap, wall_now: SystemTime) -> Option<Duration> {
    if let Some(remaining) = header_str(headers, "x-ratelimit-remaining")
        && remaining.split(',').next().map(str::trim) == Some("0")
        && let Some(reset) = header_str(headers, "x-ratelimit-reset")
        && let Some(first_reset) = reset.split(',').next()
    {
        return parse_reset_duration(first_reset, wall_now);
    }
    None
}

fn parse_reset_duration(raw: &str, wall_now: SystemTime) -> Option<Duration> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(int_val) = trimmed.parse::<u64>()
        && int_val >= 1_000_000_000
    {
        let target = if int_val > 1_000_000_000_000 {
            Duration::from_millis(int_val)
        } else {
            Duration::from_secs(int_val)
        };
        let now_dur = wall_now.duration_since(UNIX_EPOCH).ok()?;
        return Some(target.saturating_sub(now_dur));
    }
    parse_go_duration_or_secs(trimmed)
}

fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|value| value.to_str().ok())
}

fn parse_go_duration_or_secs(raw: &str) -> Option<Duration> {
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

fn next_jitter_raw(attempt: u32) -> u64 {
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
