//! Adaptive, cancel-safe client-side rate-limit pacer for model requests.
//!
//! [`TokenRatePacer`] coordinates concurrent callers sharing a client clone
//! across three signals:
//! 1. A shared cooldown gate populated from retryable `429` and `503` responses,
//!    with staggered wake jitter (`0..250ms`) so waiting tasks spread out when
//!    resuming.
//! 2. Proactive header windows from OpenAI-compatible (`x-ratelimit-*`) and
//!    Anthropic (`anthropic-ratelimit-*`) response headers on both `200 OK` and
//!    error replies.
//! 3. A sliding 60-second prompt-token and request ledger reconciled against
//!    streamed [`Completion`] usage, governed by per-minute limits learned from
//!    headers, structured `google.rpc.QuotaFailure` details, error prose, or an
//!    85% empirical fallback on headerless token `429` responses.
//!
//! Every in-flight reservation is held by a [`PacerPermit`]. Dropping a permit
//! before the server accepts the HTTP request releases its reserved tokens and
//! wakes queued callers.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reqwest::header::HeaderMap;
use runvil_types::Completion;
use serde_json::Value;
use tokio::sync::Notify;
use tokio::time::{self, Instant};

use crate::retry::{
    MAX_MODEL_RETRY_DELAY, MAX_RETRY_BODY_BYTES, next_jitter_raw, parse_go_duration_or_secs,
};

/// Sliding window duration for per-minute token and request limits.
const WINDOW_DURATION: Duration = Duration::from_secs(60);

/// Safety cushion added when waiting for sliding-window entries to age past 60s.
const WINDOW_EXPIRY_PAD: Duration = Duration::from_millis(100);

/// Exclusive upper bound in milliseconds for per-waiter cooldown wake jitter.
const COOLDOWN_STAGGER_MS: u64 = 250;

/// Empirical headroom percentage applied to rolling 60s tokens on a headerless 429.
const EMPIRICAL_HEADROOM_PCT: u64 = 85;

/// Longest header reset horizon accepted as a per-minute limit signal.
const MAX_PER_MINUTE_RESET: Duration = Duration::from_secs(120);

/// Maximum distinct model pacers retained by [`ModelPacers`].
const MAX_TRACKED_MODELS: usize = 64;

/// Estimates prompt tokens from serialized JSON request bytes (`bytes / 4`, minimum `1`).
#[must_use]
pub(crate) fn estimate_prompt_tokens(body_bytes: usize) -> u64 {
    (u64::try_from(body_bytes).unwrap_or(u64::MAX) / 4).max(1)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LimitSource {
    Authoritative,
    Empirical,
}

#[derive(Clone, Copy, Debug)]
struct LearnedLimit {
    value: u64,
    source: LimitSource,
}

#[derive(Clone, Copy, Debug)]
struct HeaderBucket {
    generation: u64,
    limit: Option<u64>,
    remaining: u64,
    reset_at: Instant,
    consumed_since: u64,
}

#[derive(Clone, Copy, Debug)]
struct LedgerEntry {
    id: u64,
    at: Instant,
    tokens: u64,
}

#[derive(Clone, Copy, Debug)]
struct Reservation {
    id: u64,
    tokens: u64,
    total_tokens_gen: Option<u64>,
    input_tokens_gen: Option<u64>,
    requests_gen: Option<u64>,
}

enum ReserveOutcome {
    Reserved(Reservation),
    WaitUntil(Instant),
}

#[derive(Debug, Default)]
struct PacerState {
    next_id: u64,
    next_generation: u64,
    cooldown_until: Option<Instant>,
    total_tokens_bucket: Option<HeaderBucket>,
    input_tokens_bucket: Option<HeaderBucket>,
    requests_bucket: Option<HeaderBucket>,
    learned_tpm: Option<LearnedLimit>,
    learned_rpm: Option<LearnedLimit>,
    ledger: VecDeque<LedgerEntry>,
    rolling_tokens: u64,
}

impl PacerState {
    fn prune(&mut self, now: Instant) {
        if self.cooldown_until.is_some_and(|until| now >= until) {
            self.cooldown_until = None;
        }
        for bucket in [
            &mut self.total_tokens_bucket,
            &mut self.input_tokens_bucket,
            &mut self.requests_bucket,
        ] {
            if bucket.as_ref().is_some_and(|b| now >= b.reset_at) {
                *bucket = None;
            }
        }
        while let Some(front) = self.ledger.front() {
            if now.saturating_duration_since(front.at) >= WINDOW_DURATION {
                self.rolling_tokens = self.rolling_tokens.saturating_sub(front.tokens);
                self.ledger.pop_front();
            } else {
                break;
            }
        }
        debug_assert_eq!(
            self.rolling_tokens,
            self.ledger.iter().map(|entry| entry.tokens).sum::<u64>()
        );
    }

    fn alloc_generation(&mut self) -> u64 {
        let generation = self.next_generation;
        self.next_generation = self.next_generation.wrapping_add(1);
        generation
    }

    fn set_authoritative_tpm(&mut self, value: u64) {
        if value > 0 {
            self.learned_tpm = Some(LearnedLimit {
                value,
                source: LimitSource::Authoritative,
            });
        }
    }

    fn set_empirical_tpm(&mut self, value: u64) {
        if value == 0 {
            return;
        }
        match self.learned_tpm {
            Some(LearnedLimit {
                source: LimitSource::Authoritative,
                ..
            }) => {}
            Some(LearnedLimit {
                value: prev,
                source: LimitSource::Empirical,
            }) => {
                self.learned_tpm = Some(LearnedLimit {
                    value: prev.min(value),
                    source: LimitSource::Empirical,
                });
            }
            None => {
                self.learned_tpm = Some(LearnedLimit {
                    value,
                    source: LimitSource::Empirical,
                });
            }
        }
    }

    fn set_authoritative_rpm(&mut self, value: u64) {
        if value > 0 {
            self.learned_rpm = Some(LearnedLimit {
                value,
                source: LimitSource::Authoritative,
            });
        }
    }

    fn check_or_reserve(
        &mut self,
        now: Instant,
        est_prompt_tokens: u64,
        cooldown_stagger: Duration,
    ) -> ReserveOutcome {
        let tokens = est_prompt_tokens.max(1);
        let mut wait_until: Option<Instant> = None;
        let mut bump = |target: Instant| {
            wait_until = Some(wait_until.map_or(target, |prev| prev.max(target)));
        };

        // A. Shared cooldown gate across sibling tasks.
        if let Some(until) = self.cooldown_until {
            let staggered = until.checked_add(cooldown_stagger).unwrap_or(until);
            bump(staggered);
        }

        // B. Proactive header-driven token and request windows.
        let fallback_tpm = self.learned_tpm.map(|limit| limit.value);
        for bucket in [&self.total_tokens_bucket, &self.input_tokens_bucket]
            .into_iter()
            .flatten()
        {
            let effective = bucket.remaining.saturating_sub(bucket.consumed_since);
            let known_limit = bucket.limit.or(fallback_tpm);
            let within_limit = known_limit.is_none_or(|limit| tokens <= limit);
            if within_limit && effective < tokens {
                bump(bucket.reset_at);
            }
        }
        if let Some(req_bucket) = &self.requests_bucket {
            let effective_reqs = req_bucket
                .remaining
                .saturating_sub(req_bucket.consumed_since);
            if effective_reqs == 0 {
                bump(req_bucket.reset_at);
            }
        }

        // C. Sliding 60-second token and request windows.
        if let Some(tpm) = self.learned_tpm.map(|limit| limit.value) {
            if tokens <= tpm {
                if self.rolling_tokens.saturating_add(tokens) > tpm {
                    let mut freed = 0_u64;
                    for entry in &self.ledger {
                        freed = freed.saturating_add(entry.tokens);
                        if self
                            .rolling_tokens
                            .saturating_sub(freed)
                            .saturating_add(tokens)
                            <= tpm
                        {
                            bump(expiry_deadline(entry.at, now));
                            break;
                        }
                    }
                }
            } else if let Some(newest) = self.ledger.back() {
                // Single request exceeds learned_tpm: wait only until the active
                // 60-second window drains to zero, then let it attempt the call.
                bump(expiry_deadline(newest.at, now));
            }
        }

        if let Some(rpm) = self.learned_rpm.map(|limit| limit.value) {
            let active_reqs = u64::try_from(self.ledger.len()).unwrap_or(u64::MAX);
            if active_reqs >= rpm {
                let need_to_free = usize::try_from(active_reqs - rpm + 1).unwrap_or(1);
                let idx = need_to_free.saturating_sub(1);
                if let Some(entry) = self.ledger.get(idx).or_else(|| self.ledger.back()) {
                    bump(expiry_deadline(entry.at, now));
                }
            }
        }

        if let Some(deadline) = wait_until {
            let max_deadline = now.checked_add(MAX_MODEL_RETRY_DELAY).unwrap_or(deadline);
            return ReserveOutcome::WaitUntil(deadline.min(max_deadline));
        }

        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1);
        self.ledger.push_back(LedgerEntry {
            id,
            at: now,
            tokens,
        });
        self.rolling_tokens = self.rolling_tokens.saturating_add(tokens);

        let total_tokens_gen = self.total_tokens_bucket.as_mut().map(|bucket| {
            bucket.consumed_since = bucket.consumed_since.saturating_add(tokens);
            bucket.generation
        });
        let input_tokens_gen = self.input_tokens_bucket.as_mut().map(|bucket| {
            bucket.consumed_since = bucket.consumed_since.saturating_add(tokens);
            bucket.generation
        });
        let requests_gen = self.requests_bucket.as_mut().map(|bucket| {
            bucket.consumed_since = bucket.consumed_since.saturating_add(1);
            bucket.generation
        });

        ReserveOutcome::Reserved(Reservation {
            id,
            tokens,
            total_tokens_gen,
            input_tokens_gen,
            requests_gen,
        })
    }

    fn apply_headers(
        &mut self,
        headers: &HeaderMap,
        now: Instant,
        wall_now: SystemTime,
    ) -> HeaderObservations {
        let mut obs = HeaderObservations::default();

        // 1. OpenAI / Groq / xAI / OpenRouter / Anthropic combined token headers.
        let openai_tok = parse_bucket_headers(
            headers,
            "x-ratelimit-limit-tokens",
            "x-ratelimit-remaining-tokens",
            "x-ratelimit-reset-tokens",
            wall_now,
        );
        let anth_tok = parse_bucket_headers(
            headers,
            "anthropic-ratelimit-tokens-limit",
            "anthropic-ratelimit-tokens-remaining",
            "anthropic-ratelimit-tokens-reset",
            wall_now,
        );
        let total_tok = openai_tok.or(anth_tok);

        // 2. Anthropic input-tokens headers.
        let anth_in_tok = parse_bucket_headers(
            headers,
            "anthropic-ratelimit-input-tokens-limit",
            "anthropic-ratelimit-input-tokens-remaining",
            "anthropic-ratelimit-input-tokens-reset",
            wall_now,
        );

        // 3. Request headers (OpenAI or Anthropic).
        let req_hdr = parse_bucket_headers(
            headers,
            "x-ratelimit-limit-requests",
            "x-ratelimit-remaining-requests",
            "x-ratelimit-reset-requests",
            wall_now,
        )
        .or_else(|| {
            parse_bucket_headers(
                headers,
                "anthropic-ratelimit-requests-limit",
                "anthropic-ratelimit-requests-remaining",
                "anthropic-ratelimit-requests-reset",
                wall_now,
            )
        });

        let mut candidate_tpm: Option<u64> = None;
        if let Some(parsed) = anth_in_tok {
            if let Some(limit) = parsed.per_minute_limit() {
                candidate_tpm = Some(limit);
            }
            if let Some(remaining) = parsed.remaining {
                obs.any_remaining_tokens = Some(remaining);
            }
            self.input_tokens_bucket = self.build_header_bucket(parsed, now);
        }
        if let Some(parsed) = total_tok {
            if let Some(limit) = parsed.per_minute_limit() {
                candidate_tpm = Some(candidate_tpm.map_or(limit, |prev| prev.min(limit)));
            }
            if let Some(remaining) = parsed.remaining {
                obs.any_remaining_tokens = Some(
                    obs.any_remaining_tokens
                        .map_or(remaining, |prev| prev.min(remaining)),
                );
            }
            self.total_tokens_bucket = self.build_header_bucket(parsed, now);
        }
        if let Some(tpm) = candidate_tpm {
            self.set_authoritative_tpm(tpm);
            obs.learned_tpm = true;
        }

        if let Some(parsed) = req_hdr {
            if let Some(limit) = parsed.per_minute_limit() {
                self.set_authoritative_rpm(limit);
            }
            if let Some(remaining) = parsed.remaining {
                obs.remaining_requests = Some(remaining);
            }
            self.requests_bucket = self.build_header_bucket(parsed, now);
        }

        obs
    }

    fn build_header_bucket(
        &mut self,
        parsed: ParsedHeaderBucket,
        now: Instant,
    ) -> Option<HeaderBucket> {
        let remaining = parsed.remaining?;
        let delay = parsed.reset_after?.min(MAX_MODEL_RETRY_DELAY);
        if delay.is_zero() {
            return None;
        }
        let reset_at = now.checked_add(delay)?;
        let generation = self.alloc_generation();
        Some(HeaderBucket {
            generation,
            limit: parsed.limit,
            remaining,
            reset_at,
            consumed_since: 0,
        })
    }
}

fn expiry_deadline(entry_at: Instant, now: Instant) -> Instant {
    entry_at
        .checked_add(WINDOW_DURATION + WINDOW_EXPIRY_PAD)
        .unwrap_or(now)
        .max(now)
}

fn reconcile_bucket(
    slot: &mut Option<HeaderBucket>,
    gen_opt: Option<u64>,
    previous_tokens: u64,
    actual_tokens: u64,
) {
    if let Some(gen_id) = gen_opt
        && let Some(bucket) = slot.as_mut().filter(|b| b.generation == gen_id)
    {
        bucket.consumed_since = bucket
            .consumed_since
            .saturating_sub(previous_tokens)
            .saturating_add(actual_tokens);
    }
}

#[derive(Default)]
struct HeaderObservations {
    learned_tpm: bool,
    any_remaining_tokens: Option<u64>,
    remaining_requests: Option<u64>,
}

impl HeaderObservations {
    fn is_rpm_only_exhaustion(&self) -> bool {
        self.remaining_requests == Some(0) && self.any_remaining_tokens.is_some_and(|rem| rem > 0)
    }
}

#[derive(Clone, Copy)]
struct ParsedHeaderBucket {
    limit: Option<u64>,
    remaining: Option<u64>,
    reset_after: Option<Duration>,
}

impl ParsedHeaderBucket {
    fn per_minute_limit(self) -> Option<u64> {
        let limit = self.limit.filter(|&v| v > 0)?;
        self.reset_after
            .is_none_or(|delay| delay <= MAX_PER_MINUTE_RESET)
            .then_some(limit)
    }
}

fn parse_bucket_headers(
    headers: &HeaderMap,
    limit_name: &str,
    remaining_name: &str,
    reset_name: &str,
    wall_now: SystemTime,
) -> Option<ParsedHeaderBucket> {
    let limit = header_str(headers, limit_name)
        .and_then(parse_non_negative_u64)
        .filter(|&v| v > 0);
    let remaining = header_str(headers, remaining_name).and_then(parse_non_negative_u64);
    let reset_after =
        header_str(headers, reset_name).and_then(|raw| parse_reset_duration(raw, wall_now));
    if limit.is_none() && remaining.is_none() && reset_after.is_none() {
        return None;
    }
    Some(ParsedHeaderBucket {
        limit,
        remaining,
        reset_after,
    })
}

fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|value| value.to_str().ok())
}

fn parse_non_negative_u64(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(unsigned) = trimmed.parse::<u64>() {
        return Some(unsigned);
    }
    if let Ok(signed) = trimmed.parse::<i64>() {
        return Some(u64::try_from(signed.max(0)).unwrap_or(0));
    }
    if let Ok(float_val) = trimmed.parse::<f64>()
        && float_val.is_finite()
    {
        if float_val <= 0.0 {
            return Some(0);
        }
        return Duration::try_from_secs_f64(float_val)
            .ok()
            .map(|d| d.as_secs());
    }
    None
}

/// Parses a rate-limit reset header value as a relative [`Duration`] from `wall_now`.
///
/// Accepts:
/// - RFC 3339 timestamps (such as `"2026-12-20T20:32:15.250Z"` or `"-08:00"` offsets)
/// - Go-style durations (such as `"6m12.5s"`, `"450ms"`)
/// - Numeric seconds (`"12.5"`), or Unix epoch seconds / milliseconds when `>= 1e9`
pub(crate) fn parse_reset_duration(raw: &str, wall_now: SystemTime) -> Option<Duration> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(delay) = parse_rfc3339_delay(trimmed, wall_now) {
        return Some(delay);
    }
    if let Ok(num) = trimmed.parse::<f64>()
        && num.is_finite()
        && num >= 1_000_000_000.0
    {
        let epoch_secs = if num >= 1_000_000_000_000.0 {
            num / 1_000.0
        } else {
            num
        };
        let target = Duration::try_from_secs_f64(epoch_secs).ok()?;
        let now_dur = wall_now.duration_since(UNIX_EPOCH).ok()?;
        return Some(target.saturating_sub(now_dur));
    }
    parse_go_duration_or_secs(trimmed)
}

fn parse_rfc3339_delay(raw: &str, wall_now: SystemTime) -> Option<Duration> {
    let target_dur = parse_rfc3339_epoch_duration(raw)?;
    let now_dur = wall_now.duration_since(UNIX_EPOCH).ok()?;
    Some(target_dur.saturating_sub(now_dur))
}

fn parse_rfc3339_epoch_duration(raw: &str) -> Option<Duration> {
    let bytes = raw.as_bytes();
    if bytes.len() < 20 || bytes[4] != b'-' || bytes[7] != b'-' {
        return None;
    }
    if !matches!(bytes[10], b'T' | b't' | b' ') || bytes[13] != b':' || bytes[16] != b':' {
        return None;
    }
    let year: i64 = raw.get(0..4)?.parse().ok()?;
    let month: u32 = raw.get(5..7)?.parse().ok()?;
    let day: u32 = raw.get(8..10)?.parse().ok()?;
    if !(1..=12).contains(&month) || day < 1 || day > days_in_month(year, month) {
        return None;
    }

    let hour: u32 = raw.get(11..13)?.parse().ok()?;
    let minute: u32 = raw.get(14..16)?.parse().ok()?;
    let second: u32 = raw.get(17..19)?.parse().ok()?;
    if hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    let clamped_sec = second.min(59);

    let mut rest = raw.get(19..)?;
    let mut nanos: u32 = 0;
    if let Some(after_dot) = rest.strip_prefix('.') {
        let frac_len = after_dot
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(after_dot.len());
        if frac_len == 0 {
            return None;
        }
        let mut acc: u32 = 0;
        let mut scale: u32 = 100_000_000;
        for b in after_dot.as_bytes().iter().take(frac_len.min(9)) {
            acc += u32::from(b - b'0') * scale;
            scale /= 10;
        }
        nanos = acc;
        rest = after_dot.get(frac_len..)?;
    }

    let offset_secs: i64 = if rest == "Z" || rest == "z" {
        0
    } else {
        let (sign, tz_rest) = if let Some(t) = rest.strip_prefix('+') {
            (1_i64, t)
        } else {
            let t = rest.strip_prefix('-')?;
            (-1_i64, t)
        };
        if tz_rest.len() != 5 || tz_rest.as_bytes()[2] != b':' {
            return None;
        }
        let tz_h: u32 = tz_rest.get(0..2)?.parse().ok()?;
        let tz_m: u32 = tz_rest.get(3..5)?.parse().ok()?;
        if tz_h > 23 || tz_m > 59 {
            return None;
        }
        sign * (i64::from(tz_h) * 3_600 + i64::from(tz_m) * 60)
    };

    let days = days_from_civil(year, month, day);
    let local_secs = days
        .checked_mul(86_400)?
        .checked_add(i64::from(hour) * 3_600 + i64::from(minute) * 60 + i64::from(clamped_sec))?;
    let utc_secs = local_secs.checked_sub(offset_secs)?;
    if utc_secs <= 0 {
        return Some(Duration::ZERO);
    }
    let secs_u64 = u64::try_from(utc_secs).ok()?;
    Some(Duration::new(secs_u64, nanos))
}

const fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

const fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap_year(year) => 29,
        2 => 28,
        _ => 0,
    }
}

/// Civil date `(year, month, day)` to days since `1970-01-01` (Howard Hinnant's algorithm).
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = year - i64::from(month <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = u64::try_from(y - era * 400).unwrap_or(0);
    let m = u64::from(month);
    let d = u64::from(day);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let doe_i64 = i64::try_from(doe).unwrap_or(0);
    era * 146_097 + doe_i64 - 719_468
}

#[derive(Default)]
struct QuotaSignals {
    token_per_minute_limit: Option<u64>,
    request_per_minute_limit: Option<u64>,
    saw_token_violation: bool,
    saw_request_violation: bool,
}

fn extract_429_quota_signals(raw_body: &[u8]) -> QuotaSignals {
    let mut out = QuotaSignals::default();
    if raw_body.is_empty() {
        return out;
    }
    let bounded = &raw_body[..raw_body.len().min(MAX_RETRY_BODY_BYTES)];

    if let Ok(parsed) = serde_json::from_slice::<Value>(bounded) {
        let error_obj = match &parsed {
            Value::Object(map) => map.get("error").unwrap_or(&parsed),
            Value::Array(items) => items
                .first()
                .and_then(|first| first.get("error").or(Some(first)))
                .unwrap_or(&Value::Null),
            _ => &Value::Null,
        };

        if let Some(details) = error_obj.get("details").and_then(Value::as_array) {
            for detail in details {
                let is_quota_failure = detail
                    .get("@type")
                    .and_then(Value::as_str)
                    .is_some_and(|t| t.to_ascii_lowercase().contains("quotafailure"));
                if !is_quota_failure {
                    continue;
                }
                let Some(violations) = detail.get("violations").and_then(Value::as_array) else {
                    continue;
                };
                for violation in violations {
                    let metric = violation
                        .get("quotaMetric")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let quota_id = violation
                        .get("quotaId")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let combined = format!(
                        "{} {}",
                        metric.to_ascii_lowercase(),
                        quota_id.to_ascii_lowercase()
                    );
                    if is_long_horizon_quota_label(&combined) {
                        continue;
                    }
                    let is_token = combined.contains("token")
                        || combined.contains("tpm")
                        || combined.contains("itpm");
                    let is_request =
                        !is_token && (combined.contains("request") || combined.contains("rpm"));
                    let quota_val = violation
                        .get("quotaValue")
                        .and_then(parse_json_u64)
                        .filter(|&v| v > 0);
                    if is_token {
                        out.saw_token_violation = true;
                        if let Some(val) = quota_val {
                            out.token_per_minute_limit =
                                Some(out.token_per_minute_limit.map_or(val, |prev| prev.min(val)));
                        }
                    } else if is_request {
                        out.saw_request_violation = true;
                        if let Some(val) = quota_val {
                            out.request_per_minute_limit = Some(
                                out.request_per_minute_limit
                                    .map_or(val, |prev| prev.min(val)),
                            );
                        }
                    }
                }
            }
        }

        if let Some(message) = error_obj.get("message").and_then(Value::as_str) {
            apply_prose_limits(message, &mut out);
            return out;
        }
    }

    let lossy = String::from_utf8_lossy(bounded);
    apply_prose_limits(&lossy, &mut out);
    out
}

fn is_long_horizon_quota_label(lower: &str) -> bool {
    [
        "perday",
        "per_day",
        "per day",
        "permonth",
        "per_month",
        "per month",
        "daily",
        "monthly",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
}

fn parse_json_u64(value: &Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| value.as_str().and_then(parse_leading_u64))
}

fn apply_prose_limits(message: &str, out: &mut QuotaSignals) {
    let lower = message.to_ascii_lowercase();
    let has_minute_marker = [
        "per min",
        "per_min",
        "perminute",
        "tpm",
        "itpm",
        "otpm",
        "rpm",
    ]
    .iter()
    .any(|m| lower.contains(m));
    if is_long_horizon_quota_label(&lower) && !has_minute_marker {
        return;
    }

    let mentions_token = lower.contains("token")
        || lower.contains("tpm")
        || lower.contains("itpm")
        || lower.contains("otpm");
    let mentions_request = !mentions_token
        && (lower.contains("rpm")
            || lower.contains("requests per min")
            || lower.contains("requests_per_minute")
            || lower.contains("_requests"));

    let Some(prose_limit) = extract_prose_limit_number(&lower) else {
        return;
    };

    if out.saw_token_violation || mentions_token {
        out.saw_token_violation = true;
        if out.token_per_minute_limit.is_none() {
            out.token_per_minute_limit = Some(prose_limit);
        }
    } else if out.saw_request_violation || mentions_request {
        out.saw_request_violation = true;
        if out.request_per_minute_limit.is_none() {
            out.request_per_minute_limit = Some(prose_limit);
        }
    }
}

fn extract_prose_limit_number(lower: &str) -> Option<u64> {
    for (idx, matched) in lower.match_indices("limit") {
        let prev = lower[..idx].chars().next_back();
        if prev.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_') {
            continue;
        }
        let after = &lower[idx + matched.len()..];
        let num_slice = if let Some(after_colon) = after.trim_start_matches(' ').strip_prefix(':') {
            after_colon
        } else if let Some(after_space) = after.strip_prefix(' ') {
            if !after_space
                .trim_start_matches(' ')
                .bytes()
                .next()
                .is_some_and(|b| b.is_ascii_digit())
            {
                continue;
            }
            after_space
        } else {
            continue;
        };
        if let Some(val) = parse_leading_u64(num_slice) {
            return Some(val);
        }
    }
    None
}

fn parse_leading_u64(text: &str) -> Option<u64> {
    let trimmed = text.trim_start();
    let bytes = trimmed.as_bytes();
    let mut digits = String::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() {
            digits.push(char::from(bytes[i]));
            i += 1;
        } else if bytes[i] == b','
            && !digits.is_empty()
            && bytes
                .get(i + 1..i + 4)
                .is_some_and(|group| group.iter().all(u8::is_ascii_digit))
            && !bytes.get(i + 4).is_some_and(u8::is_ascii_digit)
        {
            i += 1;
        } else {
            break;
        }
    }
    if digits.is_empty() {
        return None;
    }
    if bytes.get(i) == Some(&b'.') && bytes.get(i + 1).is_some_and(u8::is_ascii_digit) {
        return None;
    }
    digits.parse::<u64>().ok().filter(|&v| v > 0)
}

/// Shared adaptive rate-limit pacer for one provider model endpoint.
#[derive(Debug, Default)]
pub(crate) struct TokenRatePacer {
    state: Mutex<PacerState>,
    notify: Notify,
}

impl TokenRatePacer {
    /// Creates an uninitialized pacer with empty sliding windows and no active cooldown.
    #[must_use]
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Waits for any active cooldown, header reset window, or 60-second sliding
    /// budget, then reserves `est_prompt_tokens` under a cancel-safe [`PacerPermit`].
    pub(crate) async fn acquire(&self, est_prompt_tokens: u64) -> PacerPermit<'_> {
        let stagger = Duration::from_millis(next_jitter_raw(0) % COOLDOWN_STAGGER_MS);
        self.acquire_with_stagger(est_prompt_tokens, stagger).await
    }

    pub(crate) async fn acquire_with_stagger(
        &self,
        est_prompt_tokens: u64,
        cooldown_stagger: Duration,
    ) -> PacerPermit<'_> {
        let timer = time::sleep(Duration::ZERO);
        tokio::pin!(timer);

        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            let wait_until = {
                let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
                let now = Instant::now();
                state.prune(now);
                match state.check_or_reserve(now, est_prompt_tokens, cooldown_stagger) {
                    ReserveOutcome::Reserved(reservation) => {
                        return PacerPermit {
                            pacer: self,
                            state: PermitState::InFlight(reservation),
                        };
                    }
                    ReserveOutcome::WaitUntil(deadline) => deadline,
                }
            };

            timer.as_mut().reset(wait_until);
            tokio::select! {
                () = &mut timer => {}
                () = &mut notified => {}
            }
        }
    }

    /// Consumes rate-limit headers from a `200 OK` HTTP response.
    pub(crate) fn observe_headers(&self, headers: &HeaderMap) {
        self.observe_headers_at(headers, Instant::now(), SystemTime::now());
    }

    pub(crate) fn observe_headers_at(
        &self,
        headers: &HeaderMap,
        now: Instant,
        wall_now: SystemTime,
    ) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.prune(now);
        state.apply_headers(headers, now, wall_now);
    }

    /// Records a retryable `429` or `503` response: sets the shared cooldown
    /// across concurrent callers and updates learned per-minute token or request
    /// limits from headers, `QuotaFailure` details, prose, or the 85% empirical
    /// rolling-window fallback.
    pub(crate) fn note_rate_limit(
        &self,
        status: u16,
        delay: Duration,
        headers: &HeaderMap,
        raw_body: &[u8],
        rejected_est_tokens: u64,
    ) {
        self.note_rate_limit_at(
            status,
            delay,
            headers,
            raw_body,
            rejected_est_tokens,
            Instant::now(),
            SystemTime::now(),
        );
    }

    pub(crate) fn note_rate_limit_at(
        &self,
        status: u16,
        delay: Duration,
        headers: &HeaderMap,
        raw_body: &[u8],
        rejected_est_tokens: u64,
        now: Instant,
        wall_now: SystemTime,
    ) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.prune(now);

        let capped_delay = delay.min(MAX_MODEL_RETRY_DELAY);
        if !capped_delay.is_zero()
            && let Some(resume_at) = now.checked_add(capped_delay)
        {
            state.cooldown_until = Some(
                state
                    .cooldown_until
                    .map_or(resume_at, |prev| prev.max(resume_at)),
            );
        }

        let header_obs = state.apply_headers(headers, now, wall_now);
        if status != 429 {
            return;
        }

        let signals = extract_429_quota_signals(raw_body);
        if let Some(tpm) = signals.token_per_minute_limit {
            state.set_authoritative_tpm(tpm);
        }
        if let Some(rpm) = signals.request_per_minute_limit {
            state.set_authoritative_rpm(rpm);
        }

        let rpm_only = header_obs.is_rpm_only_exhaustion()
            || (signals.saw_request_violation && !signals.saw_token_violation);
        if !header_obs.learned_tpm
            && signals.token_per_minute_limit.is_none()
            && !rpm_only
            && state.rolling_tokens > 0
        {
            let floor = rejected_est_tokens.max(1);
            let empirical =
                (state.rolling_tokens.saturating_mul(EMPIRICAL_HEADROOM_PCT) / 100).max(floor);
            state.set_empirical_tpm(empirical);
        }
    }

    fn rollback(&self, reservation: Reservation) {
        let freed = {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            state.prune(Instant::now());

            if let Some(gen_id) = reservation.total_tokens_gen
                && let Some(bucket) = state
                    .total_tokens_bucket
                    .as_mut()
                    .filter(|b| b.generation == gen_id)
            {
                bucket.consumed_since = bucket.consumed_since.saturating_sub(reservation.tokens);
            }
            if let Some(gen_id) = reservation.input_tokens_gen
                && let Some(bucket) = state
                    .input_tokens_bucket
                    .as_mut()
                    .filter(|b| b.generation == gen_id)
            {
                bucket.consumed_since = bucket.consumed_since.saturating_sub(reservation.tokens);
            }
            if let Some(gen_id) = reservation.requests_gen
                && let Some(bucket) = state
                    .requests_bucket
                    .as_mut()
                    .filter(|b| b.generation == gen_id)
            {
                bucket.consumed_since = bucket.consumed_since.saturating_sub(1);
            }

            if let Some(pos) = state
                .ledger
                .iter()
                .rposition(|entry| entry.id == reservation.id)
            {
                if let Some(removed) = state.ledger.remove(pos) {
                    state.rolling_tokens = state.rolling_tokens.saturating_sub(removed.tokens);
                }
                true
            } else {
                reservation.total_tokens_gen.is_some()
                    || reservation.input_tokens_gen.is_some()
                    || reservation.requests_gen.is_some()
            }
        };
        if freed {
            self.notify.notify_waiters();
        }
    }

    fn reconcile(&self, reservation: Reservation, actual_tokens: u64) {
        let actual = actual_tokens.max(1);
        let reduced = {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            state.prune(Instant::now());

            reconcile_bucket(
                &mut state.total_tokens_bucket,
                reservation.total_tokens_gen,
                reservation.tokens,
                actual,
            );
            reconcile_bucket(
                &mut state.input_tokens_bucket,
                reservation.input_tokens_gen,
                reservation.tokens,
                actual,
            );

            if let Some(entry) = state
                .ledger
                .iter_mut()
                .rev()
                .find(|entry| entry.id == reservation.id)
            {
                let previous = entry.tokens;
                entry.tokens = actual;
                state.rolling_tokens = state
                    .rolling_tokens
                    .saturating_sub(previous)
                    .saturating_add(actual);
                actual < previous
            } else {
                actual < reservation.tokens
            }
        };
        if reduced {
            self.notify.notify_waiters();
        }
    }

    #[cfg(test)]
    pub(crate) fn learned_tpm(&self) -> Option<u64> {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.learned_tpm.map(|limit| limit.value)
    }

    #[cfg(test)]
    pub(crate) fn learned_rpm(&self) -> Option<u64> {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.learned_rpm.map(|limit| limit.value)
    }

    #[cfg(test)]
    pub(crate) fn rolling_tokens(&self) -> u64 {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.prune(Instant::now());
        state.rolling_tokens
    }

    #[cfg(test)]
    pub(crate) fn active_cooldown(&self) -> Option<Duration> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let now = Instant::now();
        state.prune(now);
        state
            .cooldown_until
            .and_then(|until| until.checked_duration_since(now))
    }
}

#[derive(Clone, Copy, Debug)]
enum PermitState {
    InFlight(Reservation),
    Accepted(Reservation),
    Finalized,
}

/// RAII guard for one in-flight token reservation on a [`TokenRatePacer`].
///
/// Dropping the permit before [`PacerPermit::mark_accepted`] (for instance on
/// task cancellation or pre-response transport failure) rolls back the reserved
/// tokens and notifies waiting tasks.
#[derive(Debug)]
pub(crate) struct PacerPermit<'a> {
    pacer: &'a TokenRatePacer,
    state: PermitState,
}

impl PacerPermit<'_> {
    /// Marks the HTTP request as accepted by the upstream server (`2xx` headers
    /// received), so dropping the stream mid-turn retains the estimated prompt
    /// tokens in the 60-second ledger unless reconciled with exact usage.
    pub(crate) fn mark_accepted(&mut self) {
        if let PermitState::InFlight(res) = self.state {
            self.state = PermitState::Accepted(res);
        }
    }

    /// Explicitly releases the reservation after a non-2xx HTTP status or
    /// transport error before server acceptance.
    pub(crate) fn release(&mut self) {
        match std::mem::replace(&mut self.state, PermitState::Finalized) {
            PermitState::InFlight(res) | PermitState::Accepted(res) => self.pacer.rollback(res),
            PermitState::Finalized => {}
        }
    }

    /// Replaces the estimated prompt token reservation with `actual_prompt_tokens`.
    pub(crate) fn reconcile_tokens(&mut self, actual_prompt_tokens: u64) {
        match std::mem::replace(&mut self.state, PermitState::Finalized) {
            PermitState::InFlight(res) | PermitState::Accepted(res) => {
                self.pacer.reconcile(res, actual_prompt_tokens);
            }
            PermitState::Finalized => {}
        }
    }

    /// Reconciles the reservation against a finished [`Completion`], replacing
    /// the byte-based estimate when `usage.prompt_tokens > 0` is reported.
    pub(crate) fn reconcile_completion(&mut self, completion: &Completion) {
        if let Some(actual) = completion
            .metrics()
            .and_then(|metrics| metrics.usage.as_ref())
            .map(|usage| u64::from(usage.prompt_tokens))
            .filter(|&tokens| tokens > 0)
        {
            self.reconcile_tokens(actual);
        } else {
            self.mark_accepted();
        }
    }
}

impl Drop for PacerPermit<'_> {
    fn drop(&mut self) {
        if let PermitState::InFlight(res) = self.state {
            self.pacer.rollback(res);
        }
    }
}

/// Bounded per-model registry of [`TokenRatePacer`] instances shared across
/// clones of a [`crate::GatewayClient`].
#[derive(Debug, Default)]
pub(crate) struct ModelPacers {
    by_model: Mutex<VecDeque<(String, Arc<TokenRatePacer>)>>,
}

impl ModelPacers {
    /// Returns the shared [`TokenRatePacer`] for `model`, creating one on first
    /// use and evicting the oldest entry if more than 64 distinct models are seen.
    #[must_use]
    pub(crate) fn for_model(&self, model: &str) -> Arc<TokenRatePacer> {
        let mut map = self.by_model.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((_, existing)) = map.iter().find(|(name, _)| name == model) {
            return Arc::clone(existing);
        }
        if map.len() >= MAX_TRACKED_MODELS {
            map.pop_front();
        }
        let pacer = Arc::new(TokenRatePacer::new());
        map.push_back((model.to_owned(), Arc::clone(&pacer)));
        pacer
    }
}

#[cfg(test)]
#[path = "pacer-tests.rs"]
mod tests;
