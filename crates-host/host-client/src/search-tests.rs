//! Unit and mock-server integration tests for [`WebSearchClient`],
//! [`WebSearchResource`], [`SearchRequest`], and [`RateLimit`].

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::Query;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Redirect};
use axum::routing::get;
use axum::{Json, Router};
use runvil_types::{ErrorCode, ErrorFact, SecretString};
use serde_json::json;
use tokio::time::Instant;

use super::*;
use crate::transport::tests::spawn_mock;

const SECRET_KEY: &str = "bsa-secret-key-99+/=";

fn secret(value: &str) -> SecretString {
    SecretString::new(value).expect("non-empty secret")
}

#[tokio::test]
async fn failed_http_setup_returns_transport_and_retry_preserves_the_proxy() {
    // Only the proxy can answer. Going directly to the origin gets a 404.
    let origin = spawn_mock(Router::new()).await;
    let proxy = spawn_mock(Router::new().route(
        "/web/search",
        get(|| async { Json(json!({"web":{"results":[]}})) }),
    ))
    .await;
    let builder = || reqwest::Client::builder().proxy(reqwest::Proxy::all(&proxy).unwrap());
    let invalid = builder().user_agent("invalid\nheader");
    let err = WebSearchClient::from_builder(invalid).expect_err("setup must fail immediately");
    assert_eq!(err.code, ErrorCode::Transport);

    let backend = WebSearchResource::brave(secret(SECRET_KEY))
        .with_base_url(&origin)
        .unwrap();
    let client = WebSearchClient::from_builder(builder()).expect("retry setup");
    let reply = client
        .search(&backend, &SearchRequest::new("retry"))
        .await
        .expect("retry uses the proxy");
    assert!(reply.results.is_empty());
}

#[test]
fn search_failures_preserve_the_redacted_message_and_group_timeouts_with_transport() {
    let message = "web_search: redacted detail";
    for (code, failure) in [
        (
            ErrorCode::ToolInvalidArguments,
            SearchFailure::InvalidArguments(message.into()),
        ),
        (
            ErrorCode::Transport,
            SearchFailure::Transport(message.into()),
        ),
        (ErrorCode::Timeout, SearchFailure::Transport(message.into())),
        (
            ErrorCode::ToolBackend,
            SearchFailure::Backend(message.into()),
        ),
        (
            ErrorCode::InvalidValue,
            SearchFailure::Other(message.into()),
        ),
    ] {
        let error = Error::new(code, message, "short prose");
        assert_eq!(SearchFailure::from(error), failure);
    }
}

#[test]
fn rate_limit_validates_positive_finite_inputs() {
    for bad in [0.0, -1.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        let err = RateLimit::per_second(bad).expect_err("invalid rps");
        assert_eq!(err.code, ErrorCode::InvalidValue, "{bad}");
    }
    let zero = RateLimit::every(Duration::ZERO).expect_err("zero interval");
    assert_eq!(zero.code, ErrorCode::InvalidValue);

    let two_rps = RateLimit::per_second(2.0).expect("2 rps");
    assert_eq!(two_rps.interval(), Duration::from_millis(500));
}

#[test]
fn web_search_resource_preserves_brave_settings_and_redacts_debug() {
    let brave_default_json = json!({
        WEB_SEARCH_RESOURCE: {
            "version": 1,
            "provider": "brave",
            "api_key": SECRET_KEY
        }
    })
    .to_string();
    let parsed_brave = WebSearchResource::from_resources_json(&brave_default_json).expect("brave");
    assert_eq!(json!(parsed_brave)["base_url"], DEFAULT_BRAVE_BASE_URL);
    assert_eq!(parsed_brave.rate_limit(), None);
    let debug_text = format!("{parsed_brave:?}");
    assert!(!debug_text.contains(SECRET_KEY));
    assert!(!debug_text.contains("brave.com"));

    let brave_built = WebSearchResource::brave(secret(SECRET_KEY))
        .with_max_rps(2.0)
        .expect("max_rps");
    let brave_value = serde_json::to_value(&brave_built).expect("serialize brave");
    assert_eq!(brave_value["version"], 1);
    assert_eq!(brave_value["provider"], "brave");
    assert_eq!(brave_value["base_url"], DEFAULT_BRAVE_BASE_URL);
    assert_eq!(brave_value["max_rps"], 2.0);

    let missing_err = WebSearchResource::from_resources_json("{}").expect_err("missing");
    assert_eq!(missing_err.code, ErrorCode::Transport);
    assert_eq!(
        missing_err.message,
        "web_search: the host offers no web search right now"
    );

    for bad_entry in [
        json!({"version":2,"provider":"brave","api_key":SECRET_KEY}),
        json!({"version":1,"provider":"brave"}),
        json!({"version":1,"provider":"brave","api_key":""}),
        json!({"version":1,"provider":"brave","api_key":SECRET_KEY,"max_rps":0.0}),
        json!({"version":1,"provider":"unknown","api_key":SECRET_KEY}),
        json!({"version":1,"api_key":SECRET_KEY}),
        json!({"version":1,"url":"http://private.test","api_key":SECRET_KEY}),
        json!({"version":1,"provider":"brave","url":"http://private.test","api_key":SECRET_KEY}),
    ] {
        let raw = json!({ WEB_SEARCH_RESOURCE: bad_entry }).to_string();
        let err = WebSearchResource::from_resources_json(&raw).expect_err("bad entry");
        assert_eq!(err.code, ErrorCode::ToolOther);
        assert!(!err.message.contains(SECRET_KEY));
        assert!(!err.prose.contains(SECRET_KEY));
    }
}

#[test]
fn web_search_resource_rejects_invalid_brave_bases() {
    for route in [
        "ftp://private.test/search",
        "relative/private.test",
        "https://user:private@private.test/search",
        "https://private.test/?token=private",
        "https://private.test/#private",
        " ",
    ] {
        let entry = json!({
            "version": 1, "provider": "brave", "base_url": route, "api_key": SECRET_KEY,
        });
        let raw = json!({ WEB_SEARCH_RESOURCE: entry }).to_string();
        let err = WebSearchResource::from_resources_json(&raw).expect_err("invalid route");
        assert_eq!(err.code, ErrorCode::ToolOther);
        let direct = serde_json::from_value::<WebSearchResource>(entry).unwrap_err();
        let shown = format!("{err} {err:?} {direct}");
        assert!(!shown.contains("private"));
        assert!(!shown.contains(SECRET_KEY));
    }
}

#[test]
fn web_search_resource_normalizes_supplied_routes_and_keeps_optional_fields() {
    let entry = json!({"version": 1, "provider": "brave", "base_url": " HTTPS://EXAMPLE.TEST:443/search/// ", "api_key": SECRET_KEY, "max_rps": 2.5});
    let parsed =
        WebSearchResource::from_resources_json(&json!({WEB_SEARCH_RESOURCE: entry}).to_string())
            .unwrap();
    let normalized = json!(parsed);
    assert_eq!(normalized["base_url"], "https://example.test/search");
    assert_eq!(normalized["max_rps"], 2.5);
    assert_eq!(normalized["api_key"], SECRET_KEY);
}

#[test]
fn search_request_validates_fields_and_omits_unset_options() {
    let req = SearchRequest::from_args(json!({
        "query": "rust async",
        "count": 5,
        "freshness": "pw",
        "country": "us",
        "search_lang": "en",
        "safesearch": "moderate",
        "include_domains": ["rust-lang.org"],
        "exclude_domains": []
    }))
    .expect("valid request");
    assert_eq!(
        serde_json::to_string(&req).expect("serialize"),
        r#"{"query":"rust async","count":5,"freshness":"pw","country":"us","search_lang":"en","safesearch":"moderate","include_domains":["rust-lang.org"]}"#
    );

    for bad in [
        json!({ "query": "   " }),
        json!({ "query": "x".repeat(401) }),
        json!({ "query": "ok", "count": 0 }),
        json!({ "query": "ok", "count": 21 }),
        json!({ "query": "ok", "max_snippets": 4 }),
        json!({ "query": "ok", "unknown": true }),
        json!({ "query": "ok", "include_domains": ["bad/path"] }),
        json!({ "query": "ok", "country": "USA" }),
        json!({ "query": "ok", "search_lang": "english" }),
        json!({ "query": "ok", "include_domains": ["localhost"] }),
        json!({ "query": "ok", "exclude_domains": ["-bad.example"] }),
    ] {
        let err = SearchRequest::from_args(bad.clone()).expect_err("must reject");
        assert_eq!(err.code, ErrorCode::ToolInvalidArguments, "{bad}");
    }
    let mut mutated = SearchRequest::new("ok");
    mutated.country = Some("USA".to_owned());
    let err = mutated.validate().expect_err("mutated country must fail");
    assert_eq!(err.code, ErrorCode::ToolInvalidArguments);
    assert_eq!(err.message, "web_search: country must be two ASCII letters");
}

#[tokio::test]
async fn freshness_round_trips_and_reaches_brave_with_the_same_token() {
    let (tx, mut seen) = tokio::sync::mpsc::unbounded_channel();
    let root = spawn_mock(Router::new().route(
        "/web/search",
        get(move |Query(params): Query<HashMap<String, String>>| {
            tx.send(params["freshness"].clone()).unwrap();
            async { Json(json!({"web":{"results":[]}})) }
        }),
    ))
    .await;
    let backend = WebSearchResource::brave(secret(SECRET_KEY))
        .with_base_url(&root)
        .unwrap();
    let client = WebSearchClient::try_new().unwrap().without_rate_limit();
    for (window, token) in [
        (SearchFreshness::PastDay, "pd"),
        (SearchFreshness::PastWeek, "pw"),
        (SearchFreshness::PastMonth, "pm"),
        (SearchFreshness::PastYear, "py"),
    ] {
        assert_eq!(window.as_str(), token);
        let args = json!({"query":"rust", "freshness":token});
        let request = SearchRequest::from_args(args.clone()).unwrap();
        assert_eq!(request.freshness, Some(window));
        assert_eq!(json!(request), args);
        client.search(&backend, &request).await.unwrap();
        assert_eq!(seen.try_recv().unwrap(), token);
    }
    assert!(seen.try_recv().is_err());
}

#[tokio::test]
async fn filtered_search_checks_clean_domain_matches_before_deduplication_and_limits() {
    let root = spawn_mock(Router::new().route(
        "/web/search",
        get(|| async {
            Json(json!({"web":{"results":[
                {"url":"https://outside.test/"},
                {"url":"https://skip.example.com/"},
                {"url":"https://example.com/guide.pdf#page=1", "title":"<b>PDF</b>"},
                {"url":"https://example.com/article?utm_source=feed", "title":"Draft"},
                {"url":"https://example.com/article#top", "title":"<b>Final</b>"}
            ]}}))
        }),
    ))
    .await;
    let backend = WebSearchResource::brave(secret(SECRET_KEY))
        .with_base_url(&root)
        .unwrap();
    let client = WebSearchClient::try_new().unwrap().without_rate_limit();
    let mut request = SearchRequest::new("guide");
    request.count = Some(1);
    request.include_domains = Some(vec!["example.com".into()]);
    request.exclude_domains = Some(vec!["skip.example.com".into()]);

    let mut seen = Vec::new();
    let filtered = client
        .search_filtered(&backend, &request, |hit| {
            seen.push((hit.title.clone(), hit.url.clone()));
            hit.title == "Final"
        })
        .await
        .unwrap();
    assert_eq!(
        seen,
        [
            ("PDF".into(), "https://example.com/guide.pdf".into()),
            ("Draft".into(), "https://example.com/article".into()),
            ("Final".into(), "https://example.com/article".into())
        ]
    );
    assert_eq!(filtered.results.len(), 1);
    assert_eq!(filtered.results[0].title, "Final");

    let ordinary = client.search(&backend, &request).await.unwrap();
    assert_eq!(ordinary.results.len(), 1);
    assert_eq!(ordinary.results[0].url, "https://example.com/guide.pdf");
}

#[tokio::test]
async fn invalid_mutated_search_fails_before_send_and_leaves_pacing_untouched() {
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_cb = Arc::clone(&hits);
    let app = Router::new().route(
        "/res/v1/web/search",
        get(move || {
            let hits_cb = Arc::clone(&hits_cb);
            async move {
                hits_cb.fetch_add(1, Ordering::SeqCst);
                Json(json!({"web":{"results":[]}}))
            }
        }),
    );
    let base = spawn_mock(app).await;
    let backend = WebSearchResource::brave(secret(SECRET_KEY))
        .with_base_url(&format!("{base}/res/v1"))
        .expect("brave backend");
    let client = WebSearchClient::try_new()
        .expect("client")
        .with_rate_limit(RateLimit::every(Duration::from_secs(5)).expect("rate limit"));

    let mut mutated = SearchRequest::new("ok");
    mutated.country = Some("USA".to_owned());
    let err = client
        .search(&backend, &mutated)
        .await
        .expect_err("mutated invalid request must fail before send");
    assert_eq!(err.code, ErrorCode::ToolInvalidArguments);
    assert_eq!(err.message, "web_search: country must be two ASCII letters");
    assert_eq!(hits.load(Ordering::SeqCst), 0);

    let start = Instant::now();
    client
        .search(&backend, &SearchRequest::new("valid"))
        .await
        .expect("valid request must not wait behind rejected request");
    assert!(start.elapsed() < Duration::from_secs(1));
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn direct_brave_mode_cleans_filters_deduplicates_redacts_and_isolates_redirects() {
    let seen = Arc::new(Mutex::new(Vec::<(String, HashMap<String, String>)>::new()));
    let seen_cb = Arc::clone(&seen);
    let app = Router::new().route(
        "/res/v1/web/search",
        get(
            move |headers: HeaderMap, Query(params): Query<HashMap<String, String>>| {
                let seen = Arc::clone(&seen_cb);
                async move {
                    let token = headers
                        .get("x-subscription-token")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or_default()
                        .to_owned();
                    seen.lock().expect("lock").push((token, params.clone()));
                    if params.get("q").map(String::as_str) == Some("leak_error") {
                        return (
                            StatusCode::UNAUTHORIZED,
                            Json(json!({
                                "error": {
                                    "message": format!(
                                        "Invalid token {SECRET_KEY} and encoded bsa-secret-key-99%2B%2F%3D"
                                    )
                                }
                            })),
                        )
                            .into_response();
                    }
                    Json(json!({
                        "web": {
                            "results": [
                                {
                                    "title": "<b>Rust</b> &amp; <em>Safety</em> &#x1F980;",
                                    "url": "https://www.rust-lang.org/learn?utm_source=brave&keep=1&fbclid=abc#top",
                                    "description": "Fast &mdash; reliable   language.",
                                    "age": "2 days ago",
                                    "extra_snippets": ["<em>Zero</em>-cost abstractions."]
                                },
                                {
                                    "title": "Rust Docs 2",
                                    "url": "https://www.rust-lang.org/tools?gclid=xyz",
                                    "description": "Second hit from www.rust-lang.org.",
                                    "profile": { "name": "<b>Official Rust</b>" }
                                },
                                {
                                    "title": "Rust Docs 3 (exceeds max_per_host = 2)",
                                    "url": "https://www.rust-lang.org/community",
                                    "description": "Third hit on same host."
                                },
                                {
                                    "title": "Excluded Subdomain",
                                    "url": "https://old.excluded.example.com/page",
                                    "description": "Should be filtered out."
                                },
                                {
                                    "title": "Unlisted Domain",
                                    "url": "https://other.org/page",
                                    "description": "Outside include_domains."
                                },
                                {
                                    "title": "Subdomain Included",
                                    "url": "https://blog.rust-lang.org/post?mc_cid=1&mc_eid=2",
                                    "description": "Included via parent domain."
                                }
                            ]
                        }
                    }))
                    .into_response()
                }
            },
        ),
    );
    let base = spawn_mock(app).await;
    let backend = WebSearchResource::brave(secret(SECRET_KEY))
        .with_base_url(&format!("{base}/res/v1"))
        .expect("base_url");
    let client = WebSearchClient::try_new()
        .expect("client")
        .without_rate_limit();

    let mut req = SearchRequest::new("  rust programming  ");
    req.count = Some(4);
    req.freshness = Some(SearchFreshness::PastMonth);
    req.safesearch = Some(SafeSearch::Strict);
    req.country = Some("US".to_owned());
    req.search_lang = Some("en".to_owned());
    req.include_domains = Some(vec![
        "rust-lang.org".to_owned(),
        "excluded.example.com".to_owned(),
    ]);
    req.exclude_domains = Some(vec!["excluded.example.com".to_owned()]);

    let results = client.search(&backend, &req).await.expect("brave search");
    assert_eq!(results.query, "rust programming");
    assert_eq!(results.results.len(), 3);
    assert_eq!(results.results[0].title, "Rust & Safety \u{1F980}");
    assert_eq!(
        results.results[0].url,
        "https://www.rust-lang.org/learn?keep=1"
    );
    assert_eq!(
        results.results[0].description,
        "Fast \u{2014} reliable language."
    );
    assert_eq!(results.results[0].age.as_deref(), Some("2 days ago"));
    assert_eq!(results.results[0].site_name, None);
    assert_eq!(
        results.results[0].extra_snippets,
        vec!["Zero-cost abstractions.".to_owned()]
    );
    assert_eq!(
        results.results[1].site_name.as_deref(),
        Some("Official Rust")
    );
    assert_eq!(results.results[1].url, "https://www.rust-lang.org/tools");
    assert_eq!(results.results[2].url, "https://blog.rust-lang.org/post");

    {
        let recorded = seen.lock().expect("lock");
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].0, SECRET_KEY);
        assert_eq!(
            recorded[0].1.get("count").map(String::as_str),
            Some("12"),
            "count=4 overfetches 3x = 12"
        );
        assert_eq!(
            recorded[0].1.get("extra_snippets").map(String::as_str),
            Some("true")
        );
        assert_eq!(
            recorded[0].1.get("freshness").map(String::as_str),
            Some("pm")
        );
        assert_eq!(
            recorded[0].1.get("safesearch").map(String::as_str),
            Some("strict")
        );
    }

    // Error redaction: API key never leaks in literal or percent-encoded form.
    let auth_err = client
        .search(&backend, &SearchRequest::new("leak_error"))
        .await
        .expect_err("401 must fail");
    assert_eq!(auth_err.code, ErrorCode::ToolBackend);
    assert!(!auth_err.message.contains(SECRET_KEY));
    assert!(!auth_err.message.contains("bsa-secret-key-99"));
    assert!(!auth_err.prose.contains(SECRET_KEY));
    assert!(auth_err.message.contains("<redacted>"));

    // Off-origin redirect never forwards `X-Subscription-Token`.
    let target_token = Arc::new(Mutex::new(Option::<String>::None));
    let target_token_cb = Arc::clone(&target_token);
    let target_app = Router::new().route(
        "/landed",
        get(move |headers: HeaderMap| {
            let captured = Arc::clone(&target_token_cb);
            async move {
                *captured.lock().expect("lock") = headers
                    .get("x-subscription-token")
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned);
                Json(json!({ "web": { "results": [] } }))
            }
        }),
    );
    let target_base = spawn_mock(target_app).await;
    let redirect_to = format!("{target_base}/landed");
    let redirector = Router::new().route(
        "/res/v1/web/search",
        get(move || {
            let to = redirect_to.clone();
            async move { Redirect::temporary(&to) }
        }),
    );
    let redirect_base = spawn_mock(redirector).await;
    let redirect_backend = WebSearchResource::brave(secret(SECRET_KEY))
        .with_base_url(&format!("{redirect_base}/res/v1"))
        .expect("redirect backend");
    *target_token.lock().expect("lock") = Some("stale".to_owned());
    let empty = client
        .search(&redirect_backend, &SearchRequest::new("redirected"))
        .await
        .expect("redirect search");
    assert!(empty.results.is_empty());
    assert_eq!(
        *target_token.lock().expect("lock"),
        None,
        "X-Subscription-Token must never cross origins on redirect"
    );

    // Brave-specific argument checks return ToolInvalidArguments.
    let mut bad_country = SearchRequest::new("rust");
    bad_country.country = Some("USA".to_owned());
    let err = client
        .search(&backend, &bad_country)
        .await
        .expect_err("3-letter country");
    assert_eq!(err.code, ErrorCode::ToolInvalidArguments);
}

#[tokio::test(start_paused = true)]
async fn same_origin_redirects_use_the_brave_keys_next_send() {
    let (tx, mut seen) = tokio::sync::mpsc::unbounded_channel();
    let root = spawn_mock(Router::new().fallback(
        move |uri: axum::http::Uri, headers: HeaderMap| {
            assert!(
                headers
                    .get("x-subscription-token")
                    .is_some_and(|key| key == SECRET_KEY)
            );
            tx.send(Instant::now()).unwrap();
            async move {
                if uri.path() == "/web/search" {
                    Redirect::temporary("/landed").into_response()
                } else {
                    Json(json!({"web":{"results":[]}})).into_response()
                }
            }
        },
    ))
    .await;
    let backend = WebSearchResource::brave(secret(SECRET_KEY))
        .with_base_url(&root)
        .unwrap();
    WebSearchClient::try_new()
        .unwrap()
        .search(&backend, &SearchRequest::new("q"))
        .await
        .unwrap();
    let first = seen.try_recv().unwrap();
    let second = seen.try_recv().unwrap();
    assert!((1000..1050).contains(&second.duration_since(first).as_millis()));
    assert!(seen.try_recv().is_err());
}

#[tokio::test(start_paused = true)]
async fn rate_limiter_paces_concurrent_brave_calls() {
    let start = Instant::now();
    let brave_arrivals = Arc::new(Mutex::new(Vec::<u128>::new()));
    let brave_arrivals_cb = Arc::clone(&brave_arrivals);
    let brave_app = Router::new().route(
        "/res/v1/web/search",
        get(move || {
            let arrivals = Arc::clone(&brave_arrivals_cb);
            async move {
                arrivals
                    .lock()
                    .expect("lock")
                    .push(start.elapsed().as_millis());
                Json(json!({ "web": { "results": [] } }))
            }
        }),
    );
    let brave_base = spawn_mock(brave_app).await;
    let brave_backend = WebSearchResource::brave(secret(SECRET_KEY))
        .with_base_url(&format!("{brave_base}/res/v1"))
        .expect("brave backend");

    // 1. Default Direct Brave pacing: 4 concurrent calls on cloned handles space at 0s, 1s, 2s, 3s.
    let default_client = WebSearchClient::try_new().expect("client");
    let mut handles = Vec::new();
    for i in 0..4 {
        let c = default_client.clone();
        let b = brave_backend.clone();
        handles.push(tokio::spawn(async move {
            c.search(&b, &SearchRequest::new(format!("q{i}")))
                .await
                .expect("search")
        }));
    }
    for h in handles {
        h.await.expect("join");
    }
    let slots = brave_arrivals.lock().expect("lock").clone();
    assert_eq!(slots.len(), 4);
    assert!(slots[0] < 50, "slot 0 fires immediately: {slots:?}");
    assert!(
        (950..1100).contains(&slots[1]),
        "slot 1 at ~1000ms: {slots:?}"
    );
    assert!(
        (1950..2100).contains(&slots[2]),
        "slot 2 at ~2000ms: {slots:?}"
    );
    assert!(
        (2950..3100).contains(&slots[3]),
        "slot 3 at ~3000ms: {slots:?}"
    );

    // 2. Custom RateLimit::per_second(4.0) spaces slots by 250ms.
    brave_arrivals.lock().expect("lock").clear();
    let custom_start = Instant::now();
    let fast_client = WebSearchClient::try_new()
        .expect("client")
        .with_rate_limit(RateLimit::per_second(4.0).expect("4 rps"));
    let mut fast_handles = Vec::new();
    for i in 0..3 {
        let c = fast_client.clone();
        let b = brave_backend.clone();
        fast_handles.push(tokio::spawn(async move {
            c.search(&b, &SearchRequest::new(format!("f{i}")))
                .await
                .expect("search")
        }));
    }
    for h in fast_handles {
        h.await.expect("join");
    }
    let custom_elapsed = custom_start.elapsed().as_millis();
    assert!(
        (480..600).contains(&custom_elapsed),
        "3 calls at 4 rps complete around 500ms: {custom_elapsed}ms"
    );

    // 3. `without_rate_limit()` runs all concurrent Brave calls without delay.
    let unpaced_start = Instant::now();
    let unpaced_client = WebSearchClient::try_new()
        .expect("client")
        .without_rate_limit();
    let mut unpaced_handles = Vec::new();
    for i in 0..4 {
        let c = unpaced_client.clone();
        let b = brave_backend.clone();
        unpaced_handles.push(tokio::spawn(async move {
            c.search(&b, &SearchRequest::new(format!("u{i}")))
                .await
                .expect("search")
        }));
    }
    for h in unpaced_handles {
        h.await.expect("join");
    }
    assert!(
        unpaced_start.elapsed() < Duration::from_millis(100),
        "without_rate_limit must not sleep"
    );
}

#[tokio::test(start_paused = true)]
async fn terminal_brave_cooldown_follows_the_key_across_urls_rates_and_rotation() {
    let (tx, mut seen) = tokio::sync::mpsc::unbounded_channel();
    let app = Router::new().route(
        "/{path}/web/search",
        get(move |headers: HeaderMap| {
            let key = headers["x-subscription-token"].to_str().unwrap().to_owned();
            tx.send((key.clone(), Instant::now())).unwrap();
            async move {
                if key == SECRET_KEY {
                    (
                        StatusCode::TOO_MANY_REQUESTS,
                        [("retry-after", "35")],
                        format!("rejected {key} at /private-path/web/search"),
                    )
                        .into_response()
                } else {
                    Json(json!({"web":{"results":[]}})).into_response()
                }
            }
        }),
    );
    let root = spawn_mock(app).await;
    let resource = |key, path: &str, rps| {
        WebSearchResource::brave(secret(key))
            .with_base_url(&format!("{root}/{path}"))
            .unwrap()
            .with_max_rps(rps)
            .unwrap()
    };
    let client = WebSearchClient::try_new().unwrap();
    let query = SearchRequest::new("q");
    let first = resource(SECRET_KEY, "private-path", 1.0);
    let error = client.search(&first, &query).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::ToolBackend);
    let (original, start) = seen.try_recv().unwrap();
    assert_eq!(original, SECRET_KEY);
    let other = resource("rotated", "private-path", 1.0);
    client.clone().search(&other, &query).await.unwrap();
    let (rotated, second) = seen.try_recv().unwrap();
    assert_eq!(rotated, "rotated");
    assert!(second.duration_since(start) < Duration::from_millis(100));
    let back = resource(SECRET_KEY, "different", 50.0);
    client.clone().search(&back, &query).await.unwrap_err();
    let (_, last) = seen.try_recv().unwrap();
    assert!((35_000..35_100).contains(&last.duration_since(start).as_millis()));
    assert!(seen.try_recv().is_err());
    let diagnostic = format!("{client:?} {first:?} {error:?}");
    assert!(!diagnostic.contains(SECRET_KEY) && !diagnostic.contains("private-path"));
}

#[tokio::test(start_paused = true)]
async fn cancelled_waits_and_invalid_queries_do_not_charge_a_future_slot() {
    let (tx, mut seen) = tokio::sync::mpsc::unbounded_channel();
    let root = spawn_mock(Router::new().route(
        "/web/search",
        get(move || {
            tx.send(Instant::now()).unwrap();
            async { Json(json!({"web":{"results":[]}})) }
        }),
    ))
    .await;
    let backend = WebSearchResource::brave(secret(SECRET_KEY))
        .with_base_url(&root)
        .unwrap();
    let client = WebSearchClient::try_new().unwrap();
    let query = SearchRequest::new("ordinary");
    client.search(&backend, &query).await.unwrap();
    let start = seen.try_recv().unwrap();
    let invalid = SearchRequest::new("");
    assert_eq!(
        client.search(&backend, &invalid).await.unwrap_err().code,
        ErrorCode::ToolInvalidArguments
    );
    let fast = backend.clone().with_max_rps(5.0).unwrap();
    let abandoned = client.search(&fast, &query);
    assert!(
        tokio::time::timeout(Duration::from_millis(100), abandoned)
            .await
            .is_err()
    );
    client.clone().search(&fast, &query).await.unwrap();
    let second = seen.try_recv().unwrap();
    assert!((1000..1050).contains(&second.duration_since(start).as_millis()));
    client.search(&fast, &query).await.unwrap();
    assert!((200..250).contains(&seen.try_recv().unwrap().duration_since(second).as_millis()));
    assert!(seen.try_recv().is_err());
}

#[tokio::test(start_paused = true)]
async fn retries_compete_with_new_searches_and_last_rejection_protects_the_next_call() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let calls = Arc::new(AtomicUsize::new(0));
    let (tx, mut seen) = tokio::sync::mpsc::unbounded_channel();
    let root = spawn_mock(Router::new().route(
        "/web/search",
        get(move |Query(params): Query<HashMap<String, String>>| {
            tx.send(Instant::now()).unwrap();
            let reject = params["q"] == "rejected";
            let attempt = calls.fetch_add(usize::from(reject), Ordering::SeqCst);
            async move {
                if reject {
                    let hint = if attempt == 2 { "5" } else { "0.1" };
                    (
                        StatusCode::TOO_MANY_REQUESTS,
                        [("retry-after", hint)],
                        "busy",
                    )
                        .into_response()
                } else {
                    Json(json!({"web":{"results":[]}})).into_response()
                }
            }
        }),
    ))
    .await;
    let backend = WebSearchResource::brave(secret(SECRET_KEY))
        .with_base_url(&root)
        .unwrap();
    let client = WebSearchClient::try_new().unwrap();
    let rejected = SearchRequest::new("rejected");
    let other = SearchRequest::new("other");
    let (failure, success) =
        tokio::join!(biased; client.search(&backend, &rejected), client.search(&backend, &other));
    assert_eq!(failure.unwrap_err().code, ErrorCode::ToolBackend);
    success.unwrap();
    client.search(&backend, &other).await.unwrap();
    let times: Vec<_> = std::iter::from_fn(|| seen.try_recv().ok()).collect();
    assert_eq!(times.len(), 5);
    assert!(
        times
            .windows(2)
            .all(|pair| pair[1].duration_since(pair[0]) >= Duration::from_secs(1))
    );
    assert!(
        times
            .windows(2)
            .any(|pair| pair[1].duration_since(pair[0]) >= Duration::from_secs(5))
    );
}

#[tokio::test(start_paused = true)]
async fn cancelling_a_retry_preserves_only_the_active_cooldown() {
    let (tx, mut seen) = tokio::sync::mpsc::unbounded_channel();
    let root = spawn_mock(Router::new().route(
        "/web/search",
        get(move |Query(params): Query<HashMap<String, String>>| {
            tx.send(Instant::now()).unwrap();
            async move {
                if params["q"] == "busy" {
                    (
                        StatusCode::TOO_MANY_REQUESTS,
                        [("retry-after", "4")],
                        "busy",
                    )
                        .into_response()
                } else {
                    Json(json!({"web":{"results":[]}})).into_response()
                }
            }
        }),
    ))
    .await;
    let backend = WebSearchResource::brave(secret(SECRET_KEY))
        .with_base_url(&root)
        .unwrap();
    let client = WebSearchClient::try_new().unwrap();
    let call = SearchRequest::new("busy");
    assert!(
        tokio::time::timeout(Duration::from_secs(1), client.search(&backend, &call))
            .await
            .is_err()
    );
    let start = seen.try_recv().unwrap();
    let other = SearchRequest::new("ok");
    client.search(&backend, &other).await.unwrap();
    let elapsed = seen.try_recv().unwrap().duration_since(start);
    assert!((4000..4350).contains(&elapsed.as_millis()));
    assert!(seen.try_recv().is_err());
    tokio::time::advance(Duration::from_secs(2)).await;
    let rotated = WebSearchResource::brave(secret("rotated"))
        .with_base_url(&root)
        .unwrap();
    client.search(&rotated, &other).await.unwrap();
    assert_eq!(client.deadlines.lock().unwrap().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn unreadable_brave_body_keeps_the_header_deadline() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let root = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (mut connection, _) = listener.accept().await.unwrap();
        let mut request = [0; 4096];
        assert!(connection.read(&mut request).await.unwrap() > 0);
        connection
            .write_all(b"HTTP/1.1 503 Busy\r\nRetry-After: 35\r\nContent-Length: 100\r\n\r\n")
            .await
            .unwrap();
        std::future::pending::<()>().await;
    });
    let backend = WebSearchResource::brave(secret(SECRET_KEY))
        .with_base_url(&root)
        .unwrap();
    let client = WebSearchClient::try_new().unwrap();
    let query = SearchRequest::new("q");
    let start = Instant::now();
    assert_eq!(
        client.search(&backend, &query).await.unwrap_err().code,
        ErrorCode::Timeout
    );
    server.abort();
    assert!((30_000..30_100).contains(&start.elapsed().as_millis()));
    let next = spawn_mock(Router::new().route(
        "/web/search",
        get(|| async { Json(json!({"web":{"results":[]}})) }),
    ))
    .await;
    client
        .search(&backend.with_base_url(&next).unwrap(), &query)
        .await
        .unwrap();
    assert!((35_000..35_100).contains(&start.elapsed().as_millis()));
}

#[tokio::test(start_paused = true)]
async fn brave_429_retries_pushes_next_slot_for_concurrent_arms_and_skips_monthly_exhaustion() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let start = Instant::now();
    let arrivals = Arc::new(Mutex::new(Vec::<(usize, u128)>::new()));
    let arrivals_cb = Arc::clone(&arrivals);
    let counter = Arc::new(AtomicUsize::new(0));
    let counter_cb = Arc::clone(&counter);

    let app = Router::new().route(
        "/res/v1/web/search",
        get(move |Query(params): Query<HashMap<String, String>>| {
            let arrivals = Arc::clone(&arrivals_cb);
            let counter = Arc::clone(&counter_cb);
            async move {
                let n = counter.fetch_add(1, Ordering::SeqCst) + 1;
                arrivals
                    .lock()
                    .expect("lock")
                    .push((n, start.elapsed().as_millis()));
                if params.get("q").map(String::as_str) == Some("monthly_empty") {
                    return (
                        StatusCode::TOO_MANY_REQUESTS,
                        [
                            ("x-ratelimit-remaining", "0, 0"),
                            ("x-ratelimit-reset", "1, 2419200"),
                        ],
                        "rate limit exceeded",
                    )
                        .into_response();
                }
                if n == 1 {
                    return (
                        StatusCode::TOO_MANY_REQUESTS,
                        [(axum::http::header::RETRY_AFTER, "4")],
                        "rate limit exceeded",
                    )
                        .into_response();
                }
                Json(json!({ "web": { "results": [] } })).into_response()
            }
        }),
    );
    let base = spawn_mock(app).await;
    let backend = WebSearchResource::brave(secret(SECRET_KEY))
        .with_base_url(&format!("{base}/res/v1"))
        .expect("brave backend");
    let client = WebSearchClient::try_new().expect("client");

    // All three arms, including the retry, must respect the 4s cooldown.
    let mut handles = Vec::new();
    for i in 0..3 {
        let c = client.clone();
        let b = backend.clone();
        handles.push(tokio::spawn(async move {
            c.search(&b, &SearchRequest::new(format!("arm-{i}")))
                .await
                .expect("fanout arm succeeds after cooldown")
        }));
    }
    for h in handles {
        h.await.expect("join");
    }

    let recorded = arrivals.lock().expect("lock").clone();
    assert_eq!(
        recorded.len(),
        4,
        "1 initial 429 + 3 successful hits: {recorded:?}"
    );
    assert!(recorded[0].1 < 50, "initial attempt at ~0ms: {recorded:?}");
    assert!(
        (4080..4350).contains(&recorded[1].1),
        "the first eligible send follows Retry-After plus padding: {recorded:?}"
    );
    assert!(
        recorded[2].1 >= recorded[1].1 + 950,
        "second arm held behind cooldown + 1s slot: {recorded:?}"
    );
    assert!(
        recorded[3].1 >= recorded[2].1 + 950,
        "third arm spaced 1s after second: {recorded:?}"
    );

    // Monthly quota exhaustion (`X-RateLimit-Remaining: 0, 0`) fails immediately with 0 retries.
    let before_monthly = counter.load(Ordering::SeqCst);
    let monthly_start = Instant::now();
    let monthly_client = WebSearchClient::try_new().expect("fresh client");
    let err = monthly_client
        .search(&backend, &SearchRequest::new("monthly_empty"))
        .await
        .expect_err("monthly 0 must fail immediately");
    assert_eq!(err.code, ErrorCode::ToolBackend);
    assert_eq!(
        err.facts.get(&ErrorFact::Reason).and_then(Value::as_str),
        Some("quota_exhausted")
    );
    assert_eq!(counter.load(Ordering::SeqCst) - before_monthly, 1);
    assert!(monthly_start.elapsed() < Duration::from_millis(100));
}

#[tokio::test(start_paused = true)]
async fn brave_429_distinguishes_quota_exhausted_from_rate_limited_on_final_errors() {
    let app = Router::new().route(
        "/res/v1/web/search",
        get(|Query(params): Query<HashMap<String, String>>| async move {
            match params.get("q").map(String::as_str) {
                Some("quota-header") => (
                    StatusCode::TOO_MANY_REQUESTS,
                    [("x-ratelimit-remaining", "0, 0")],
                    "limit hit",
                )
                    .into_response(),
                Some("rate-header") => (
                    StatusCode::TOO_MANY_REQUESTS,
                    [
                        ("x-ratelimit-remaining", "0, 100"),
                        ("x-should-retry", "false"),
                    ],
                    "limit hit",
                )
                    .into_response(),
                Some("quota-body") => (
                    StatusCode::TOO_MANY_REQUESTS,
                    [("x-should-retry", "false")],
                    "quota exceeded for billing period",
                )
                    .into_response(),
                Some("terminal-rate") => (
                    StatusCode::TOO_MANY_REQUESTS,
                    [(axum::http::header::RETRY_AFTER, "1")],
                    "try again soon",
                )
                    .into_response(),
                other => panic!("unexpected query {other:?}"),
            }
        }),
    );
    let base = spawn_mock(app).await;
    let backend = WebSearchResource::brave(secret(SECRET_KEY))
        .with_base_url(&format!("{base}/res/v1"))
        .expect("brave backend");
    let client = WebSearchClient::try_new()
        .expect("client")
        .without_rate_limit();

    for (query, expected) in [
        ("quota-header", "quota_exhausted"),
        ("rate-header", "rate_limited"),
        ("quota-body", "quota_exhausted"),
        ("terminal-rate", "rate_limited"),
    ] {
        let err = client
            .search(&backend, &SearchRequest::new(query))
            .await
            .expect_err(query);
        assert_eq!(err.code, ErrorCode::ToolBackend, "query={query}");
        assert_eq!(
            err.facts.get(&ErrorFact::Reason).and_then(Value::as_str),
            Some(expected),
            "query={query}"
        );
        assert!(matches!(
            SearchFailure::from(err),
            SearchFailure::Backend(_)
        ));
    }
}

#[tokio::test]
async fn brave_caps_snippets_to_3x600_strips_trackers_deduplicates_urls_and_groups_www_hosts() {
    let long_snippet = format!("{} tail", "s".repeat(750));
    let app = Router::new().route(
        "/res/v1/web/search",
        get(move || {
            let long_snippet = long_snippet.clone();
            async move {
                Json(json!({
                    "web": {
                        "results": [
                            {
                                "title": "First canonical hit",
                                "url": "https://example.com/p#a",
                                "description": "d".repeat(2500),
                                "extra_snippets": [
                                    long_snippet,
                                    "second snippet",
                                    "third snippet",
                                    "fourth dropped",
                                    "fifth dropped"
                                ]
                            },
                            {
                                "title": "Duplicate URL via trackers, port, and fragment",
                                "url": "https://EXAMPLE.com:443/p?srsltid=1&MSCLKID=2&igshid=3&UTM_Medium=cpc#b",
                                "description": "Duplicate of first; must not take second host slot."
                            },
                            {
                                "title": "Second host slot via www.",
                                "url": "http://www.example.com:80/other?keep=yes&igsh=x&yclid=y&gbraid=z&wbraid=w#sec",
                                "description": "Shares 2-result diversity cap with example.com."
                            },
                            {
                                "title": "Third host hit dropped by www. grouping",
                                "url": "https://example.com/third?twclid=1&ttclid=2&li_fat_id=3",
                                "description": "Exceeds MAX_PER_HOST = 2 across example.com + www.example.com."
                            },
                            {
                                "title": "Root normalization and HubSpot/Marketo trackers",
                                "url": "https://other.example.org?_hsenc=a&_hsmi=b&mkt_tok=c#frag",
                                "description": "Different host."
                            }
                        ]
                    }
                }))
            }
        }),
    );
    let base = spawn_mock(app).await;
    let backend = WebSearchResource::brave(secret(SECRET_KEY))
        .with_base_url(&format!("{base}/res/v1"))
        .expect("brave backend");
    let client = WebSearchClient::try_new()
        .expect("client")
        .without_rate_limit();

    let results = client
        .search(&backend, &SearchRequest::new("canonicalization"))
        .await
        .expect("brave search");

    assert_eq!(results.results.len(), 3);

    // Hit 0: rank #1 keeps at most 2 extra snippets, each <= 480 chars,
    // description <= 512 chars, and #fragment stripped.
    assert_eq!(results.results[0].url, "https://example.com/p");
    assert_eq!(results.results[0].description.chars().count(), 512);
    assert!(results.results[0].description.ends_with("..."));
    assert_eq!(results.results[0].extra_snippets.len(), 2);
    assert_eq!(
        results.results[0].extra_snippets[0].chars().count(),
        480,
        "extra_snippets[0] capped at 480 chars"
    );
    assert!(results.results[0].extra_snippets[0].ends_with("..."));
    assert_eq!(results.results[0].extra_snippets[1], "second snippet");

    // Hit 1: duplicate was dropped without consuming slot 2; www.example.com took slot 2; third hit on example.com dropped.
    assert_eq!(
        results.results[1].url,
        "http://www.example.com/other?keep=yes"
    );
    assert_eq!(results.results[1].site_name, None);

    // Hit 2: root path normalized to `/` and empty `?` omitted.
    assert_eq!(results.results[2].url, "https://other.example.org/");
}

#[test]
fn clean_web_url_and_canonicalize_web_url_strip_trackers_ports_and_fragments() {
    let mut parsed = url::Url::parse(
        "https://Docs.Example.com:443/guide?UTM_Source=nl&a=1&SrSlTiD=99&fbclid=f&gclid=g&mc_cid=c&mc_eid=e#intro",
    )
    .expect("valid url");
    crate::clean_web_url(&mut parsed);
    assert_eq!(parsed.as_str(), "https://docs.example.com/guide?a=1");

    assert_eq!(
        crate::canonicalize_web_url("http://example.com:80?msclkid=1&_hsenc=2#top").as_deref(),
        Some("http://example.com/")
    );
    assert_eq!(
        crate::canonicalize_web_url("https://example.com:8443/path?a=1&&utm_term=x").as_deref(),
        Some("https://example.com:8443/path?a=1")
    );
    assert_eq!(crate::canonicalize_web_url("ftp://example.com/file"), None);
    assert_eq!(crate::canonicalize_web_url("not a url"), None);
}

#[tokio::test]
async fn brave_distinguishes_valid_empty_results_from_malformed_containers() {
    let app = Router::new().route(
        "/res/v1/web/search",
        get(|Query(q): Query<HashMap<String, String>>| async move {
            let body = match q.get("q").map(String::as_str) {
                Some("empty-root") => "{}".to_owned(),
                Some("empty-web") => r#"{"web":{}}"#.to_owned(),
                Some("empty-array") => r#"{"web":{"results":[]}}"#.to_owned(),
                Some("root-null") => "null".to_owned(),
                Some("root-array") => "[]".to_owned(),
                Some("web-null") => r#"{"web":null}"#.to_owned(),
                Some("web-str") => r#"{"web":"bad"}"#.to_owned(),
                Some("web-array") => r#"{"web":[]}"#.to_owned(),
                Some("results-null") => r#"{"web":{"results":null}}"#.to_owned(),
                Some("results-str") => r#"{"web":{"results":"bad"}}"#.to_owned(),
                Some("results-obj") => r#"{"web":{"results":{}}}"#.to_owned(),
                Some("mixed") => r#"{"web":{"results":[123,{"title":"no-url"},{"url":"https://example.com/ok","title":"Good"}]}}"#.to_owned(),
                other => panic!("unexpected query {other:?}"),
            };
            ([("content-type", "application/json")], body)
        }),
    );
    let base = spawn_mock(app).await;
    let backend = WebSearchResource::brave(secret(SECRET_KEY))
        .with_base_url(&format!("{base}/res/v1"))
        .expect("brave backend");
    let client = WebSearchClient::try_new()
        .expect("client")
        .without_rate_limit();

    for query in ["empty-root", "empty-web", "empty-array"] {
        let res = client
            .search(&backend, &SearchRequest::new(query))
            .await
            .expect(query);
        assert!(res.results.is_empty(), "query={query}");
    }
    for query in [
        "root-null",
        "root-array",
        "web-null",
        "web-str",
        "web-array",
        "results-null",
        "results-str",
        "results-obj",
    ] {
        let err = client
            .search(&backend, &SearchRequest::new(query))
            .await
            .expect_err(query);
        assert_eq!(err.code, ErrorCode::ToolBackend, "query={query}");
        assert_eq!(
            err.message, "web_search: malformed search response",
            "query={query}"
        );
    }
    let mixed = client
        .search(&backend, &SearchRequest::new("mixed"))
        .await
        .expect("mixed");
    assert_eq!(mixed.results.len(), 1);
    assert_eq!(mixed.results[0].url, "https://example.com/ok");
    assert_eq!(mixed.results[0].title, "Good");
}

#[tokio::test]
async fn brave_dedups_trims_by_rank_strips_footnotes_and_honors_max_snippets() {
    let seen_params = Arc::new(Mutex::new(Vec::<HashMap<String, String>>::new()));
    let seen_cb = Arc::clone(&seen_params);
    let overlap =
        "Consolidated annual revenue increased significantly across every operating region";
    let extended_overlap = format!("{overlap} during the fourth fiscal quarter.");
    let desc_superset = "This much longer description covers the full finding in detail with supporting figures and dates.";
    let desc_subset = "longer description covers the full finding in detail";
    let app = Router::new().route(
        "/res/v1/web/search",
        get(move |Query(params): Query<HashMap<String, String>>| {
            let seen_cb = Arc::clone(&seen_cb);
            let extended_overlap = extended_overlap.clone();
            async move {
                seen_cb.lock().expect("lock").push(params);
                let mut rows = vec![
                    json!({
                        "title": "Revenue Report [1] - Reuters",
                        "url": "https://a.example/1",
                        "description": format!("{overlap}..."),
                        "profile": { "name": "Reuters" },
                        "extra_snippets": [
                            extended_overlap,
                            "Unique [42][3] detail [PDF] [sic] [12345] on guidance.",
                            "Third extra snippet dropped by rank #1 cap."
                        ]
                    }),
                    json!({
                        "title": "SEC Filing 10-K",
                        "url": "https://b.example/2",
                        "description": desc_superset,
                        "profile": { "name": "U.S. SEC" },
                        "extra_snippets": [
                            desc_subset,
                            "Short duplicate note",
                            "Short duplicate note longer superset is kept instead of the shorter note."
                        ]
                    }),
                    json!({
                        "title": "Third Hit",
                        "url": "https://c.example/3",
                        "description": "Hit three keeps description.",
                        "extra_snippets": ["Alpha one", "Beta two", "Gamma three"]
                    }),
                    json!({
                        "title": "Fourth Hit",
                        "url": "https://d.example/4",
                        "description": "Hit four description.",
                        "extra_snippets": ["S1", "S2", "S3"]
                    }),
                    json!({
                        "title": "Fifth Hit",
                        "url": "https://e.example/5",
                        "description": "Hit five description.",
                        "extra_snippets": ["S1", "S2"]
                    }),
                    json!({
                        "title": "Sixth Hit",
                        "url": "https://f.example/6",
                        "description": "Hit six description.",
                        "extra_snippets": ["S1", "S2"]
                    }),
                    json!({
                        "title": "Seventh Hit",
                        "url": "https://g.example/7",
                        "description": format!("{overlap}."),
                        "extra_snippets": [extended_overlap, "S2", "S3"]
                    }),
                ];
                // Make sure rank #1 also tests Unicode ellipsis trimming on description.
                rows[0]["description"] = json!(format!("{overlap}\u{2026}"));
                // Ensure hit 1 has shorter snippet replaced by longer superset.
                rows[1]["extra_snippets"] = json!([
                    desc_subset,
                    "This is a distinct note about the company balance sheet.",
                    "This is a distinct note about the company balance sheet and cash flow."
                ]);
                Json(json!({ "web": { "results": rows } }))
            }
        }),
    );
    let base = spawn_mock(app).await;
    let backend = WebSearchResource::brave(secret(SECRET_KEY))
        .with_base_url(&format!("{base}/res/v1"))
        .expect("brave backend");
    let client = WebSearchClient::try_new()
        .expect("client")
        .without_rate_limit();

    // Default rank-tiered behavior.
    let results = client
        .search(&backend, &SearchRequest::new("earnings"))
        .await
        .expect("search");
    assert_eq!(results.results.len(), 7);

    // Hit 0: description matching snippet (with Unicode ellipsis) is cleared to "";
    // serialized JSON still contains `"description":""`; `[42][3]` stripped while
    // `[PDF]`, `[sic]`, `[12345]`, and title `[1]` remain; redundant `site_name` omitted.
    assert_eq!(results.results[0].description, "");
    let serialized = serde_json::to_value(&results.results[0]).expect("serialize");
    assert_eq!(serialized.get("description"), Some(&json!("")));
    assert_eq!(results.results[0].title, "Revenue Report [1] - Reuters");
    assert_eq!(results.results[0].site_name, None);
    assert_eq!(results.results[0].extra_snippets.len(), 2);
    assert_eq!(
        results.results[0].extra_snippets[1],
        "Unique detail [PDF] [sic] [12345] on guidance."
    );

    // Hit 1: snippet contained in longer description is dropped; longer superset
    // replaces shorter earlier snippet; non-redundant `site_name` is preserved.
    assert_eq!(results.results[1].description, desc_superset);
    assert_eq!(results.results[1].site_name.as_deref(), Some("U.S. SEC"));
    assert_eq!(
        results.results[1].extra_snippets,
        vec!["This is a distinct note about the company balance sheet and cash flow.".to_owned()]
    );

    // Rank tiers: #1..#3 cap 2, #4..#6 cap 1, #7 cap 0 (description preserved!).
    assert_eq!(results.results[2].extra_snippets.len(), 2);
    assert_eq!(results.results[3].extra_snippets.len(), 1);
    assert_eq!(results.results[4].extra_snippets.len(), 1);
    assert_eq!(results.results[5].extra_snippets.len(), 1);
    assert!(results.results[6].extra_snippets.is_empty());
    assert_eq!(results.results[6].description, format!("{overlap}."));

    // max_snippets = 0 omits `extra_snippets=true` on the wire and clears snippets.
    let mut zero = SearchRequest::new("earnings");
    zero.max_snippets = Some(0);
    let zero_res = client.search(&backend, &zero).await.expect("zero search");
    assert!(
        zero_res
            .results
            .iter()
            .all(|hit| hit.extra_snippets.is_empty() && !hit.description.is_empty())
    );

    // max_snippets = 3 overrides the rank #7 cap and keeps up to 3 snippets.
    let mut three = SearchRequest::new("earnings");
    three.max_snippets = Some(3);
    let three_res = client.search(&backend, &three).await.expect("three search");
    assert_eq!(three_res.results[2].extra_snippets.len(), 3);
    assert_eq!(three_res.results[6].extra_snippets.len(), 3);
    assert_eq!(three_res.results[6].description, "");

    let params = seen_params.lock().expect("lock");
    assert_eq!(
        params[0].get("extra_snippets").map(String::as_str),
        Some("true")
    );
    assert!(!params[1].contains_key("extra_snippets"));
    assert_eq!(
        params[2].get("extra_snippets").map(String::as_str),
        Some("true")
    );
}

#[test]
fn truncate_clean_prefers_sentence_and_word_boundaries_with_valid_utf8() {
    // Sentence cut >= 65% of budget (limit 40 -> budget 37 -> floor 24).
    let sentence = "One two three four five six. Seven eight nine ten eleven twelve";
    let cut_sentence = brave::truncate_clean(sentence, 40);
    assert_eq!(cut_sentence, "One two three four five six....");

    // Word cut >= 70% of budget with trailing comma stripped.
    let words = "alpha beta gamma delta epsilon, zeta eta theta iota";
    let cut_words = brave::truncate_clean(words, 36);
    assert_eq!(cut_words, "alpha beta gamma delta epsilon...");

    // Multi-byte UTF-8 hard cut stays valid and respects char limit.
    let utf8 = "é".repeat(50);
    let cut_utf8 = brave::truncate_clean(&utf8, 10);
    assert_eq!(cut_utf8.chars().count(), 10);
    assert_eq!(cut_utf8, format!("{}...", "é".repeat(7)));
}

#[test]
fn site_name_omits_host_dns_label_and_title_suffix_matches() {
    assert!(brave::is_redundant_site_name(
        "reuters.com",
        "reuters.com",
        "News"
    ));
    assert!(brave::is_redundant_site_name(
        "Reuters",
        "reuters.com",
        "News"
    ));
    assert!(brave::is_redundant_site_name(
        "Acme News",
        "example.org",
        "Report | Acme News"
    ));
    assert!(brave::is_redundant_site_name(
        "Acme News",
        "example.org",
        "Report - acme news"
    ));
    assert!(brave::is_redundant_site_name(
        "Acme News",
        "example.org",
        "Report : Acme News"
    ));
    assert!(!brave::is_redundant_site_name(
        "U.S. SEC",
        "sec.gov",
        "10-K Filing"
    ));
}

#[test]
fn provide_web_search_reads_live_settings_rejects_duplicates_and_redacts_keys() {
    use std::cell::Cell;
    use std::sync::atomic::{AtomicU32, Ordering};

    const KEY: &str = "brave-key-7f3a";
    const SHOWN: &str = r#"HostResources { names: ["runvil/web-search"] }"#;

    let key = |text: &str| runvil_types::SecretString::new(text).expect("non-empty test key");

    let asked = Cell::new(0_u32);
    let current = || {
        asked.set(asked.get() + 1);
        let api_root = format!("http://127.0.0.1:{}/v1", 52_000 + asked.get());
        (asked.get() != 3).then(|| {
            WebSearchResource::brave(key(&format!("synthetic-{}", asked.get())))
                .with_base_url(&api_root)
                .unwrap()
        })
    };
    assert_eq!(asked.get(), 0);
    assert_eq!(
        super::web_search_entry(&current).unwrap()["base_url"],
        serde_json::json!("http://127.0.0.1:52001/v1")
    );
    assert_eq!(
        super::web_search_entry(&current).unwrap()["base_url"],
        serde_json::json!("http://127.0.0.1:52002/v1")
    );
    assert_eq!(super::web_search_entry(&current), None);
    assert_eq!(
        super::web_search_entry(&current).unwrap()["base_url"],
        serde_json::json!("http://127.0.0.1:52004/v1")
    );
    assert_eq!(asked.get(), 4);

    let reads = std::sync::Arc::new(AtomicU32::new(0));
    let counted = {
        let reads = std::sync::Arc::clone(&reads);
        move || {
            reads.fetch_add(1, Ordering::SeqCst);
            Some(WebSearchResource::brave(key(KEY)))
        }
    };
    let mut resources = super::HostResources::new();
    super::provide_web_search(&mut resources, counted.clone()).expect("first offer succeeds");

    let shown = format!("{resources:?}");
    assert_eq!(shown, SHOWN);
    assert!(!shown.contains(KEY));
    assert_eq!(reads.load(Ordering::SeqCst), 0);

    let duplicate = super::provide_web_search(&mut resources, counted).expect_err("duplicate");
    assert_eq!(duplicate.code, ErrorCode::InvalidValue);
    assert_eq!(
        duplicate.facts.get(&ErrorFact::Reason),
        Some(&Value::from("duplicate_name"))
    );
    assert_eq!(
        duplicate.facts.get(&ErrorFact::Name),
        Some(&Value::from(super::WEB_SEARCH_RESOURCE))
    );
    assert!(!format!("{duplicate:?}").contains(KEY));
    assert_eq!(reads.load(Ordering::SeqCst), 0);
}

#[cfg(feature = "schema")]
#[test]
fn search_wire_json_schemas_generate_cleanly() {
    let req = serde_json::to_value(schemars::schema_for!(SearchRequest)).expect("request schema");
    assert_eq!(req["title"], "SearchRequest");
    assert_eq!(req["additionalProperties"], false);

    let res = serde_json::to_value(schemars::schema_for!(SearchResults)).expect("results schema");
    assert_eq!(res["title"], "SearchResults");
}
