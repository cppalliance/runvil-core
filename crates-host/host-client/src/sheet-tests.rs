use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::Router;
use axum::extract::State;
use axum::http::header::{ETAG, IF_NONE_MATCH, LOCATION};
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::get;
use flate2::Compression;
use flate2::write::GzEncoder;
use tokio::net::TcpListener;

use super::{ModelSheetFetch, fetch_model_sheet};

const REAL_SNAPSHOT_GZ: &[u8] =
    include_bytes!("../../host-providers/data/cloud-provider-models.json.gz");

fn gzip_bytes(raw: &[u8]) -> Vec<u8> {
    let mut enc = GzEncoder::new(Vec::new(), Compression::default());
    enc.write_all(raw).expect("gzip write");
    enc.finish().expect("gzip finish")
}

async fn serve(app: Router) -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let url = format!("http://{}", listener.local_addr().expect("addr"));
    let task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (url, task)
}

#[tokio::test]
async fn fetches_gzip_sheet_preserves_raw_bytes_and_honors_etag_304() {
    let seen_etag = Arc::new(tokio::sync::Mutex::new(None::<String>));
    let seen_clone = Arc::clone(&seen_etag);
    let app = Router::new().route(
        "/sheet.json.gz",
        get(move |headers: HeaderMap| {
            let seen = Arc::clone(&seen_clone);
            async move {
                let inm = headers
                    .get(IF_NONE_MATCH)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned);
                *seen.lock().await = inm.clone();
                if inm.as_deref() == Some("\"v2-etag\"") {
                    return StatusCode::NOT_MODIFIED.into_response();
                }
                (
                    StatusCode::OK,
                    [(ETAG, "\"v2-etag\"")],
                    REAL_SNAPSHOT_GZ.to_vec(),
                )
                    .into_response()
            }
        }),
    );
    let (base, task) = serve(app).await;
    let url = format!("{base}/sheet.json.gz");

    let first = fetch_model_sheet(&url, None, Duration::from_secs(5))
        .await
        .expect("fetch succeeds");
    match first {
        ModelSheetFetch::Updated {
            sheet,
            raw_gzip,
            etag,
        } => {
            assert_eq!(etag.as_deref(), Some("\"v2-etag\""));
            assert_eq!(raw_gzip, REAL_SNAPSHOT_GZ);
            assert!(!sheet.generated_at().is_empty());
        }
        ModelSheetFetch::NotModified => panic!("expected Updated"),
    }

    let second = fetch_model_sheet(&url, Some("\"v2-etag\""), Duration::from_secs(5))
        .await
        .expect("conditional fetch succeeds");
    assert!(matches!(second, ModelSheetFetch::NotModified));
    assert_eq!(seen_etag.lock().await.as_deref(), Some("\"v2-etag\""));
    task.abort();
}

#[tokio::test]
async fn enforces_redirect_limit_body_cap_schema_version_and_url_policy() {
    for bad_url in [
        "http://example.com/sheet.json.gz",
        "https://user:pass@example.com/sheet.json.gz",
        "https://example.com/sheet.json.gz#frag",
        "ftp://example.com/sheet.json.gz",
    ] {
        assert!(
            fetch_model_sheet(bad_url, None, Duration::from_secs(2))
                .await
                .is_err(),
            "{bad_url}"
        );
    }

    let hops = Arc::new(AtomicUsize::new(0));
    let app = Router::new()
        .route(
            "/loop",
            get(|State(count): State<Arc<AtomicUsize>>| async move {
                count.fetch_add(1, Ordering::Relaxed);
                (StatusCode::FOUND, [(LOCATION, "/loop")]).into_response()
            }),
        )
        .route(
            "/oversize",
            get(|| async { vec![0_u8; 2 * 1024 * 1024 + 1] }),
        )
        .route(
            "/v1",
            get(|| async {
                let raw =
                    br#"{"schema_version":1,"generated_at":"2026-01-01T00:00:00Z","providers":{}}"#;
                gzip_bytes(raw)
            }),
        )
        .route(
            "/not-https",
            get(|| async {
                (
                    StatusCode::FOUND,
                    [(LOCATION, "http://example.com/sheet.json.gz")],
                )
                    .into_response()
            }),
        )
        .with_state(hops);
    let (base, task) = serve(app).await;

    for path in ["/loop", "/oversize", "/v1", "/not-https"] {
        let err = fetch_model_sheet(&format!("{base}{path}"), None, Duration::from_secs(5))
            .await
            .expect_err(path);
        assert!(!err.message.is_empty(), "{path}: {err}");
    }
    task.abort();
}
