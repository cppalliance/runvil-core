use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use reqwest::header::{HeaderMap, HeaderValue};
use runvil_types::{CallMetrics, Completion, CompletionResult, Usage};
use tokio::time::{self, Instant};

use super::*;

fn header_map(entries: &[(&'static str, &str)]) -> HeaderMap {
    let mut map = HeaderMap::new();
    for &(name, value) in entries {
        map.insert(name, HeaderValue::from_str(value).expect("valid header"));
    }
    map
}

fn completion_with_prompt_tokens(prompt_tokens: u32) -> Completion {
    let usage = Usage::new(prompt_tokens, 12, prompt_tokens + 12);
    let metrics = CallMetrics::new().with_usage(Some(usage));
    Completion::from_result(CompletionResult::Text("ok".to_owned()), "m")
        .expect("valid completion")
        .with_metrics(metrics)
}

#[tokio::test(start_paused = true)]
async fn openai_200_headers_proactively_pace_tokens_and_requests_and_cap_long_resets() {
    let pacer = TokenRatePacer::new();
    let wall = UNIX_EPOCH + Duration::from_secs(1_797_800_000);

    // Report 200 remaining tokens out of 10,000 resetting in 150ms.
    pacer.observe_headers_at(
        &header_map(&[
            ("x-ratelimit-limit-tokens", "10000"),
            ("x-ratelimit-remaining-tokens", "200"),
            ("x-ratelimit-reset-tokens", "150ms"),
        ]),
        Instant::now(),
        wall,
    );
    assert_eq!(pacer.learned_tpm(), Some(10_000));

    // First call of 150 tokens fits immediately (200 >= 150), leaving 50 effective remaining.
    let t0 = Instant::now();
    let mut first = pacer.acquire_with_stagger(150, Duration::ZERO).await;
    first.mark_accepted();
    assert_eq!(t0.elapsed(), Duration::ZERO);

    // Second call of 100 tokens exceeds effective remaining (50 < 100) and waits 150ms.
    let mut second = pacer.acquire_with_stagger(100, Duration::ZERO).await;
    second.mark_accepted();
    assert_eq!(t0.elapsed(), Duration::from_millis(150));

    // Exhausted remaining-requests bucket paces until reset.
    let t1 = Instant::now();
    pacer.observe_headers_at(
        &header_map(&[
            ("x-ratelimit-limit-requests", "60"),
            ("x-ratelimit-remaining-requests", "1"),
            ("x-ratelimit-reset-requests", "240ms"),
        ]),
        t1,
        wall,
    );
    assert_eq!(pacer.learned_rpm(), Some(60));

    let mut req1 = pacer.acquire_with_stagger(10, Duration::ZERO).await;
    req1.mark_accepted();
    assert_eq!(t1.elapsed(), Duration::ZERO);

    let mut req2 = pacer.acquire_with_stagger(10, Duration::ZERO).await;
    req2.mark_accepted();
    assert_eq!(t1.elapsed(), Duration::from_millis(240));

    // A multi-minute reset header ("6m12.5s") is capped at MAX_MODEL_RETRY_DELAY (65s)
    // and does not overwrite the 60s learned_tpm with a multi-minute bucket limit.
    let t2 = Instant::now();
    pacer.observe_headers_at(
        &header_map(&[
            ("x-ratelimit-limit-tokens", "999999"),
            ("x-ratelimit-remaining-tokens", "0"),
            ("x-ratelimit-reset-tokens", "6m12.5s"),
        ]),
        t2,
        wall,
    );
    assert_eq!(
        pacer.learned_tpm(),
        Some(10_000),
        "a >120s reset window is a multi-minute/daily quota, not per-minute TPM"
    );
    let mut capped = pacer.acquire_with_stagger(10, Duration::ZERO).await;
    capped.mark_accepted();
    assert_eq!(t2.elapsed(), Duration::from_secs(65));
}

#[tokio::test(start_paused = true)]
async fn anthropic_rfc3339_headers_parse_offsets_and_proactively_pace() {
    // 2026-12-20T20:00:05Z == 20807 days * 86400 + 72005 = 1_797_796_805s.
    let base_wall = UNIX_EPOCH + Duration::from_secs(1_797_796_805);
    assert_eq!(
        parse_reset_duration("2026-12-20T20:00:05.220Z", base_wall),
        Some(Duration::from_millis(220))
    );
    assert_eq!(
        parse_reset_duration("2026-12-20T12:00:06.500-08:00", base_wall),
        Some(Duration::from_millis(1500))
    );
    assert_eq!(
        parse_reset_duration("2026-12-20T22:00:07+02:00", base_wall),
        Some(Duration::from_secs(2))
    );
    assert_eq!(
        parse_reset_duration("2026-12-20T19:59:55Z", base_wall),
        Some(Duration::ZERO),
        "past RFC 3339 timestamp yields zero wait"
    );
    // Leap day validation: 2024-02-29 is valid; 2025-02-29 is rejected.
    assert!(parse_reset_duration("2024-02-29T00:00:00Z", UNIX_EPOCH).is_some());
    assert!(parse_reset_duration("2025-02-29T00:00:00Z", UNIX_EPOCH).is_none());

    let pacer = TokenRatePacer::new();
    let t0 = Instant::now();
    pacer.observe_headers_at(
        &header_map(&[
            ("anthropic-ratelimit-input-tokens-limit", "40000"),
            ("anthropic-ratelimit-input-tokens-remaining", "80"),
            (
                "anthropic-ratelimit-input-tokens-reset",
                "2026-12-20T20:00:05.220Z",
            ),
            ("anthropic-ratelimit-tokens-limit", "48000"),
            ("anthropic-ratelimit-tokens-remaining", "8080"),
            (
                "anthropic-ratelimit-tokens-reset",
                "2026-12-20T20:00:05.220Z",
            ),
            ("anthropic-ratelimit-requests-limit", "50"),
            ("anthropic-ratelimit-requests-remaining", "49"),
            (
                "anthropic-ratelimit-requests-reset",
                "2026-12-20T20:00:05.220Z",
            ),
        ]),
        t0,
        base_wall,
    );
    assert_eq!(pacer.learned_tpm(), Some(40_000));
    assert_eq!(pacer.learned_rpm(), Some(50));

    let mut permit = pacer.acquire_with_stagger(250, Duration::ZERO).await;
    permit.mark_accepted();
    assert_eq!(
        t0.elapsed(),
        Duration::from_millis(220),
        "tight input-tokens bucket paces even when combined tokens has room"
    );
}

#[tokio::test(start_paused = true)]
async fn gemini_429_quotafailure_shares_cooldown_learns_tpm_and_falls_back_empirically() {
    let pacer = Arc::new(TokenRatePacer::new());
    let wall = UNIX_EPOCH + Duration::from_secs(1_797_800_000);
    let gemini_429 = serde_json::json!({
        "error": {
            "code": 429,
            "message": "Resource has been exhausted. Please retry in 2s.",
            "status": "RESOURCE_EXHAUSTED",
            "details": [
                {
                    "@type": "type.googleapis.com/google.rpc.QuotaFailure",
                    "violations": [{
                        "quotaMetric": "generativelanguage.googleapis.com/generate_content_paid_tier_1_input_token_count",
                        "quotaId": "GenerateContentInputTokenCountPerModelPerMinute",
                        "quotaValue": "10000"
                    }]
                },
                {
                    "@type": "type.googleapis.com/google.rpc.RetryInfo",
                    "retryDelay": "2s"
                }
            ]
        }
    })
    .to_string();

    let t0 = Instant::now();
    pacer.note_rate_limit_at(
        429,
        Duration::from_secs(2),
        &HeaderMap::new(),
        gemini_429.as_bytes(),
        4_000,
        t0,
        wall,
    );
    assert_eq!(pacer.learned_tpm(), Some(10_000));
    assert_eq!(pacer.active_cooldown(), Some(Duration::from_secs(2)));

    // Spawn 3 concurrent waiters: two of 4,000 tokens fit inside 10,000 TPM once
    // cooldown + stagger clears, while the third (12,000 > 10,000) must wait for
    // the 60s sliding window (+100ms pad) after the first wave!
    let mut handles = Vec::new();
    for stagger_ms in [20_u64, 90, 170] {
        let p = Arc::clone(&pacer);
        handles.push(tokio::spawn(async move {
            let mut permit = p
                .acquire_with_stagger(4_000, Duration::from_millis(stagger_ms))
                .await;
            permit.mark_accepted();
            t0.elapsed()
        }));
    }

    let mut finish_times = Vec::new();
    for handle in handles {
        finish_times.push(handle.await.expect("task joined"));
    }
    finish_times.sort();
    assert_eq!(finish_times[0], Duration::from_millis(2_020));
    assert_eq!(finish_times[1], Duration::from_millis(2_090));
    assert_eq!(
        finish_times[2],
        Duration::from_millis(2_020 + 60_100),
        "third 4,000-token caller waits 60.1s after first caller so rolling tokens stay <= 10,000"
    );

    // Prose limit extraction ("limit: 3000000" and "Limit 30000, Used 28000").
    let prose_pacer = TokenRatePacer::new();
    let gemini_prose = br#"{"error":{"message":"Quota exceeded for metric: generativelanguage.googleapis.com/generate_content_input_token_count, limit: 3000000\nPlease retry in 5s."}}"#;
    prose_pacer.note_rate_limit_at(
        429,
        Duration::from_secs(5),
        &HeaderMap::new(),
        gemini_prose,
        1_000,
        Instant::now(),
        wall,
    );
    assert_eq!(prose_pacer.learned_tpm(), Some(3_000_000));

    let openai_prose = br#"{"error":{"message":"Rate limit reached for gpt-4o on tokens per min (TPM): Limit 30000, Used 29000, Requested 2000. Please try again in 2s."}}"#;
    prose_pacer.note_rate_limit_at(
        429,
        Duration::from_secs(2),
        &HeaderMap::new(),
        openai_prose,
        2_000,
        Instant::now(),
        wall,
    );
    assert_eq!(prose_pacer.learned_tpm(), Some(30_000));

    // Empirical 85% fallback when headerless 429 omits quotaValue and prose limit.
    let empirical_pacer = TokenRatePacer::new();
    // Cold 429 with W == 0 leaves learned_tpm unset.
    empirical_pacer.note_rate_limit_at(
        429,
        Duration::from_secs(1),
        &HeaderMap::new(),
        br#"{"error":{"message":"RESOURCE_EXHAUSTED"}}"#,
        4_000,
        Instant::now(),
        wall,
    );
    assert_eq!(empirical_pacer.learned_tpm(), None);

    time::advance(Duration::from_secs(2)).await;
    // Commit 20,000 accepted tokens in the 60s window, then hit a headerless 429
    // on a 4,000-token attempt (released before note_rate_limit).
    let mut accepted = empirical_pacer
        .acquire_with_stagger(20_000, Duration::ZERO)
        .await;
    accepted.mark_accepted();
    let mut rejected = empirical_pacer
        .acquire_with_stagger(4_000, Duration::ZERO)
        .await;
    rejected.release();
    assert_eq!(empirical_pacer.rolling_tokens(), 20_000);

    empirical_pacer.note_rate_limit_at(
        429,
        Duration::from_secs(1),
        &HeaderMap::new(),
        br#"{"error":{"message":"Resource exhausted. Please retry in 1s."}}"#,
        4_000,
        Instant::now(),
        wall,
    );
    assert_eq!(
        empirical_pacer.learned_tpm(),
        Some(17_000),
        "85% of 20,000 rolling tokens = 17,000 empirical TPM"
    );
}

#[tokio::test(start_paused = true)]
async fn reconciliation_wakes_waiters_and_raii_drop_cleans_up_canceled_reservations() {
    let pacer = Arc::new(TokenRatePacer::new());
    let wall = UNIX_EPOCH + Duration::from_secs(1_797_800_000);
    pacer.observe_headers_at(
        &header_map(&[("x-ratelimit-limit-tokens", "10000")]),
        Instant::now(),
        wall,
    );
    assert_eq!(pacer.learned_tpm(), Some(10_000));

    // Reserve an overestimated 8,000 tokens.
    let mut permit1 = pacer.acquire_with_stagger(8_000, Duration::ZERO).await;
    permit1.mark_accepted();
    assert_eq!(pacer.rolling_tokens(), 8_000);

    // A canceled future waiting in `acquire` must never leak phantom tokens.
    let timed_out = time::timeout(
        Duration::from_millis(50),
        pacer.acquire_with_stagger(5_000, Duration::ZERO),
    )
    .await;
    assert!(
        timed_out.is_err(),
        "5,000-token request must wait while 8,000/10,000 is held"
    );
    assert_eq!(pacer.rolling_tokens(), 8_000);

    // Spawn a waiter needing 5,000 tokens; reconciling permit1 down to 2,500 actual
    // prompt_tokens must wake the waiter immediately without waiting 60s.
    let waiter_start = Instant::now();
    let pacer_clone = Arc::clone(&pacer);
    let waiter_task = tokio::spawn(async move {
        let mut p2 = pacer_clone
            .acquire_with_stagger(5_000, Duration::ZERO)
            .await;
        p2.mark_accepted();
        waiter_start.elapsed()
    });
    time::sleep(Duration::from_millis(25)).await;
    permit1.reconcile_completion(&completion_with_prompt_tokens(2_500));

    let wake_elapsed = waiter_task.await.expect("waiter joined");
    assert_eq!(
        wake_elapsed,
        Duration::from_millis(25),
        "downward reconciliation must wake blocked callers immediately"
    );
    assert_eq!(pacer.rolling_tokens(), 7_500);

    // Dropping an InFlight permit (canceled before 200 OK) releases its reservation.
    {
        let _in_flight = pacer.acquire_with_stagger(2_000, Duration::ZERO).await;
        assert_eq!(pacer.rolling_tokens(), 9_500);
    }
    assert_eq!(
        pacer.rolling_tokens(),
        7_500,
        "RAII drop of unaccepted permit removes its tokens from the 60s ledger"
    );
}

#[tokio::test(start_paused = true)]
async fn single_request_exceeding_learned_tpm_waits_for_empty_window_without_deadlocking() {
    let pacer = TokenRatePacer::new();
    let wall = UNIX_EPOCH + Duration::from_secs(1_797_800_000);
    pacer.observe_headers_at(
        &header_map(&[("x-ratelimit-limit-tokens", "10000")]),
        Instant::now(),
        wall,
    );

    // When window is already empty (0 tokens), a 25,000-token request proceeds at once.
    let t0 = Instant::now();
    let mut giant_cold = pacer.acquire_with_stagger(25_000, Duration::ZERO).await;
    giant_cold.release();
    assert_eq!(t0.elapsed(), Duration::ZERO);

    // Commit 1,500 tokens at t=0, advance 15s, then submit a 25,000-token request:
    // it must wait 45.1s (until t=60.1s when rolling_tokens == 0) and then proceed.
    let mut small = pacer.acquire_with_stagger(1_500, Duration::ZERO).await;
    small.mark_accepted();
    time::advance(Duration::from_secs(15)).await;

    let sub_start = Instant::now();
    let mut giant = pacer.acquire_with_stagger(25_000, Duration::ZERO).await;
    giant.mark_accepted();
    assert_eq!(sub_start.elapsed(), Duration::from_millis(45_100));
    assert_eq!(pacer.rolling_tokens(), 25_000);
}
