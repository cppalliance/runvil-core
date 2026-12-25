//! Unit and mock-server integration tests for [`WebSearchClient`],
//! [`WebSearchResource`], [`SearchRequest`], and [`RateLimit`].

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::Query;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Redirect};
use axum::routing::{get, post};
use axum::{Json, Router};
use runvil_types::ErrorCode;
use serde_json::{Value, json};
use tokio::time::Instant;

use super::*;
use crate::gateway::{GatewayEndpoint, SecretString};
use crate::transport::tests::spawn_mock;

const SECRET_KEY: &str = "bsa-secret-key-99+/=";

fn secret(value: &str) -> SecretString {
    SecretString::new(value).expect("non-empty secret")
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
fn web_search_resource_preserves_v1_gateway_json_supports_brave_and_redacts_debug() {
    let endpoint = GatewayEndpoint::new("http://127.0.0.1:52814/v1").expect("endpoint");
    let gw = WebSearchResource::gateway(&endpoint, Some(secret("...")));
    assert!(gw.is_gateway());
    assert!(!gw.is_brave());
    let serialized = json!({ WEB_SEARCH_RESOURCE: gw }).to_string();
    assert_eq!(
        serialized,
        r#"{"runvil/web-search":{"api_key":"...","url":"http://127.0.0.1:52814/v1/tools/web_search","version":1}}"#
    );

    let parsed_gw = WebSearchResource::from_resources_json(&serialized).expect("reads gateway");
    assert!(parsed_gw.is_gateway());
    assert_eq!(
        format!("{parsed_gw:?}"),
        "WebSearchResource { version: 1, .. }"
    );

    let keyless_json = json!({
        WEB_SEARCH_RESOURCE: {
            "version": 1,
            "url": "http://127.0.0.1:52814/v1/tools/web_search",
            "region": "us"
        }
    })
    .to_string();
    let parsed_keyless = WebSearchResource::read(&keyless_json).expect("reads keyless");
    assert!(parsed_keyless.is_gateway());

    let brave_default_json = json!({
        WEB_SEARCH_RESOURCE: {
            "version": 1,
            "provider": "brave",
            "api_key": SECRET_KEY
        }
    })
    .to_string();
    let parsed_brave = WebSearchResource::from_resources_json(&brave_default_json).expect("brave");
    assert!(parsed_brave.is_brave());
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
        json!({ "version": 2, "url": "http://127.0.0.1:9/v1/tools/web_search", "api_key": SECRET_KEY }),
        json!({ "version": 1, "provider": "brave" }),
        json!({ "version": 1, "provider": "unknown", "api_key": SECRET_KEY }),
        json!({ "version": 1, "url": "http://127.0.0.1:9", "max_rps": 0.0 }),
    ] {
        let raw = json!({ WEB_SEARCH_RESOURCE: bad_entry }).to_string();
        let err = WebSearchResource::from_resources_json(&raw).expect_err("bad entry");
        assert_eq!(err.code, ErrorCode::ToolOther);
        assert!(!err.message.contains(SECRET_KEY));
        assert!(!err.prose.contains(SECRET_KEY));
    }
}

#[test]
fn web_search_resource_rejects_invalid_gateway_urls() {
    reject_invalid_routes("gateway", "url");
}

#[test]
fn web_search_resource_rejects_invalid_brave_bases() {
    reject_invalid_routes("brave", "base_url");
}

fn reject_invalid_routes(provider: &str, field: &str) {
    for route in [
        "ftp://private.test/search",
        "relative/private.test",
        "https://user:private@private.test/search",
        "https://private.test/?token=private",
        "https://private.test/#private",
        " ",
    ] {
        let entry = json!({
            "version": 1, "provider": provider, (field): route, "api_key": SECRET_KEY,
        });
        let raw = json!({ WEB_SEARCH_RESOURCE: entry }).to_string();
        let err = WebSearchResource::read(&raw).expect_err("invalid route");
        assert_eq!(err.code, ErrorCode::ToolOther);
        let direct = serde_json::from_value::<WebSearchResource>(entry).unwrap_err();
        let shown = format!("{err} {err:?} {direct}");
        assert!(!shown.contains("private"));
        assert!(!shown.contains(SECRET_KEY));
    }
}

#[test]
fn web_search_resource_normalizes_supplied_routes_and_keeps_optional_fields() {
    for (field, entry) in [
        (
            "url",
            json!({"version": 1, "url": " HTTPS://EXAMPLE.TEST:443/search/// ", "region": "us"}),
        ),
        (
            "base_url",
            json!({"version": 1, "provider": "brave", "base_url": " HTTPS://EXAMPLE.TEST:443/search/// ", "api_key": SECRET_KEY}),
        ),
    ] {
        let mut entry = entry;
        entry["max_rps"] = json!(2.5);
        let parsed =
            WebSearchResource::read(&json!({WEB_SEARCH_RESOURCE: entry}).to_string()).unwrap();
        let normalized = json!(parsed);
        assert_eq!(normalized[field], "https://example.test/search");
        assert_eq!(normalized["max_rps"], 2.5);
        assert_eq!(normalized.get("api_key").is_some(), field == "base_url");
    }
}

#[test]
fn search_request_validates_fields_and_matches_gateway_wire_shape() {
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
        json!({ "query": "ok", "unknown": true }),
        json!({ "query": "ok", "include_domains": ["bad/path"] }),
    ] {
        let err = SearchRequest::from_args(bad.clone()).expect_err("must reject");
        assert_eq!(err.code, ErrorCode::ToolInvalidArguments, "{bad}");
    }
}

#[tokio::test]
async fn gateway_mode_handles_keyed_keyless_sanitized_errors_size_cap_and_blank_urls() {
    let seen_auth = Arc::new(Mutex::new(Vec::<Option<String>>::new()));
    let seen_auth_cb = Arc::clone(&seen_auth);
    let app = Router::new().route(
        "/v1/tools/web_search",
        post(move |headers: HeaderMap, Json(body): Json<Value>| {
            let seen = Arc::clone(&seen_auth_cb);
            async move {
                let auth = headers
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned);
                seen.lock().expect("lock").push(auth);
                let q = body["query"].as_str().unwrap_or_default();
                match q {
                    "fail502" => (
                        StatusCode::BAD_GATEWAY,
                        format!("bad gateway\nforged line with {SECRET_KEY}"),
                    )
                        .into_response(),
                    "oversized" => (StatusCode::OK, "x".repeat(256 * 1024 + 64)).into_response(),
                    "blank_url" => Json(json!({
                        "query": "blank_url",
                        "results": [{ "title": "Bad", "url": "   ", "description": "no url" }]
                    }))
                    .into_response(),
                    _ => Json(json!({
                        "query": q,
                        "results": [{
                            "title": "Rust",
                            "url": "https://www.rust-lang.org/",
                            "description": "Systems programming.",
                            "site_name": "rust-lang.org",
                            "extra_snippets": ["Fast."]
                        }]
                    }))
                    .into_response(),
                }
            }
        }),
    );
    let base = spawn_mock(app).await;
    let endpoint = GatewayEndpoint::new(&format!("{base}/v1")).expect("endpoint");
    let client = WebSearchClient::try_new().expect("client");

    // Keyed Gateway search.
    let keyed = WebSearchResource::gateway(&endpoint, Some(secret(SECRET_KEY)));
    let res = client
        .search(&keyed, &SearchRequest::new("rust"))
        .await
        .expect("keyed search");
    assert_eq!(
        serde_json::to_string(&res).expect("compact json"),
        r#"{"query":"rust","results":[{"title":"Rust","url":"https://www.rust-lang.org/","description":"Systems programming.","site_name":"rust-lang.org","extra_snippets":["Fast."]}]}"#
    );

    // Keyless loopback Gateway search sends no Authorization header.
    let keyless = WebSearchResource::gateway(&endpoint, None);
    client
        .search(&keyless, &SearchRequest::new("rust"))
        .await
        .expect("keyless search");
    assert_eq!(
        *seen_auth.lock().expect("lock"),
        vec![Some(format!("Bearer {SECRET_KEY}")), None]
    );

    // 502 escapes control characters, redacts key, and keeps server text out of prose.
    let err = client
        .search(&keyed, &SearchRequest::new("fail502"))
        .await
        .expect_err("502 must fail");
    assert_eq!(err.code, ErrorCode::ToolBackend);
    assert_eq!(err.prose, "web_search: backend returned 502");
    assert!(err.message.contains("\\nforged line"));
    assert!(!err.message.contains('\n'));
    assert!(!err.message.contains(SECRET_KEY));
    assert!(!err.prose.contains(SECRET_KEY));

    // >256 KiB response body cap.
    let cap_err = client
        .search(&keyless, &SearchRequest::new("oversized"))
        .await
        .expect_err("oversized body must fail");
    assert_eq!(cap_err.code, ErrorCode::ToolBackend);
    assert!(cap_err.message.contains("exceeded"));

    // Blank URL rejection.
    let blank_err = client
        .search(&keyless, &SearchRequest::new("blank_url"))
        .await
        .expect_err("blank url must fail");
    assert_eq!(blank_err.code, ErrorCode::ToolBackend);
    assert_eq!(
        blank_err.message,
        "web_search: malformed search response: result 0 has an empty url"
    );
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
    req.freshness = Some(SearchFreshness::Pm);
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
    assert_eq!(
        results.results[0].site_name.as_deref(),
        Some("rust-lang.org")
    );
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
    for candidate in [
        client.clone(),
        WebSearchClient::new().without_rate_limit(),
        WebSearchClient::new_fallback().without_rate_limit(),
    ] {
        *target_token.lock().expect("lock") = Some("stale".to_owned());
        let empty = candidate
            .search(&redirect_backend, &SearchRequest::new("redirected"))
            .await
            .expect("redirect search");
        assert!(empty.results.is_empty());
        assert_eq!(
            *target_token.lock().expect("lock"),
            None,
            "X-Subscription-Token must never cross origins on redirect"
        );
    }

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
async fn rate_limiter_paces_concurrent_brave_calls_and_leaves_gateway_unpaced() {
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

    // 4. Default Gateway mode has zero client-side rate-limit delay.
    let gw_app = Router::new().route(
        "/v1/tools/web_search",
        post(|| async { Json(json!({ "query": "g", "results": [] })) }),
    );
    let gw_base = spawn_mock(gw_app).await;
    let gw_endpoint = GatewayEndpoint::new(&format!("{gw_base}/v1")).expect("gw endpoint");
    let gw_backend = WebSearchResource::gateway(&gw_endpoint, None);
    let gw_start = Instant::now();
    let gw_client = WebSearchClient::try_new().expect("client");
    let mut gw_handles = Vec::new();
    for _ in 0..4 {
        let c = gw_client.clone();
        let b = gw_backend.clone();
        gw_handles.push(tokio::spawn(async move {
            c.search(&b, &SearchRequest::new("g")).await.expect("gw")
        }));
    }
    for h in gw_handles {
        h.await.expect("join");
    }
    assert!(
        gw_start.elapsed() < Duration::from_millis(100),
        "Gateway mode defaults to zero client-side pacing"
    );
}

#[tokio::test(start_paused = true)]
async fn terminal_brave_cooldown_follows_the_key_across_urls_rates_and_rotation() {
    let (tx, mut seen) = tokio::sync::mpsc::unbounded_channel();
    let app = Router::new()
        .route(
            "/gateway",
            post(|| async { Json(json!({"query":"q","results":[]})) }),
        )
        .route(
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
    let gateway = WebSearchResource::gateway_url(&format!("{root}/gateway"), None).unwrap();
    client.search(&gateway, &query).await.unwrap();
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
    assert_eq!(counter.load(Ordering::SeqCst) - before_monthly, 1);
    assert!(monthly_start.elapsed() < Duration::from_millis(100));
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

    // Hit 0: 3 extra snippets max, each <= 600 chars, description <= 2048 chars, #fragment stripped.
    assert_eq!(results.results[0].url, "https://example.com/p");
    assert_eq!(results.results[0].description.chars().count(), 2048);
    assert_eq!(results.results[0].extra_snippets.len(), 3);
    assert_eq!(
        results.results[0].extra_snippets[0].chars().count(),
        600,
        "extra_snippets[0] capped at 600 chars"
    );
    assert_eq!(results.results[0].extra_snippets[1], "second snippet");
    assert_eq!(results.results[0].extra_snippets[2], "third snippet");

    // Hit 1: duplicate was dropped without consuming slot 2; www.example.com took slot 2; third hit on example.com dropped.
    assert_eq!(
        results.results[1].url,
        "http://www.example.com/other?keep=yes"
    );
    assert_eq!(results.results[1].site_name.as_deref(), Some("example.com"));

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
