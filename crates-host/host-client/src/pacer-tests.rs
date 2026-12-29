use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use reqwest::header::{HeaderMap, HeaderValue};
use runvil_context::estimate_wire_tokens;
use runvil_types::{InferenceMetrics, TokenUsage};
use tokio::time::{self, Instant};

use super::*;

fn header_map(entries: &[(&'static str, &str)]) -> HeaderMap {
    let mut map = HeaderMap::new();
    for &(name, value) in entries {
        map.insert(name, HeaderValue::from_str(value).expect("valid header"));
    }
    map
}

fn completion_with_usage(prompt_tokens: u32, cached_tokens: Option<u32>) -> InferenceResponse {
    let usage =
        TokenUsage::new(prompt_tokens, 12, prompt_tokens + 12).with_cached_tokens(cached_tokens);
    let metrics = InferenceMetrics::new().with_usage(Some(usage));
    InferenceResponse::text("m", "ok")
        .expect("valid completion")
        .with_metrics(metrics)
}

#[tokio::test(start_paused = true)]
async fn only_positive_prompt_usage_replaces_the_wire_reservation() {
    let estimate = estimate_wire_tokens(400);
    for (reply, expected) in [
        (InferenceResponse::text("m", "ok").unwrap(), estimate),
        (completion_with_usage(0, Some(0)), estimate),
        (completion_with_usage(50, None), 50),
        (completion_with_usage(50, Some(50)), 0),
        (completion_with_usage(50, Some(60)), 0),
    ] {
        let pacer = TokenRatePacer::new();
        pacer.acquire(estimate).await.reconcile_completion(&reply);
        assert_eq!(pacer.rolling_tokens(), expected);
    }
}

#[tokio::test(start_paused = true)]
async fn only_expired_quota_windows_are_idle() {
    let mut pacer = TokenRatePacer::new();
    assert!(pacer.is_idle());
    drop(pacer.acquire(100).await);
    assert!(pacer.is_idle(), "canceled before acceptance");

    pacer.acquire(100).await.reconcile_tokens(0);
    time::advance(Duration::from_secs(2)).await;
    assert!(!pacer.is_idle(), "a cached request still counts toward RPM");
    time::advance(WINDOW_DURATION).await;
    assert!(pacer.is_idle());

    for (remaining, reset) in [
        ("x-ratelimit-remaining-tokens", "x-ratelimit-reset-tokens"),
        (
            "anthropic-ratelimit-input-tokens-remaining",
            "anthropic-ratelimit-input-tokens-reset",
        ),
        (
            "x-ratelimit-remaining-requests",
            "x-ratelimit-reset-requests",
        ),
    ] {
        pacer.observe_headers(&header_map(&[(remaining, "0"), (reset, "65s")]));
        time::advance(WINDOW_DURATION).await;
        assert!(!pacer.is_idle());
        time::advance(Duration::from_secs(5)).await;
        assert!(pacer.is_idle());
    }

    pacer.observe_headers(&header_map(&[("x-ratelimit-limit-tokens", "10")]));
    pacer.acquire(100).await.mark_accepted();
    time::advance(WINDOW_DURATION).await;
    assert!(
        !pacer.is_idle(),
        "the next send slot is still in the future"
    );
    time::advance(Duration::from_secs(5)).await;
    assert!(pacer.is_idle());
}

#[tokio::test(start_paused = true)]
async fn openai_200_headers_proactively_pace_tokens_and_requests_and_cap_long_resets() {
    let pacer = TokenRatePacer::new();
    let wall = UNIX_EPOCH + Duration::from_secs(1_797_800_000);

    // Report 200 remaining tokens out of 10,000 resetting in 1.5s.
    pacer.observe_headers_at(
        &header_map(&[
            ("x-ratelimit-limit-tokens", "10000"),
            ("x-ratelimit-remaining-tokens", "200"),
            ("x-ratelimit-reset-tokens", "1500ms"),
        ]),
        Instant::now(),
        wall,
    );
    assert!(pacer.is_probed());
    assert_eq!(pacer.learned_tpm(), Some(10_000));

    // First call of 150 tokens fits immediately (200 >= 150), leaving 50 effective remaining.
    let t0 = Instant::now();
    let mut first = pacer.acquire(150).await;
    first.mark_accepted();
    assert_eq!(t0.elapsed(), Duration::ZERO);

    // Second call of 100 tokens exceeds effective remaining (50 < 100) and waits 1.5s until reset.
    let mut second = pacer.acquire(100).await;
    second.mark_accepted();
    assert_eq!(t0.elapsed(), Duration::from_millis(1_500));

    // Advance past tat so next test starts cleanly.
    time::advance(Duration::from_secs(2)).await;

    // Exhausted remaining-requests bucket paces until reset (2.4s > 1s min_gap).
    let t1 = Instant::now();
    pacer.observe_headers_at(
        &header_map(&[
            ("x-ratelimit-limit-requests", "60"),
            ("x-ratelimit-remaining-requests", "1"),
            ("x-ratelimit-reset-requests", "2400ms"),
        ]),
        t1,
        wall,
    );
    assert_eq!(pacer.learned_rpm(), Some(60));

    let mut req1 = pacer.acquire(10).await;
    req1.mark_accepted();
    assert_eq!(t1.elapsed(), Duration::ZERO);

    let mut req2 = pacer.acquire(10).await;
    req2.mark_accepted();
    assert_eq!(t1.elapsed(), Duration::from_millis(2_400));

    time::advance(Duration::from_secs(2)).await;

    // A multi-minute exhausted reset header ("6m12.5s") is capped at MAX_MODEL_RETRY_DELAY (65s)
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
    let mut capped = pacer.acquire(10).await;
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

    let mut permit = pacer.acquire(250).await;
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
    // AIMD scales effective_tpm by 0.8x (8,000) and steps adaptive_min_gap to 2s.
    assert_eq!(pacer.effective_tpm(), Some(8_000));
    assert_eq!(pacer.adaptive_min_gap(), Duration::from_secs(2));
    assert_eq!(pacer.active_cooldown(), Some(Duration::from_secs(2)));

    // Spawn 3 concurrent 4,000-token waiters:
    // - Waiter 1 launches when 2s cooldown ends (t = 2.0s), reserving tpm_gap = 60s * 4000 / 8000 = 30s.
    // - Waiter 2 launches smoothly at t = 32.0s (no burst!).
    // - Waiter 3 waits until Waiter 1's 4,000 tokens age past the 60.1s window (t = 62.1s).
    let mut handles = Vec::new();
    for _ in 0..3 {
        let p = Arc::clone(&pacer);
        handles.push(tokio::spawn(async move {
            let mut permit = p.acquire(4_000).await;
            permit.mark_accepted();
            t0.elapsed()
        }));
    }

    let mut finish_times = Vec::new();
    for handle in handles {
        finish_times.push(handle.await.expect("task joined"));
    }
    finish_times.sort();
    assert_eq!(finish_times[0], Duration::from_secs(2));
    assert_eq!(finish_times[1], Duration::from_secs(32));
    assert_eq!(
        finish_times[2],
        Duration::from_millis(2_000 + 60_100),
        "third 4,000-token caller waits for first entry to age past 60.1s window"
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
    let mut accepted = empirical_pacer.acquire(20_000).await;
    accepted.mark_accepted();
    let mut rejected = empirical_pacer.acquire(4_000).await;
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

    // Reserve an overestimated 8,000 tokens (tpm_gap = 48s).
    let mut permit1 = pacer.acquire(8_000).await;
    permit1.mark_accepted();
    assert_eq!(pacer.rolling_tokens(), 8_000);

    // A canceled future waiting in `acquire` must never leak phantom tokens.
    let timed_out = time::timeout(Duration::from_millis(50), pacer.acquire(5_000)).await;
    assert!(
        timed_out.is_err(),
        "5,000-token request must wait while 8,000/10,000 is held"
    );
    assert_eq!(pacer.rolling_tokens(), 8_000);

    // Spawn a waiter needing 5,000 tokens; reconciling permit1 to 2,500 prompt_tokens
    // with 2,400 cached (100 billed ITPM -> tpm_gap = 600ms, clamped to 1s min_gap)
    // rewinds `tat` from 48s to 1s and wakes the waiter without waiting 60s.
    let waiter_start = Instant::now();
    let pacer_clone = Arc::clone(&pacer);
    let waiter_task = tokio::spawn(async move {
        let mut p2 = pacer_clone.acquire(5_000).await;
        p2.mark_accepted();
        waiter_start.elapsed()
    });
    time::sleep(Duration::from_millis(25)).await;
    permit1.reconcile_completion(&completion_with_usage(2_500, Some(2_400)));

    let wake_elapsed = waiter_task.await.expect("waiter joined");
    // Total elapsed since t=0 is 1,000ms (min_gap floor); waiter started at t=50ms -> 950ms.
    assert_eq!(
        wake_elapsed,
        Duration::from_millis(950),
        "downward reconciliation rewinds tat to 1s min_gap floor instead of 48s/60s"
    );
    assert_eq!(pacer.rolling_tokens(), 5_100);

    // Advance past p2's tat (30s for 5,000 tokens at 10,000 TPM) and verify RAII drop rollback.
    time::advance(Duration::from_secs(31)).await;
    {
        let _in_flight = pacer.acquire(2_000).await;
        assert_eq!(pacer.rolling_tokens(), 7_100);
    }
    assert_eq!(
        pacer.rolling_tokens(),
        5_100,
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
    let mut giant_cold = pacer.acquire(25_000).await;
    giant_cold.release();
    assert_eq!(t0.elapsed(), Duration::ZERO);

    // Commit 1,500 tokens at t=0, advance 15s, then submit a 25,000-token request:
    // it must wait 45.1s (until t=60.1s when rolling_tokens == 0) and then proceed.
    let mut small = pacer.acquire(1_500).await;
    small.mark_accepted();
    time::advance(Duration::from_secs(15)).await;

    let sub_start = Instant::now();
    let mut giant = pacer.acquire(25_000).await;
    giant.mark_accepted();
    assert_eq!(sub_start.elapsed(), Duration::from_millis(45_100));
    assert_eq!(pacer.rolling_tokens(), 25_000);
}

#[tokio::test(start_paused = true)]
async fn cold_start_probe_gates_siblings_until_first_headers_and_steps_open_every_10s() {
    // 1. First-headers wake: Request #1 launches at t=0; siblings #2, #3, #4 wait until
    // Request #1 receives response headers at t=2.5s (before stream body finishes), then
    // launch smoothly at 2.5s, 3.5s, 4.5s.
    let pacer = Arc::new(TokenRatePacer::new());
    assert!(!pacer.is_probed());
    let t0 = Instant::now();

    let mut p1 = pacer.acquire(100).await;
    assert_eq!(t0.elapsed(), Duration::ZERO);
    assert!(!pacer.is_probed());

    let mut siblings = Vec::new();
    for _ in 0..3 {
        let p = Arc::clone(&pacer);
        siblings.push(tokio::spawn(async move {
            let mut permit = p.acquire(100).await;
            let launched_at = t0.elapsed();
            permit.mark_accepted();
            launched_at
        }));
    }

    // Advance 2.5s while Request #1 is waiting for first HTTP headers: siblings must NOT fire at 1s!
    time::sleep(Duration::from_millis(2_500)).await;
    for s in &siblings {
        assert!(
            !s.is_finished(),
            "siblings must stay gated until probe headers arrive"
        );
    }

    // Request #1 receives 200 OK headers at t=2.5s (while its SSE body is still streaming).
    p1.note_headers_received(&header_map(&[("x-ratelimit-limit-tokens", "60000")]));
    assert!(pacer.is_probed());

    let mut times = Vec::new();
    for s in siblings {
        times.push(s.await.expect("sibling joined"));
    }
    times.sort();
    assert_eq!(times[0], Duration::from_millis(2_500));
    assert_eq!(times[1], Duration::from_millis(3_500));
    assert_eq!(times[2], Duration::from_millis(4_500));
    drop(p1);

    // 2. 10s step-open timeout when Request #1 hangs without headers: admits 1 additional
    // waiting request every 10s (10s, 20s), then wakes remaining waiters when headers arrive.
    let stalled_pacer = Arc::new(TokenRatePacer::new());
    let ts = Instant::now();
    let _hung1 = stalled_pacer.acquire(50).await;
    assert_eq!(ts.elapsed(), Duration::ZERO);

    let (at2_tx, at2_rx) = tokio::sync::oneshot::channel();
    let p_step2 = Arc::clone(&stalled_pacer);
    let step2 = tokio::spawn(async move {
        let _hung2 = p_step2.acquire(50).await;
        let _ = at2_tx.send(ts.elapsed());
        std::future::pending::<()>().await;
    });
    let (at3_tx, at3_rx) = tokio::sync::oneshot::channel();
    let (hdr3_tx, hdr3_rx) = tokio::sync::oneshot::channel();
    let p_step3 = Arc::clone(&stalled_pacer);
    let step3 = tokio::spawn(async move {
        let mut live3 = p_step3.acquire(50).await;
        let _ = at3_tx.send(ts.elapsed());
        let () = hdr3_rx.await.expect("hdr3 trigger");
        live3.note_headers_received(&HeaderMap::new());
    });
    let p_step4 = Arc::clone(&stalled_pacer);
    let step4 = tokio::spawn(async move {
        let mut permit = p_step4.acquire(50).await;
        let at = ts.elapsed();
        permit.mark_accepted();
        at
    });

    let at2 = at2_rx.await.expect("step2 acquired");
    assert_eq!(
        at2,
        Duration::from_secs(10),
        "second probe steps open at 10s"
    );
    assert!(!step4.is_finished(), "fourth caller stays gated");

    let at3 = at3_rx.await.expect("step3 acquired");
    assert_eq!(
        at3,
        Duration::from_secs(20),
        "third probe steps open at 20s"
    );
    assert!(!step4.is_finished());

    // At t=21.2s, probe #3 receives HTTP headers -> opens gate for #4 immediately (21.2s >= 20s + 1s).
    time::sleep(Duration::from_millis(1_200)).await;
    hdr3_tx.send(()).expect("signal headers");
    step3.await.expect("step3 joined");
    let at4 = step4.await.expect("step4 joined");
    assert_eq!(at4, Duration::from_millis(21_200));
    step2.abort();

    // 3. Pre-header transport error on Request #1 rolls back probe slot and wakes #2 immediately.
    let err_pacer = Arc::new(TokenRatePacer::new());
    let te = Instant::now();
    let failed_probe = err_pacer.acquire(50).await;
    let p_next = Arc::clone(&err_pacer);
    let next_waiter = tokio::spawn(async move {
        let mut permit = p_next.acquire(50).await;
        let at = te.elapsed();
        permit.note_headers_received(&HeaderMap::new());
        at
    });
    time::sleep(Duration::from_millis(120)).await;
    drop(failed_probe);
    assert_eq!(
        next_waiter.await.expect("next joined"),
        Duration::from_millis(120),
        "transport failure before headers admits waiting sibling immediately without waiting 10s"
    );
}

#[tokio::test(start_paused = true)]
async fn gcra_aimd_debounces_burst_429_and_529_steps_up_gap_and_decays_on_active_10s_windows() {
    let pacer = Arc::new(TokenRatePacer::new());
    let wall = UNIX_EPOCH + Duration::from_secs(1_797_800_000);
    pacer.observe_headers_at(
        &header_map(&[("x-ratelimit-limit-tokens", "10000")]),
        Instant::now(),
        wall,
    );

    // 1. Default 1s GCRA spacing: 4 simultaneous callers launch at 0s, 1s, 2s, 3s.
    let t0 = Instant::now();
    let mut initial = Vec::new();
    for _ in 0..4 {
        let p = Arc::clone(&pacer);
        initial.push(tokio::spawn(async move {
            let mut permit = p.acquire(50).await;
            let at = t0.elapsed();
            permit.mark_accepted();
            at
        }));
    }
    let mut launch_times = Vec::new();
    for h in initial {
        launch_times.push(h.await.expect("joined"));
    }
    launch_times.sort();
    assert_eq!(
        launch_times,
        vec![
            Duration::ZERO,
            Duration::from_secs(1),
            Duration::from_secs(2),
            Duration::from_secs(3),
        ]
    );

    // 2. Burst of 4 back-to-back 429/529/503 responses within a 15s debounce window
    // steps adaptive_min_gap up ONLY ONCE (1s -> 2s) and scales effective_tpm once (10,000 -> 8,000).
    for (offset_ms, status) in [(0_u64, 429_u16), (200, 529), (500, 503), (4_000, 429)] {
        if offset_ms > 0 {
            time::advance(Duration::from_millis(offset_ms)).await;
        }
        pacer.note_rate_limit_at(
            status,
            Duration::from_secs(1),
            &HeaderMap::new(),
            b"",
            50,
            Instant::now(),
            wall,
        );
    }
    assert_eq!(pacer.adaptive_min_gap(), Duration::from_secs(2));
    assert_eq!(pacer.effective_tpm(), Some(8_000));

    // 3. Subsequent overloads spaced >= 15s apart step 2s -> 3s -> 4s -> 5s and cap at 5s.
    for (status, expected_gap_secs, expected_eff_tpm) in [
        (529_u16, 3_u64, 6_400_u64),
        (503, 4, 5_120),
        (429, 5, 4_096),
        (529, 5, 3_276),
    ] {
        time::advance(Duration::from_secs(16)).await;
        pacer.note_rate_limit_at(
            status,
            Duration::from_secs(1),
            &HeaderMap::new(),
            b"",
            50,
            Instant::now(),
            wall,
        );
        assert_eq!(
            pacer.adaptive_min_gap(),
            Duration::from_secs(expected_gap_secs)
        );
        assert_eq!(pacer.effective_tpm(), Some(expected_eff_tpm));
    }

    // 4. Idle 30s silence without active traffic does NOT decay adaptive_min_gap.
    time::advance(Duration::from_secs(30)).await;
    let mut after_idle = pacer.acquire(10).await;
    after_idle.mark_accepted();
    assert_eq!(
        pacer.adaptive_min_gap(),
        Duration::from_secs(5),
        "idle silence without prior post-cooldown traffic must not decay AIMD gap"
    );

    // 5. Clean 10s windows with active traffic smoothly decay adaptive_min_gap (* 0.9, floor 1.0s)
    // and recover effective_tpm (* 1.05 up to advertised 10,000).
    time::advance(Duration::from_secs(10)).await;
    let mut active_step1 = pacer.acquire(10).await;
    active_step1.mark_accepted();
    assert_eq!(pacer.adaptive_min_gap(), Duration::from_millis(4_500));
    assert_eq!(pacer.effective_tpm(), Some(3_439));

    for _ in 0..25 {
        time::advance(Duration::from_secs(10)).await;
        let mut step_permit = pacer.acquire(10).await;
        step_permit.mark_accepted();
    }
    assert_eq!(pacer.adaptive_min_gap(), Duration::from_secs(1));
    assert_eq!(pacer.effective_tpm(), Some(10_000));
}

#[tokio::test(start_paused = true)]
async fn gcra_proportional_cost_gap_spaces_short_windows_and_ignores_daily_rpd_and_openrouter_ms() {
    let wall = UNIX_EPOCH + Duration::from_secs(1_797_800_000);

    // 1. Proportional header_tok_gap: 2,000 remaining tokens resetting in 10s ->
    // 500-token call sets header_tok_gap = 10s * (500 / 2,000) = 2.5s.
    let tok_pacer = TokenRatePacer::new();
    let t0 = Instant::now();
    tok_pacer.observe_headers_at(
        &header_map(&[
            ("x-ratelimit-limit-tokens", "100000"),
            ("x-ratelimit-remaining-tokens", "2000"),
            ("x-ratelimit-reset-tokens", "10s"),
        ]),
        t0,
        wall,
    );
    let mut c1 = tok_pacer.acquire(500).await;
    c1.mark_accepted();
    assert_eq!(t0.elapsed(), Duration::ZERO);

    let mut c2 = tok_pacer.acquire(500).await;
    c2.mark_accepted();
    assert_eq!(t0.elapsed(), Duration::from_millis(2_500));

    // 2. Proportional header_req_gap on short horizon (<= 300s): 4 remaining requests
    // resetting in 12s -> header_req_gap = 12s / 4 = 3.0s.
    let req_pacer = TokenRatePacer::new();
    let t1 = Instant::now();
    req_pacer.observe_headers_at(
        &header_map(&[
            ("x-ratelimit-limit-requests", "60"),
            ("x-ratelimit-remaining-requests", "4"),
            ("x-ratelimit-reset-requests", "12s"),
        ]),
        t1,
        wall,
    );
    let mut r1 = req_pacer.acquire(10).await;
    r1.mark_accepted();
    let mut r2 = req_pacer.acquire(10).await;
    r2.mark_accepted();
    assert_eq!(t1.elapsed(), Duration::from_secs(3));

    // 3. Groq daily RPD headers (`reset ~ 24h > 300s`) are ignored for per-minute spacing,
    // keeping 1.0s min_gap instead of stalling 86,400s / 100.
    let groq_pacer = TokenRatePacer::new();
    let t2 = Instant::now();
    groq_pacer.observe_headers_at(
        &header_map(&[
            ("x-ratelimit-limit-requests", "14400"),
            ("x-ratelimit-remaining-requests", "10"),
            ("x-ratelimit-reset-requests", "23h59m50s"),
            ("x-ratelimit-limit-tokens", "60000"),
            ("x-ratelimit-remaining-tokens", "59000"),
            ("x-ratelimit-reset-tokens", "1s"),
        ]),
        t2,
        wall,
    );
    assert_eq!(groq_pacer.learned_rpm(), None);
    let mut g1 = groq_pacer.acquire(50).await;
    g1.mark_accepted();
    let mut g2 = groq_pacer.acquire(50).await;
    g2.mark_accepted();
    assert_eq!(
        t2.elapsed(),
        Duration::from_secs(1),
        "Groq 24h RPD reset (>300s) must not stall per-minute pacing"
    );

    // 4. OpenRouter unsuffixed `x-ratelimit-*` with epoch milliseconds (> 1_000_000_000_000)
    // vs epoch seconds (1_000_000_000 ..= 1_000_000_000_000).
    assert_eq!(
        parse_reset_duration("1797800006250", wall),
        Some(Duration::from_millis(6_250))
    );
    assert_eq!(
        parse_reset_duration("1797800006", wall),
        Some(Duration::from_secs(6))
    );
    assert_eq!(
        parse_reset_duration("1000000000000", wall),
        Some(Duration::from_secs(1_000_000_000_000 - 1_797_800_000)),
        "exact 1_000_000_000_000 boundary stays epoch seconds"
    );
    assert_eq!(
        parse_reset_duration("1000000000001", wall),
        Some(Duration::ZERO),
        "> 1_000_000_000_000 switches to epoch milliseconds (~year 2001 < wall)"
    );

    let or_pacer = TokenRatePacer::new();
    let t3 = Instant::now();
    or_pacer.observe_headers_at(
        &header_map(&[
            ("x-ratelimit-limit", "60"),
            ("x-ratelimit-remaining", "2"),
            ("x-ratelimit-reset", "1797800006000"),
        ]),
        t3,
        wall,
    );
    let mut o1 = or_pacer.acquire(10).await;
    o1.mark_accepted();
    let mut o2 = or_pacer.acquire(10).await;
    o2.mark_accepted();
    assert_eq!(t3.elapsed(), Duration::from_secs(3));
}

#[tokio::test(start_paused = true)]
async fn cached_tokens_itpm_exclusion_subtracts_cache_hits_and_rewinds_tat_with_min_gap_floor() {
    let pacer = Arc::new(TokenRatePacer::new());
    let wall = UNIX_EPOCH + Duration::from_secs(1_797_800_000);
    pacer.observe_headers_at(
        &header_map(&[("x-ratelimit-limit-tokens", "60000")]),
        Instant::now(),
        wall,
    );

    // Request #1 estimates 12,000 tokens -> tpm_gap = 60s * 12,000 / 60,000 = 12s (`tat = 12s`).
    let t0 = Instant::now();
    let mut p1 = pacer.acquire(12_000).await;
    p1.mark_accepted();

    let p_clone = Arc::clone(&pacer);
    let sibling = tokio::spawn(async move {
        let mut p2 = p_clone.acquire(1_000).await;
        let launched = t0.elapsed();
        p2.mark_accepted();
        launched
    });

    // At t=400ms, Request #1 completes with 12,000 prompt_tokens of which 11,700 were cached
    // (only 300 uncached ITPM tokens -> tpm_gap = 300ms, clamped to 1.0s min_gap floor).
    time::sleep(Duration::from_millis(400)).await;
    p1.reconcile_completion(&completion_with_usage(12_000, Some(11_700)));
    assert_eq!(pacer.rolling_tokens(), 300);

    let sibling_launched_at = sibling.await.expect("sibling joined");
    assert_eq!(
        sibling_launched_at,
        Duration::from_secs(1),
        "reconciled cache hit rewinds tat from 12s down to last_send + adaptive_min_gap (1s)"
    );
    assert_eq!(pacer.rolling_tokens(), 1_300);

    // 100% cache hit (`prompt_tokens == cached_tokens`) reconciles billed ITPM tokens to 0.
    time::advance(Duration::from_secs(2)).await;
    let mut p3 = pacer.acquire(5_000).await;
    p3.reconcile_completion(&completion_with_usage(5_000, Some(5_000)));
    assert_eq!(pacer.rolling_tokens(), 1_300);
}
