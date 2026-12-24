//! Adaptive, cancel-safe client-side rate-limit pacer for model requests.
//!
//! [`TokenRatePacer`] coordinates concurrent callers sharing one provider or
//! model endpoint across five signals:
//! 1. A cold-start first-headers probe gate that admits one initial request per
//!    pacer while sibling callers wait for the first HTTP response headers
//!    (warming the upstream KV prefix cache and calibrating rate limits before
//!    fan-out launches), with a 10-second step-open timeout so a stalled socket
//!    never blocks a run indefinitely.
//! 2. Zero-burst smooth GCRA slot reservation (`tat`) with a 1-second minimum
//!    inter-request launch gap, proportional token and short-horizon (`<= 300s`)
//!    request spacing, and debounced AIMD backoff and recovery on `429`, `503`,
//!    and `529` responses.
//! 3. A shared cooldown gate populated from retryable `429`, `503`, and `529`
//!    responses.
//! 4. Proactive header windows from OpenAI-compatible (`x-ratelimit-*`),
//!    OpenRouter (`x-ratelimit-reset` epoch milliseconds), and Anthropic
//!    (`anthropic-ratelimit-*`) response headers on both `200 OK` and error
//!    replies.
//! 5. A sliding 60-second uncached prompt-token and request ledger reconciled
//!    against streamed [`Completion`] usage (`prompt_tokens - cached_tokens`),
//!    rewinding overestimated `tat` slots down to `last_send + adaptive_min_gap`.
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

use crate::retry::{MAX_MODEL_RETRY_DELAY, MAX_RETRY_BODY_BYTES, parse_go_duration_or_secs};

/// Default minimum inter-request launch spacing on one provider or model pacer.
pub(crate) const DEFAULT_MIN_GAP: Duration = Duration::from_secs(1);

/// Sliding window duration for per-minute token and request limits.
const WINDOW_DURATION: Duration = Duration::from_secs(60);

/// Safety cushion added when waiting for sliding-window entries to age past 60s.
const WINDOW_EXPIRY_PAD: Duration = Duration::from_millis(100);

/// Empirical headroom percentage applied to rolling 60s tokens on a headerless 429.
const EMPIRICAL_HEADROOM_PCT: u64 = 85;

/// Longest header reset horizon accepted as an authoritative per-minute limit.
const MAX_PER_MINUTE_RESET: Duration = Duration::from_secs(120);

/// Longest header reset horizon paced proportionally as a short-horizon window
/// (ignoring daily quotas such as Groq RPD with `reset ~ 24h`).
const MAX_SHORT_RESET_HORIZON: Duration = Duration::from_secs(300);

/// Step-open interval admitting one additional waiting caller while the initial
/// cold-start probe has not yet received HTTP response headers.
const PROBE_STEP_OPEN: Duration = Duration::from_secs(10);

/// Additive step applied to `adaptive_min_gap` on a debounced `429`/`503`/`529`.
const AIMD_STEP_UP_GAP: Duration = Duration::from_secs(1);

/// Ceiling on AIMD `adaptive_min_gap` step-up.
const MAX_ADAPTIVE_MIN_GAP: Duration = Duration::from_secs(5);

/// Minimum spacing between AIMD backoff cuts so concurrent in-flight failures
/// from one burst step back once rather than compounding.
const AIMD_DEBOUNCE_WINDOW: Duration = Duration::from_secs(15);

/// Duration of clean active traffic required before each AIMD recovery step.
const AIMD_CLEAN_WINDOW: Duration = Duration::from_secs(10);

/// Basis-point denominator (`100% == 10_000`) for `effective_tpm` AIMD scaling.
const FULL_TPM_SCALE_BPS: u64 = 10_000;

/// Floor (`10% == 1_000`) on `effective_tpm` AIMD scaling.
const MIN_TPM_SCALE_BPS: u64 = 1_000;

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
    short_horizon: bool,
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
    send_at: Instant,
    assigned_tat: Instant,
    prev_tat: Option<Instant>,
    prev_last_send: Option<Instant>,
    is_probe: bool,
    total_tokens_gen: Option<u64>,
    input_tokens_gen: Option<u64>,
    requests_gen: Option<u64>,
}

enum ReserveOutcome {
    Reserved(Reservation),
    WaitUntil(Instant),
}

#[derive(Debug)]
struct PacerState {
    next_id: u64,
    next_generation: u64,
    probed: bool,
    probes_in_flight: u32,
    probe_cap: u32,
    next_probe_step_at: Option<Instant>,
    base_min_gap: Duration,
    adaptive_min_gap: Duration,
    tpm_scale_bps: u64,
    last_aimd_cut_at: Option<Instant>,
    clean_window_since: Option<Instant>,
    had_clean_traffic: bool,
    tat: Option<Instant>,
    last_send: Option<Instant>,
    cooldown_until: Option<Instant>,
    total_tokens_bucket: Option<HeaderBucket>,
    input_tokens_bucket: Option<HeaderBucket>,
    requests_bucket: Option<HeaderBucket>,
    learned_tpm: Option<LearnedLimit>,
    learned_rpm: Option<LearnedLimit>,
    ledger: VecDeque<LedgerEntry>,
    rolling_tokens: u64,
}

impl Default for PacerState {
    fn default() -> Self {
        Self::with_min_gap(DEFAULT_MIN_GAP)
    }
}

impl PacerState {
    fn with_min_gap(min_gap: Duration) -> Self {
        Self {
            next_id: 0,
            next_generation: 0,
            probed: false,
            probes_in_flight: 0,
            probe_cap: 1,
            next_probe_step_at: None,
            base_min_gap: min_gap,
            adaptive_min_gap: min_gap,
            tpm_scale_bps: FULL_TPM_SCALE_BPS,
            last_aimd_cut_at: None,
            clean_window_since: None,
            had_clean_traffic: false,
            tat: None,
            last_send: None,
            cooldown_until: None,
            total_tokens_bucket: None,
            input_tokens_bucket: None,
            requests_bucket: None,
            learned_tpm: None,
            learned_rpm: None,
            ledger: VecDeque::new(),
            rolling_tokens: 0,
        }
    }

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

    fn effective_tpm(&self) -> Option<u64> {
        self.learned_tpm.map(|limit| {
            let scaled = u128::from(limit.value) * u128::from(self.tpm_scale_bps)
                / u128::from(FULL_TPM_SCALE_BPS);
            u64::try_from(scaled)
                .unwrap_or(u64::MAX)
                .min(limit.value)
                .max(1)
        })
    }

    fn maybe_decay_aimd(&mut self, now: Instant) {
        if self.adaptive_min_gap <= self.base_min_gap && self.tpm_scale_bps >= FULL_TPM_SCALE_BPS {
            self.clean_window_since = None;
            self.had_clean_traffic = false;
            return;
        }
        if let Some(since) = self.clean_window_since
            && self.had_clean_traffic
            && now.saturating_duration_since(since) >= AIMD_CLEAN_WINDOW
        {
            let decayed_ns = self.adaptive_min_gap.as_nanos() * 9 / 10;
            let decayed = Duration::from_nanos(
                u64::try_from(decayed_ns.min(u128::from(u64::MAX))).unwrap_or(u64::MAX),
            );
            self.adaptive_min_gap = decayed.max(self.base_min_gap);
            self.tpm_scale_bps = (self.tpm_scale_bps.saturating_mul(105) / 100)
                .clamp(MIN_TPM_SCALE_BPS, FULL_TPM_SCALE_BPS);
            if self.adaptive_min_gap <= self.base_min_gap
                && self.tpm_scale_bps >= FULL_TPM_SCALE_BPS
            {
                self.clean_window_since = None;
                self.had_clean_traffic = false;
            } else {
                self.clean_window_since = Some(now);
                self.had_clean_traffic = false;
            }
        }
    }

    fn note_clean_activity(&mut self, now: Instant) {
        if self.adaptive_min_gap <= self.base_min_gap && self.tpm_scale_bps >= FULL_TPM_SCALE_BPS {
            return;
        }
        if self.cooldown_until.is_some_and(|until| now < until) {
            return;
        }
        match self.clean_window_since {
            Some(since) if now >= since => {
                if !self.had_clean_traffic {
                    self.clean_window_since = Some(now);
                    self.had_clean_traffic = true;
                }
            }
            None => {
                self.clean_window_since = Some(now);
                self.had_clean_traffic = true;
            }
            Some(_) => {}
        }
    }

    fn note_aimd_overload(&mut self, status: u16, now: Instant) {
        if !matches!(status, 429 | 503 | 529) {
            return;
        }
        let debounced = self
            .last_aimd_cut_at
            .is_some_and(|prev| now.saturating_duration_since(prev) < AIMD_DEBOUNCE_WINDOW);
        if !debounced {
            self.last_aimd_cut_at = Some(now);
            let max_gap = MAX_ADAPTIVE_MIN_GAP.max(self.base_min_gap);
            self.adaptive_min_gap = self
                .adaptive_min_gap
                .saturating_add(AIMD_STEP_UP_GAP)
                .min(max_gap);
            self.tpm_scale_bps =
                (self.tpm_scale_bps.saturating_mul(80) / 100).max(MIN_TPM_SCALE_BPS);
        }
        let resume = self.cooldown_until.map_or(now, |until| until.max(now));
        self.clean_window_since = Some(resume);
        self.had_clean_traffic = false;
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

    fn compute_step(&self, now: Instant, tokens: u64) -> Duration {
        let mut step = self.adaptive_min_gap;

        if tokens > 0 {
            for bucket in [&self.total_tokens_bucket, &self.input_tokens_bucket]
                .into_iter()
                .flatten()
            {
                if !bucket.short_horizon {
                    continue;
                }
                let effective_rem = bucket.remaining.saturating_sub(bucket.consumed_since);
                let reset_in = bucket.reset_at.saturating_duration_since(now);
                if effective_rem > 0 && !reset_in.is_zero() {
                    step = step.max(proportional_gap(reset_in, tokens, effective_rem));
                }
            }

            if let Some(eff_tpm) = self.effective_tpm() {
                step = step.max(proportional_gap(WINDOW_DURATION, tokens, eff_tpm));
            }
        }

        if let Some(req_bucket) = &self.requests_bucket
            && req_bucket.short_horizon
        {
            let effective_reqs = req_bucket
                .remaining
                .saturating_sub(req_bucket.consumed_since);
            let reset_in = req_bucket.reset_at.saturating_duration_since(now);
            if effective_reqs > 0 && !reset_in.is_zero() {
                step = step.max(proportional_gap(reset_in, 1, effective_reqs));
            }
        }

        if let Some(rpm) = self.learned_rpm.map(|limit| limit.value) {
            step = step.max(proportional_gap(WINDOW_DURATION, 1, rpm));
        }

        step.min(MAX_MODEL_RETRY_DELAY)
    }

    fn check_or_reserve(&mut self, now: Instant, est_prompt_tokens: u64) -> ReserveOutcome {
        let tokens = est_prompt_tokens.max(1);
        self.maybe_decay_aimd(now);

        let mut wait_until: Option<Instant> = None;
        let mut bump = |target: Instant| {
            wait_until = Some(wait_until.map_or(target, |prev| prev.max(target)));
        };

        // 0. Cold-start first-headers probe gate (10s step-open per pacer).
        let mut step_open_probe = false;
        if !self.probed && self.probes_in_flight >= self.probe_cap {
            match self.next_probe_step_at {
                Some(step_at) if now >= step_at => {
                    step_open_probe = true;
                }
                Some(step_at) => {
                    bump(step_at);
                }
                None => {
                    let step_at = now.checked_add(PROBE_STEP_OPEN).unwrap_or(now);
                    self.next_probe_step_at = Some(step_at);
                    bump(step_at);
                }
            }
        }

        // A. Shared cooldown gate across sibling tasks.
        if let Some(until) = self.cooldown_until
            && until > now
        {
            bump(until);
        }

        // B. Monotonic GCRA Theoretical Arrival Time (`tat`) slot gate.
        if let Some(tat) = self.tat
            && tat > now
        {
            bump(tat);
        }

        // C. Proactive header-driven token and request exhaustion gates.
        let fallback_tpm = self.effective_tpm();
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

        // D. Sliding 60-second uncached token and request windows.
        if let Some(eff_tpm) = fallback_tpm {
            if tokens <= eff_tpm {
                if self.rolling_tokens.saturating_add(tokens) > eff_tpm {
                    let mut freed = 0_u64;
                    for entry in &self.ledger {
                        freed = freed.saturating_add(entry.tokens);
                        if self
                            .rolling_tokens
                            .saturating_sub(freed)
                            .saturating_add(tokens)
                            <= eff_tpm
                        {
                            bump(expiry_deadline(entry.at, now));
                            break;
                        }
                    }
                }
            } else if let Some(newest) = self.ledger.back() {
                // Single request exceeds effective_tpm: wait only until the active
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

        let step = self.compute_step(now, tokens);
        let is_probe = !self.probed;
        if is_probe {
            self.probes_in_flight = self.probes_in_flight.saturating_add(1);
            if step_open_probe {
                self.probe_cap = self.probes_in_flight;
            }
            if step_open_probe || self.next_probe_step_at.is_none() {
                self.next_probe_step_at = now.checked_add(PROBE_STEP_OPEN);
            }
        }

        let prev_tat = self.tat;
        let prev_last_send = self.last_send;
        let assigned_tat = now.checked_add(step).unwrap_or(now);
        self.tat = Some(assigned_tat);
        self.last_send = Some(now);
        self.note_clean_activity(now);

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
            send_at: now,
            assigned_tat,
            prev_tat,
            prev_last_send,
            is_probe,
            total_tokens_gen,
            input_tokens_gen,
            requests_gen,
        })
    }

    fn rollback_reservation(&mut self, reservation: Reservation) -> bool {
        if let Some(gen_id) = reservation.total_tokens_gen
            && let Some(bucket) = self
                .total_tokens_bucket
                .as_mut()
                .filter(|b| b.generation == gen_id)
        {
            bucket.consumed_since = bucket.consumed_since.saturating_sub(reservation.tokens);
        }
        if let Some(gen_id) = reservation.input_tokens_gen
            && let Some(bucket) = self
                .input_tokens_bucket
                .as_mut()
                .filter(|b| b.generation == gen_id)
        {
            bucket.consumed_since = bucket.consumed_since.saturating_sub(reservation.tokens);
        }
        if let Some(gen_id) = reservation.requests_gen
            && let Some(bucket) = self
                .requests_bucket
                .as_mut()
                .filter(|b| b.generation == gen_id)
        {
            bucket.consumed_since = bucket.consumed_since.saturating_sub(1);
        }

        let mut woke_probe = false;
        if reservation.is_probe {
            self.probes_in_flight = self.probes_in_flight.saturating_sub(1);
            self.probe_cap = self.probe_cap.saturating_sub(1).max(1);
            if self.probes_in_flight == 0 {
                self.next_probe_step_at = None;
            }
            woke_probe = !self.probed;
        }

        let mut rewound_tat = false;
        if self.last_send == Some(reservation.send_at) && self.tat == Some(reservation.assigned_tat)
        {
            self.tat = reservation.prev_tat;
            self.last_send = reservation.prev_last_send;
            rewound_tat = true;
        }

        let removed_ledger = if let Some(pos) = self
            .ledger
            .iter()
            .rposition(|entry| entry.id == reservation.id)
        {
            if let Some(removed) = self.ledger.remove(pos) {
                self.rolling_tokens = self.rolling_tokens.saturating_sub(removed.tokens);
            }
            true
        } else {
            false
        };

        removed_ledger
            || woke_probe
            || rewound_tat
            || reservation.total_tokens_gen.is_some()
            || reservation.input_tokens_gen.is_some()
            || reservation.requests_gen.is_some()
    }

    fn extend_cooldown(&mut self, now: Instant, delay: Duration) {
        let capped_delay = delay.min(MAX_MODEL_RETRY_DELAY);
        if !capped_delay.is_zero()
            && let Some(resume_at) = now.checked_add(capped_delay)
        {
            self.cooldown_until = Some(
                self.cooldown_until
                    .map_or(resume_at, |prev| prev.max(resume_at)),
            );
        }
    }

    fn note_rate_limit_locked(
        &mut self,
        status: u16,
        delay: Duration,
        headers: &HeaderMap,
        raw_body: &[u8],
        rejected_est_tokens: u64,
        now: Instant,
        wall_now: SystemTime,
    ) -> bool {
        let was_unprobed = !self.probed;
        self.probed = true;
        self.next_probe_step_at = None;

        self.extend_cooldown(now, delay);
        self.note_aimd_overload(status, now);
        let header_obs = self.apply_headers(headers, now, wall_now);
        if status != 429 {
            return was_unprobed;
        }

        let signals = extract_429_quota_signals(raw_body);
        if let Some(tpm) = signals.token_per_minute_limit {
            self.set_authoritative_tpm(tpm);
        }
        if let Some(rpm) = signals.request_per_minute_limit {
            self.set_authoritative_rpm(rpm);
        }

        let rpm_only = header_obs.is_rpm_only_exhaustion()
            || (signals.saw_request_violation && !signals.saw_token_violation);
        if !header_obs.learned_tpm
            && signals.token_per_minute_limit.is_none()
            && !rpm_only
            && self.rolling_tokens > 0
        {
            let floor = rejected_est_tokens.max(1);
            let empirical =
                (self.rolling_tokens.saturating_mul(EMPIRICAL_HEADROOM_PCT) / 100).max(floor);
            self.set_empirical_tpm(empirical);
        }

        was_unprobed
    }

    fn apply_headers(
        &mut self,
        headers: &HeaderMap,
        now: Instant,
        wall_now: SystemTime,
    ) -> HeaderObservations {
        let mut obs = HeaderObservations::default();

        // 1. OpenAI / Groq / xAI / Anthropic combined token headers.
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

        // 3. Request headers (OpenAI, Anthropic, or OpenRouter unsuffixed x-ratelimit-*).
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
        })
        .or_else(|| {
            parse_first_segment_bucket_headers(
                headers,
                "x-ratelimit-limit",
                "x-ratelimit-remaining",
                "x-ratelimit-reset",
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
        let raw_delay = parsed.reset_after?;
        if raw_delay.is_zero() {
            return None;
        }
        let short_horizon = raw_delay <= MAX_SHORT_RESET_HORIZON;
        let delay = raw_delay.min(MAX_MODEL_RETRY_DELAY);
        let reset_at = now.checked_add(delay)?;
        let generation = self.alloc_generation();
        Some(HeaderBucket {
            generation,
            limit: parsed.limit,
            remaining,
            reset_at,
            short_horizon,
            consumed_since: 0,
        })
    }
}

fn proportional_gap(window: Duration, numer: u64, denom: u64) -> Duration {
    if numer == 0 || denom == 0 {
        return Duration::ZERO;
    }
    let ns = window.as_nanos().saturating_mul(u128::from(numer)) / u128::from(denom);
    Duration::from_nanos(u64::try_from(ns.min(u128::from(u64::MAX))).unwrap_or(u64::MAX))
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

fn parse_first_segment_bucket_headers(
    headers: &HeaderMap,
    limit_name: &str,
    remaining_name: &str,
    reset_name: &str,
    wall_now: SystemTime,
) -> Option<ParsedHeaderBucket> {
    let first_seg = |name: &str| header_str(headers, name).and_then(|raw| raw.split(',').next());
    let limit = first_seg(limit_name)
        .and_then(parse_non_negative_u64)
        .filter(|&v| v > 0);
    let remaining = first_seg(remaining_name).and_then(parse_non_negative_u64);
    let reset_after = first_seg(reset_name).and_then(|raw| parse_reset_duration(raw, wall_now));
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
/// - Numeric seconds (`"12.5"`), Unix epoch seconds (`1_000_000_000 ..= 1_000_000_000_000`),
///   or Unix epoch milliseconds (`> 1_000_000_000_000`, as emitted by OpenRouter)
pub(crate) fn parse_reset_duration(raw: &str, wall_now: SystemTime) -> Option<Duration> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(delay) = parse_rfc3339_delay(trimmed, wall_now) {
        return Some(delay);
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
    if let Ok(num) = trimmed.parse::<f64>()
        && num.is_finite()
        && num >= 1_000_000_000.0
    {
        let epoch_secs = if num > 1_000_000_000_000.0 {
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
    /// Creates an uninitialized pacer with empty windows, cold-start probe
    /// gating enabled, and [`DEFAULT_MIN_GAP`] (`1s`) inter-request spacing.
    #[must_use]
    pub(crate) fn new() -> Self {
        Self::with_min_gap(DEFAULT_MIN_GAP)
    }

    /// Creates an uninitialized pacer with a custom minimum inter-request launch gap.
    #[must_use]
    pub(crate) fn with_min_gap(min_gap: Duration) -> Self {
        Self {
            state: Mutex::new(PacerState::with_min_gap(min_gap)),
            notify: Notify::new(),
        }
    }

    /// A pool may forget a uniquely owned pacer once all send gates expire.
    /// Even a fully cached prompt leaves a request in the sliding window.
    pub(crate) fn is_idle(&mut self) -> bool {
        let state = self.state.get_mut().unwrap_or_else(PoisonError::into_inner);
        let now = Instant::now();
        state.prune(now);
        state.cooldown_until.is_none()
            && state.tat.is_none_or(|next| next <= now)
            && state.total_tokens_bucket.is_none()
            && state.input_tokens_bucket.is_none()
            && state.requests_bucket.is_none()
            && state.ledger.is_empty()
    }

    /// Waits for the cold-start probe gate, any active cooldown, GCRA `tat`
    /// slot, header reset window, and 60-second sliding budget, then reserves
    /// `est_prompt_tokens` under a cancel-safe [`PacerPermit`].
    pub(crate) async fn acquire(&self, est_prompt_tokens: u64) -> PacerPermit<'_> {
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
                match state.check_or_reserve(now, est_prompt_tokens) {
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

    /// Consumes rate-limit headers from an accepted `2xx` HTTP response,
    /// opens the cold-start probe gate, and wakes any waiting sibling callers.
    pub(crate) fn observe_headers(&self, headers: &HeaderMap) {
        self.observe_headers_at(headers, Instant::now(), SystemTime::now());
    }

    pub(crate) fn observe_headers_at(
        &self,
        headers: &HeaderMap,
        now: Instant,
        wall_now: SystemTime,
    ) {
        let was_unprobed = {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            state.prune(now);
            state.maybe_decay_aimd(now);
            let was_unprobed = !state.probed;
            state.probed = true;
            state.next_probe_step_at = None;
            state.note_clean_activity(now);
            state.apply_headers(headers, now, wall_now);
            was_unprobed
        };
        if was_unprobed {
            self.notify.notify_waiters();
        }
    }

    #[cfg(test)]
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
        let was_unprobed = {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            state.prune(now);
            state.note_rate_limit_locked(
                status,
                delay,
                headers,
                raw_body,
                rejected_est_tokens,
                now,
                wall_now,
            )
        };
        if was_unprobed {
            self.notify.notify_waiters();
        }
    }

    fn rollback(&self, reservation: Reservation) {
        let freed = {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            state.prune(Instant::now());
            state.rollback_reservation(reservation)
        };
        if freed {
            self.notify.notify_waiters();
        }
    }

    fn rollback_and_note_rate_limit(
        &self,
        reservation: Option<Reservation>,
        status: u16,
        delay: Duration,
        headers: &HeaderMap,
        raw_body: &[u8],
        rejected_est_tokens: u64,
    ) {
        let should_wake = {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            let now = Instant::now();
            let wall_now = SystemTime::now();
            state.prune(now);
            let freed = reservation.is_some_and(|res| state.rollback_reservation(res));
            let was_unprobed = state.note_rate_limit_locked(
                status,
                delay,
                headers,
                raw_body,
                rejected_est_tokens,
                now,
                wall_now,
            );
            freed || was_unprobed
        };
        if should_wake {
            self.notify.notify_waiters();
        }
    }

    fn reconcile(&self, reservation: Reservation, billed_tokens: u64) {
        let should_wake = {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            let now = Instant::now();
            state.prune(now);

            reconcile_bucket(
                &mut state.total_tokens_bucket,
                reservation.total_tokens_gen,
                reservation.tokens,
                billed_tokens,
            );
            reconcile_bucket(
                &mut state.input_tokens_bucket,
                reservation.input_tokens_gen,
                reservation.tokens,
                billed_tokens,
            );

            let ledger_reduced = if let Some(entry) = state
                .ledger
                .iter_mut()
                .rev()
                .find(|entry| entry.id == reservation.id)
            {
                let previous = entry.tokens;
                entry.tokens = billed_tokens;
                state.rolling_tokens = state
                    .rolling_tokens
                    .saturating_sub(previous)
                    .saturating_add(billed_tokens);
                billed_tokens < previous
            } else {
                billed_tokens < reservation.tokens
            };

            let mut tat_rewound = false;
            if billed_tokens < reservation.tokens
                && state.last_send == Some(reservation.send_at)
                && let Some(current_tat) = state.tat
            {
                let reconciled_step = state.compute_step(now, billed_tokens);
                let candidate = reservation
                    .send_at
                    .checked_add(reconciled_step)
                    .unwrap_or(reservation.send_at);
                let min_allowed = reservation
                    .send_at
                    .checked_add(state.adaptive_min_gap)
                    .unwrap_or(reservation.send_at);
                let new_tat = candidate.max(min_allowed);
                if new_tat < current_tat {
                    state.tat = Some(new_tat);
                    tat_rewound = true;
                }
            }

            ledger_reduced || tat_rewound
        };
        if should_wake {
            self.notify.notify_waiters();
        }
    }

    #[cfg(test)]
    pub(crate) fn learned_tpm(&self) -> Option<u64> {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.learned_tpm.map(|limit| limit.value)
    }

    #[cfg(test)]
    pub(crate) fn effective_tpm(&self) -> Option<u64> {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.effective_tpm()
    }

    #[cfg(test)]
    pub(crate) fn adaptive_min_gap(&self) -> Duration {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.adaptive_min_gap
    }

    #[cfg(test)]
    pub(crate) fn is_probed(&self) -> bool {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.probed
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
/// Dropping the permit before [`PacerPermit::mark_accepted`] or
/// [`PacerPermit::note_headers_received`] (for instance on task cancellation
/// or pre-response transport failure) rolls back the reserved tokens and
/// notifies waiting tasks.
#[derive(Debug)]
pub(crate) struct PacerPermit<'a> {
    pacer: &'a TokenRatePacer,
    state: PermitState,
}

impl PacerPermit<'_> {
    /// Preserve a known delay even if reading the rejection body fails or
    /// is canceled. Full quota accounting still runs once, on rejection.
    pub(crate) fn note_retry_after(&self, delay: Duration) {
        self.pacer
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_cooldown(Instant::now(), delay);
    }

    /// Marks the HTTP request as accepted by the upstream server (`2xx` headers
    /// received), parses rate-limit headers immediately before SSE streaming
    /// begins, opens the cold-start probe gate, and wakes waiting siblings.
    pub(crate) fn note_headers_received(&mut self, headers: &HeaderMap) {
        self.mark_accepted();
        self.pacer.observe_headers(headers);
    }

    /// Marks the reservation accepted without applying headers.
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

    /// Atomically releases a rejected attempt and records its rate-limit or
    /// overload signal under one lock acquisition so waiting siblings observe
    /// the new cooldown before waking.
    pub(crate) fn release_with_rate_limit(
        &mut self,
        status: u16,
        delay: Duration,
        headers: &HeaderMap,
        raw_body: &[u8],
        rejected_est_tokens: u64,
    ) {
        let reservation = match std::mem::replace(&mut self.state, PermitState::Finalized) {
            PermitState::InFlight(res) | PermitState::Accepted(res) => Some(res),
            PermitState::Finalized => None,
        };
        self.pacer.rollback_and_note_rate_limit(
            reservation,
            status,
            delay,
            headers,
            raw_body,
            rejected_est_tokens,
        );
    }

    /// Replaces the estimated prompt token reservation with `billed_prompt_tokens`.
    pub(crate) fn reconcile_tokens(&mut self, billed_prompt_tokens: u64) {
        match std::mem::replace(&mut self.state, PermitState::Finalized) {
            PermitState::InFlight(res) | PermitState::Accepted(res) => {
                self.pacer.reconcile(res, billed_prompt_tokens);
            }
            PermitState::Finalized => {}
        }
    }

    /// Reconciles the reservation against a finished [`Completion`], replacing
    /// the byte-based estimate with uncached ITPM tokens
    /// (`prompt_tokens.saturating_sub(cached_tokens)`) when `prompt_tokens > 0`.
    pub(crate) fn reconcile_completion(&mut self, completion: &Completion) {
        if let Some(usage) = completion
            .metrics()
            .and_then(|metrics| metrics.usage.as_ref())
            .filter(|usage| usage.prompt_tokens > 0)
        {
            let uncached = usage
                .prompt_tokens
                .saturating_sub(usage.cached_tokens.unwrap_or(0));
            self.reconcile_tokens(u64::from(uncached));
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
    /// use and evicting the least-recently-used entry if more than 64 distinct
    /// models are tracked.
    #[must_use]
    pub(crate) fn for_model(&self, model: &str) -> Arc<TokenRatePacer> {
        let mut map = self.by_model.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(pos) = map.iter().position(|(name, _)| name == model)
            && let Some(entry) = map.remove(pos)
        {
            let pacer = Arc::clone(&entry.1);
            map.push_back(entry);
            return pacer;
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
