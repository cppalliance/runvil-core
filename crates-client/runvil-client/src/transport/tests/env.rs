//! The bearer on the wire, and the credential and endpoint guards.

use runvil_types::{ErrorCode, ErrorFact, Message, Role};
use serde_json::Value;

use super::*;

/// Spawns a gateway that records the `Authorization` header of each
/// completion request (as `Some(value)` or `None`) and answers a minimal
/// stop-finished stream, returning its `/v1` base and the capture slot.
async fn spawn_auth_capturing_gateway() -> (
    String,
    std::sync::Arc<std::sync::Mutex<Option<Option<String>>>>,
) {
    use std::sync::{Arc, Mutex};

    use axum::Router;
    use axum::http::HeaderMap;
    use axum::routing::post;

    let captured: Arc<Mutex<Option<Option<String>>>> = Arc::new(Mutex::new(None));
    let slot = Arc::clone(&captured);
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |headers: HeaderMap| {
            let slot = Arc::clone(&slot);
            async move {
                let auth = headers
                    .get(axum::http::header::AUTHORIZATION)
                    .and_then(|value| value.to_str().ok())
                    .map(str::to_owned);
                *slot.lock().expect("capture lock") = Some(auth);
                (
                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    ok_stream(),
                )
            }
        }),
    );
    (serve(app).await, captured)
}

#[tokio::test]
async fn keyless_client_sends_no_authorization_header() {
    // The gateway's loopback trust admits only a request with NO
    // Authorization header at all - a presented-but-wrong bearer is still
    // 401 - so a keyless client must omit the header, not send an empty one.
    let (base, captured) = spawn_auth_capturing_gateway().await;
    let client = GatewayClient::keyless(GatewayEndpoint::new(&base).expect("valid endpoint"));
    client
        .complete(
            &[Message::text(Role::User, "hi")],
            None,
            &openai_options(),
            |_| {},
        )
        .await
        .expect("the keyless completion succeeds");
    let seen = captured
        .lock()
        .expect("capture lock")
        .clone()
        .expect("the gateway saw the request");
    assert_eq!(
        seen, None,
        "a keyless client must send no Authorization header, got {seen:?}"
    );
}

#[tokio::test]
async fn keyed_client_still_sends_the_bearer_header() {
    let (base, captured) = spawn_auth_capturing_gateway().await;
    let client = keyed_client(&base);
    client
        .complete(
            &[Message::text(Role::User, "hi")],
            None,
            &openai_options(),
            |_| {},
        )
        .await
        .expect("the keyed completion succeeds");
    let seen = captured
        .lock()
        .expect("capture lock")
        .clone()
        .expect("the gateway saw the request");
    assert_eq!(seen.as_deref(), Some("Bearer tok"));
}

#[test]
fn keyless_client_debug_is_indistinguishable_from_a_keyed_one() {
    // No presence signal leaks through Debug either way.
    let keyless =
        GatewayClient::keyless(GatewayEndpoint::new("http://127.0.0.1:8081/v1").expect("valid"));
    let rendered = format!("{keyless:?}");
    assert!(rendered.contains("<redacted>"), "got: {rendered}");
    assert!(!rendered.contains("None"), "got: {rendered}");
}

#[test]
fn debug_redacts_the_bearer_key_and_never_leaks_it() {
    let client = GatewayClient::new(
        GatewayEndpoint::new("http://127.0.0.1:8081/v1").expect("valid test endpoint"),
        SecretString::new("super-secret-token").expect("non-empty test key"),
    );
    let rendered = format!("{client:?}");
    assert!(
        !rendered.contains("super-secret-token"),
        "the bearer key must never appear in Debug output, got: {rendered}"
    );
    assert!(
        rendered.contains("<redacted>"),
        "the key field must be redacted, got: {rendered}"
    );
    assert!(
        rendered.contains("http://127.0.0.1:8081/v1"),
        "the base URL is not a secret and should still appear, got: {rendered}"
    );
}

#[test]
fn secret_string_never_prints_its_contents() {
    let secret = SecretString::new("super-secret-token").expect("non-empty test key");
    assert_eq!(format!("{secret:?}"), "SecretString(<redacted>)");
    assert_eq!(format!("{secret}"), "<redacted>");
    assert_eq!(secret.expose_secret(), "super-secret-token");
}

#[test]
fn secret_string_construction_rejects_an_empty_credential() {
    // F12: an empty bearer credential is unrepresentable.
    let error = SecretString::new("").expect_err("blank key is rejected");
    assert_eq!(error.code, ErrorCode::InvalidValue);
    assert_eq!(
        error.facts.get(&ErrorFact::Reason),
        Some(&Value::from("empty_secret"))
    );
    assert_eq!(error.message, "secret must not be empty");
    assert_eq!(
        error.prose,
        "The secret is empty. Supply a non-empty secret."
    );
    assert!(SecretString::new("tok").is_ok());
}

const INVALID_ENDPOINTS: &[(&str, &str, &str)] = &[
    ("non-http", "ftp://example.com/v1", "gateway URL must"),
    ("not a URL", "not-a-url", "gateway URL"),
    ("missing host", "http://", "gateway URL"),
    ("empty", "", "gateway URL"),
    ("user+pass", "http://user:pass@host/v1", "gateway URL must"),
    ("user only", "http://user@host/v1", "gateway URL must"),
    ("query", "http://host/v1?token=leak", "gateway URL must"),
    ("fragment", "http://host/v1#frag", "gateway URL must"),
];

const VALID_ENDPOINTS: &[(&str, &str, &str, bool)] = &[
    (
        "http slash",
        "http://host:8080/v1/",
        "http://host:8080/v1",
        false,
    ),
    (
        "https slash",
        "https://example.com/v1/",
        "https://example.com/v1",
        false,
    ),
    (
        "https clean",
        "https://example.com/v1",
        "https://example.com/v1",
        false,
    ),
    (
        "padded loopback",
        "  http://127.0.0.1:8081/v1/  ",
        "http://127.0.0.1:8081/v1",
        true,
    ),
    (
        "ipv6 loopback",
        "http://[::1]:8081/v1/",
        "http://[::1]:8081/v1",
        true,
    ),
];

const SECRET_LEAK_URLS: &[(&str, &str)] = &[
    ("malformed", "not a url hunter2"),
    ("ftp creds", "ftp://alice:hunter2@host/v1"),
    ("http creds", "http://alice:hunter2@host/v1"),
    ("query", "http://host/v1?token=hunter2"),
    ("fragment", "http://host/v1#hunter2"),
];

#[test]
fn gateway_endpoint_rejects_invalid_urls() {
    for &(label, url, prefix) in INVALID_ENDPOINTS {
        let error = GatewayEndpoint::new(url).expect_err(label);
        assert_setup_error(&error, "invalid_config", None);
        assert!(
            error.to_string().starts_with(prefix),
            "{label}: the message names the rule that failed: {error}"
        );
        assert!(
            !error.to_string().contains("missing environment variable"),
            "{label}: {error}"
        );
    }
}

#[test]
fn gateway_endpoint_normalizes_valid_urls() {
    for &(label, input, expected_url, expected_loopback) in VALID_ENDPOINTS {
        let endpoint = GatewayEndpoint::new(input)
            .unwrap_or_else(|error| panic!("{label}: expected valid endpoint, got {error:?}"));
        assert_eq!(endpoint.url(), expected_url, "{label}");
        assert_eq!(endpoint.is_loopback(), expected_loopback, "{label}");
    }
}

#[test]
fn gateway_endpoint_keeps_the_url_parse_cause_in_its_message() {
    let url_error = GatewayEndpoint::new("not a url").expect_err("malformed URL is rejected");
    assert_eq!(
        url_error.message,
        format!(
            "gateway URL is not a valid URL: {}",
            url::ParseError::RelativeUrlWithoutBase
        )
    );
    assert_setup_error(&url_error, "invalid_config", None);
}

#[test]
fn constructor_errors_do_not_leak_secrets() {
    for &(label, url) in SECRET_LEAK_URLS {
        let error = GatewayEndpoint::new(url).expect_err(label);
        for rendered in [error.to_string(), format!("{error:?}")] {
            assert!(
                !rendered.contains("hunter2") && !rendered.contains("alice"),
                "{label}: the rejected URL must not be echoed into diagnostics: {rendered}"
            );
        }
    }
}
