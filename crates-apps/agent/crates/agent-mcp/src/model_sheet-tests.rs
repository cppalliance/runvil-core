use std::fs;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::Mutex;

use super::*;
use crate::{ServeOptions, start_server};

const REAL_SNAPSHOT_GZ: &[u8] =
    include_bytes!("../../../../../crates-host/host-providers/data/cloud-provider-models.json.gz");

// Minimal RFC 1952 gzip encoder using a stored DEFLATE block (no `flate2` dep in `agent-mcp`).
fn gzip_stored(raw: &[u8]) -> Vec<u8> {
    let len = u16::try_from(raw.len()).expect("fixture fits in one stored deflate block");
    let mut out = Vec::with_capacity(raw.len() + 23);
    out.extend_from_slice(&[0x1f, 0x8b, 0x08, 0x00, 0, 0, 0, 0, 0x00, 0xff]);
    out.push(0x01); // BFINAL=1, BTYPE=00 (stored)
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(&(!len).to_le_bytes());
    out.extend_from_slice(raw);
    out.extend_from_slice(&crc32_ieee(raw).to_le_bytes());
    out.extend_from_slice(&u32::from(len).to_le_bytes());
    out
}

fn crc32_ieee(bytes: &[u8]) -> u32 {
    let mut crc = u32::MAX;
    for &b in bytes {
        crc ^= u32::from(b);
        for _ in 0..8 {
            let mask = 0_u32.wrapping_sub(crc & 1);
            crc = (crc >> 1) ^ (0xedb8_8320 & mask);
        }
    }
    !crc
}

async fn spawn_mock_sheet_server(
    replies: Vec<(u16, Option<&'static str>, Vec<u8>)>,
) -> (
    String,
    Arc<Mutex<Vec<String>>>,
    Arc<AtomicUsize>,
    tokio::task::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/sheet.json.gz", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let hits = Arc::new(AtomicUsize::new(0));
    let seen_c = Arc::clone(&seen);
    let hits_c = Arc::clone(&hits);
    let task = tokio::spawn(async move {
        for (status, etag, body) in replies {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let mut buf = [0_u8; 4096];
            let n = stream.read(&mut buf).await.unwrap_or(0);
            seen_c
                .lock()
                .await
                .push(String::from_utf8_lossy(&buf[..n]).into_owned());
            hits_c.fetch_add(1, Ordering::SeqCst);
            let reason = match status {
                200 => "OK",
                304 => "Not Modified",
                _ => "Internal Server Error",
            };
            let etag_hdr = etag.map(|v| format!("ETag: {v}\r\n")).unwrap_or_default();
            let head = format!(
                "HTTP/1.1 {status} {reason}\r\n{etag_hdr}Content-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(head.as_bytes()).await;
            if !body.is_empty() {
                let _ = stream.write_all(&body).await;
            }
        }
    });
    (url, seen, hits, task)
}

#[tokio::test]
async fn caches_exact_gzip_handles_304_failure_and_corrupt_cache() {
    let dir = tempfile::tempdir().unwrap();
    let older_json =
        br#"{"schema_version":3,"generated_at":"2026-01-01T00:00:00Z","providers":{}}"#;
    let older_gz = gzip_stored(older_json);

    // 1. Corrupt cache and obsolete v2 cache are ignored cleanly without sending a stale ETag.
    fs::write(dir.path().join(CACHE_FILE_NAME), b"corrupt").unwrap();
    write_meta(
        dir.path(),
        &CacheMeta {
            etag: Some("\"stale-etag\"".to_owned()),
            fetched_at_unix_secs: 100,
            generated_at: "2026-01-01T00:00:00Z".to_owned(),
        },
    )
    .unwrap();
    assert!(!load_cached(Some(dir.path())));
    assert_eq!(usable_etag(dir.path()), None);

    let v2_gz = gzip_stored(
        br#"{"schema_version":2,"generated_at":"2027-06-01T00:00:00Z","providers":{}}"#,
    );
    fs::write(dir.path().join(CACHE_FILE_NAME), &v2_gz).unwrap();
    assert!(!load_cached(Some(dir.path())));
    assert_eq!(usable_etag(dir.path()), None);

    // 2. Fresh 200 persists exact bytes + metadata; 304 bumps fetched_at; 500 keeps cache intact;
    // an older fetched sheet must not downgrade a newer valid on-disk cache.
    let even_older_gz = gzip_stored(
        br#"{"schema_version":3,"generated_at":"2025-01-01T00:00:00Z","providers":{}}"#,
    );
    let (url, seen, _hits, task) = spawn_mock_sheet_server(vec![
        (200, Some("\"etag-1\""), older_gz.clone()),
        (304, None, Vec::new()),
        (500, None, Vec::new()),
        (200, Some("\"etag-downgrade\""), even_older_gz),
    ])
    .await;

    let first = refresh_once(Some(dir.path()), &url, 1_000).await.unwrap();
    assert_eq!(first, RefreshOutcome::Updated { installed: false });
    assert_eq!(
        fs::read(dir.path().join(CACHE_FILE_NAME)).unwrap(),
        older_gz
    );
    let meta = read_meta(dir.path()).unwrap();
    assert_eq!(meta.etag.as_deref(), Some("\"etag-1\""));
    assert_eq!(meta.fetched_at_unix_secs, 1_000);

    let second = refresh_once(Some(dir.path()), &url, 2_000).await.unwrap();
    assert_eq!(second, RefreshOutcome::NotModified);
    assert_eq!(read_meta(dir.path()).unwrap().fetched_at_unix_secs, 2_000);

    assert!(refresh_once(Some(dir.path()), &url, 3_000).await.is_err());
    assert_eq!(
        fs::read(dir.path().join(CACHE_FILE_NAME)).unwrap(),
        older_gz
    );

    let downgrade = refresh_once(Some(dir.path()), &url, 4_000).await.unwrap();
    assert_eq!(downgrade, RefreshOutcome::Updated { installed: false });
    assert_eq!(
        fs::read(dir.path().join(CACHE_FILE_NAME)).unwrap(),
        older_gz
    );
    assert_eq!(
        read_meta(dir.path()).unwrap().etag.as_deref(),
        Some("\"etag-1\"")
    );

    let reqs = seen.lock().await;
    assert!(!reqs[0].to_ascii_lowercase().contains("if-none-match:"));
    assert!(reqs[1].contains("\"etag-1\""));
    task.abort();

    // 3. Oversized cache file is rejected before decompression.
    let big_dir = tempfile::tempdir().unwrap();
    fs::write(
        big_dir.path().join(CACHE_FILE_NAME),
        vec![0_u8; usize::try_from(MAX_COMPRESSED_CACHE_BYTES).unwrap() + 1],
    )
    .unwrap();
    assert!(!load_cached(Some(big_dir.path())));
    assert!(!has_valid_cache(big_dir.path()));
}

#[tokio::test]
async fn start_server_respects_refresh_flag_and_fetches_when_enabled() {
    let disabled_dir = tempfile::tempdir().unwrap();
    let (url_off, _seen_off, hits_off, task_off) =
        spawn_mock_sheet_server(vec![(200, Some("\"x\""), REAL_SNAPSHOT_GZ.to_vec())]).await;
    let handle = start_server(ServeOptions {
        port: 0,
        publish_daemon_file: false,
        no_keyring: true,
        refresh_model_sheet: false,
        model_sheet_cache_dir: Some(disabled_dir.path().to_path_buf()),
        model_sheet_url: Some(url_off),
        ..ServeOptions::default()
    })
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(hits_off.load(Ordering::SeqCst), 0);
    handle.shutdown().await;
    task_off.abort();

    let enabled_dir = tempfile::tempdir().unwrap();
    let (url_on, _seen_on, hits_on, task_on) =
        spawn_mock_sheet_server(vec![(200, Some("\"live-1\""), REAL_SNAPSHOT_GZ.to_vec())]).await;
    let handle = start_server(ServeOptions {
        port: 0,
        publish_daemon_file: false,
        no_keyring: true,
        refresh_model_sheet: true,
        model_sheet_cache_dir: Some(enabled_dir.path().to_path_buf()),
        model_sheet_url: Some(url_on),
        ..ServeOptions::default()
    })
    .await
    .unwrap();
    for _ in 0..40 {
        if enabled_dir.path().join(CACHE_FILE_NAME).exists()
            && enabled_dir.path().join(META_FILE_NAME).exists()
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(hits_on.load(Ordering::SeqCst), 1);
    assert_eq!(
        fs::read(enabled_dir.path().join(CACHE_FILE_NAME)).unwrap(),
        REAL_SNAPSHOT_GZ
    );
    assert_eq!(
        read_meta(enabled_dir.path()).unwrap().etag.as_deref(),
        Some("\"live-1\"")
    );
    handle.shutdown().await;
    task_on.abort();
}
