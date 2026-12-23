#![cfg(feature = "client")]

//! Realtime socket tests: the gateway base URL upgrades to its matching
//! WebSocket scheme, and any other scheme is refused before connecting.

use runvil_speech::client::RealtimeClient;
use runvil_speech::{ErrorCode, ErrorFact};

#[test]
fn an_http_gateway_upgrades_to_ws() {
    let url = RealtimeClient::new("http://127.0.0.1:8081").expect("http upgrades");
    assert_eq!(
        url.endpoint().as_str(),
        "ws://127.0.0.1:8081/v1/realtime?intent=transcription"
    );
}

#[test]
fn an_https_gateway_upgrades_to_wss() {
    let url = RealtimeClient::new("https://gateway.example/prefix").expect("https upgrades");
    assert_eq!(
        url.endpoint().as_str(),
        "wss://gateway.example/prefix/v1/realtime?intent=transcription"
    );
}

#[test]
fn a_gateway_on_any_other_scheme_is_refused() {
    for (base_url, scheme) in [
        ("ftp://gateway.example", "ftp"),
        ("ws://127.0.0.1:8081", "ws"),
    ] {
        let Err(error) = RealtimeClient::new(base_url) else {
            panic!("{base_url} must not upgrade");
        };
        assert_eq!(error.code, ErrorCode::InvalidValue);
        assert_eq!(
            error
                .facts
                .get(&ErrorFact::Name)
                .and_then(serde_json::Value::as_str),
            Some(scheme)
        );
    }
}

#[tokio::test]
async fn connects_to_the_fixed_transcription_path_with_bearer_auth() {
    use axum::Router;
    use axum::extract::ws::WebSocketUpgrade;
    use axum::http::{HeaderMap, Uri};
    use axum::routing::get;

    let routes = Router::new().route(
        "/prefix/v1/realtime",
        get(
            |uri: Uri, headers: HeaderMap, websocket: WebSocketUpgrade| async move {
                assert_eq!(uri.query(), Some("intent=transcription"));
                assert_eq!(headers["authorization"], "Bearer speech-key");
                websocket.on_upgrade(|_| async {})
            },
        ),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("listen for the Realtime client");
    let address = listener.local_addr().expect("local speech address");
    let server = tokio::spawn(async move { axum::serve(listener, routes).await });
    let client = RealtimeClient::new(&format!("http://{address}/prefix?discard=true"))
        .expect("valid speech service URL");
    let socket = client
        .connect(Some("speech-key"), std::time::Duration::from_secs(2))
        .await
        .expect("authorized Realtime handshake");
    drop(socket);
    server.abort();
}

#[tokio::test]
async fn handshake_refusals_preserve_status_and_recovery_category() {
    use axum::{Router, http::StatusCode, routing::get};

    for (status, code) in [
        (StatusCode::UNAUTHORIZED, ErrorCode::PermissionDenied),
        (StatusCode::FORBIDDEN, ErrorCode::PermissionDenied),
        (StatusCode::NOT_FOUND, ErrorCode::NotFound),
        (StatusCode::TOO_MANY_REQUESTS, ErrorCode::Overloaded),
        (StatusCode::SERVICE_UNAVAILABLE, ErrorCode::Unavailable),
        (StatusCode::INTERNAL_SERVER_ERROR, ErrorCode::ServerError),
        (StatusCode::GATEWAY_TIMEOUT, ErrorCode::Timeout),
        (StatusCode::BAD_REQUEST, ErrorCode::Rejected),
    ] {
        let routes = Router::new().route("/v1/realtime", get(move || async move { status }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("local listener");
        let address = listener.local_addr().expect("address");
        let server = tokio::spawn(async move { axum::serve(listener, routes).await });
        let client = RealtimeClient::new(&format!("http://{address}")).expect("client");
        let error = client
            .connect(None, std::time::Duration::from_secs(2))
            .await
            .expect_err("handshake refused");
        server.abort();
        assert_eq!(error.code, code, "{error}");
        assert_eq!(
            error.facts[&ErrorFact::Reason],
            format!("http_{}", status.as_u16())
        );
    }
}
