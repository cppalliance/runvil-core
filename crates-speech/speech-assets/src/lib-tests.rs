//! Loopback HTTP responses and tiny ZIPs exercise the real cache and publisher.

use std::collections::VecDeque;
use std::fs;
use std::io::{Cursor, Write};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{HeaderMap, Response, Uri};
use futures_util::{StreamExt as _, stream};
use sha2::{Digest as _, Sha256};
use tempfile::TempDir;
use zip::write::SimpleFileOptions;

use super::*;

fn temp() -> TempDir {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let thread = std::thread::current();
    let name = thread
        .name()
        .unwrap_or("speech")
        .rsplit("::")
        .next()
        .unwrap();
    let prefix = format!(
        "{name}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    );
    tempfile::Builder::new()
        .prefix(&prefix)
        .rand_bytes(0)
        .tempdir()
        .unwrap()
}

fn worker(dir: &TempDir) -> Work {
    Work {
        root: dir.path().to_owned(),
        client: Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap(),
        cancel: CancellationToken::new(),
        progress: Box::new(|_| {}),
    }
}

// The test thread is the blocking publisher. Keep one Tokio thread free
// to drive the loopback server and the client's sockets.
fn test_runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap()
}

fn zip(files: &[(&str, &[u8])]) -> Vec<u8> {
    let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
    for &(name, bytes) in files {
        writer
            .start_file(name, SimpleFileOptions::default())
            .unwrap();
        writer.write_all(bytes).unwrap();
    }
    writer.finish().unwrap().into_inner()
}

fn reply(body: impl Into<Body>) -> Response<Body> {
    Response::new(body.into())
}

fn range(span: &str, body: &'static str) -> Response<Body> {
    Response::builder()
        .status(206)
        .header("content-range", span)
        .body(Body::from(body))
        .unwrap()
}

struct Server {
    base: String,
    requests: Arc<Mutex<Vec<String>>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Server {
    async fn new(responses: Vec<Response<Body>>) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&requests);
        let replies = Arc::new(Mutex::new(VecDeque::from(responses)));
        let app = axum::Router::new().fallback(move |uri: Uri, headers: HeaderMap| {
            let range = headers.get("range").map_or("", |v| v.to_str().unwrap());
            seen.lock().unwrap().push(format!("{}{range}", uri.path()));
            let response =
                replies.lock().unwrap().pop_front().unwrap_or_else(|| {
                    Response::builder().status(500).body(Body::empty()).unwrap()
                });
            async move { response }
        });
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self {
            base,
            requests,
            task,
        }
    }

    fn url(&self, name: &str) -> String {
        format!("{}/{name}", self.base)
    }

    fn calls(&self) -> Vec<String> {
        self.requests.lock().unwrap().clone()
    }
}

fn runtime<'a>(url: &'a str, sha256: &'a str) -> Runtime<'a> {
    Runtime {
        platform: "fixture",
        library: "whisper.dll",
        gpu: true,
        archive: Pin {
            url,
            sha256,
            size: None,
        },
    }
}

#[test]
fn new_cache_is_reusable_with_stable_sha256_keys() {
    let dir = temp();
    let root = dir.path().join("speech");
    cache::open(&root).unwrap();
    cache::open(&root).unwrap();
    assert_eq!(
        cache::key("abc"),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
}

#[test]
fn callers_share_verified_files_and_repair_changed_bytes() {
    let rt = test_runtime();
    let _entered = rt.enter();
    let dir = temp();
    let mut first = worker(&dir);
    let second = worker(&dir);
    let events = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&events);
    first.progress = Box::new(move |event| recorded.lock().unwrap().push(event));
    let archive = zip(&[
        ("bin/whisper.dll", b"library"),
        ("bin/ggml.dll", b"sibling"),
    ]);
    let digest = cache::digest(Sha256::new().chain_update(&archive));
    let server = rt.block_on(Server::new(vec![
        reply(archive.clone()),
        reply("base"),
        reply("small"),
        reply("vad"),
        reply(archive),
        reply("small"),
    ]));
    let url = server.url("runtime.zip");
    let build = runtime(&url, &digest);
    let urls = ["base", "small", "vad"].map(|name| server.url(name));
    let hashes = ["base", "small", "vad"].map(cache::key);
    let models = std::array::from_fn(|i| Pin {
        url: &urls[i],
        sha256: &hashes[i],
        size: (i == 2).then_some(3),
    });
    let assets = std::thread::scope(|scope| {
        let other = scope.spawn(|| {
            let _entered = rt.enter();
            second.acquire(build, None, models)
        });
        let assets = first.acquire(build, None, models).unwrap();
        assert_eq!(assets, other.join().unwrap().unwrap());
        assets
    });
    assert!(assets.gpu);
    assert_eq!(fs::read(&assets.library).unwrap(), b"library");
    assert_eq!(fs::read(&assets.interim).unwrap(), b"base");
    assert_eq!(fs::read(&assets.final_model).unwrap(), b"small");
    assert_eq!(fs::read(&assets.silero).unwrap(), b"vad");
    assert!(cache::sidecar(&assets.silero, ".meta.json").is_file());
    assert_eq!(server.calls(), ["/runtime.zip", "/base", "/small", "/vad"]);
    assert!(
        events
            .lock()
            .unwrap()
            .iter()
            .any(|event| event.total == Some(event.downloaded))
    );

    let sibling = assets.library.with_file_name("ggml.dll");
    fs::write(&sibling, b"tainted").unwrap();
    assert_eq!(first.acquire(build, None, models).unwrap(), assets);
    assert_eq!(fs::read(&sibling).unwrap(), b"sibling");
    assert_eq!(server.calls().len(), 4);
    fs::write(dir.path().join("downloads/runtime.zip"), b"bad archive").unwrap();
    fs::write(&assets.final_model, b"wrong").unwrap();
    assert_eq!(first.acquire(build, None, models).unwrap(), assets);
    assert_eq!(fs::read(&assets.final_model).unwrap(), b"small");
    assert_eq!(&server.calls()[4..], ["/runtime.zip", "/small"]);
}

#[test]
fn cancellation_keeps_a_resumable_prefix_and_reports_the_full_size() {
    let rt = test_runtime();
    let _entered = rt.enter();
    let dir = temp();
    let mut work = worker(&dir);
    let token = work.cancel.clone();
    work.progress = Box::new(move |event| {
        if event.downloaded == 3 {
            token.cancel();
        }
    });
    let stream = stream::iter([Ok::<_, io::Error>("abc")]).chain(stream::pending());
    let server = rt.block_on(Server::new(vec![
        reply(Body::from_stream(stream)),
        range("bytes 3-5/6", "def"),
    ]));
    let url = server.url("model");
    let pin = Pin {
        url: &url,
        sha256: &cache::key("abcdef"),
        size: None,
    };
    let path = dir.path().join("model");
    assert!(matches!(work.blob(pin, &path), Err(Error::Cancelled)));
    assert!(!path.exists());
    assert_eq!(fs::read(cache::sidecar(&path, ".part")).unwrap(), b"abc");
    let mut retry = worker(&dir);
    let reports = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&reports);
    retry.progress = Box::new(move |event| {
        if event.label.starts_with("Downloading") {
            seen.lock().unwrap().push((event.downloaded, event.total));
        }
    });
    retry.blob(pin, &path).unwrap();
    assert_eq!(fs::read(&path).unwrap(), b"abcdef");
    assert_eq!(server.calls(), ["/model", "/modelbytes=3-"]);
    let events = reports.lock().unwrap();
    assert_eq!(events.first(), Some(&(3, Some(6))));
    assert_eq!(events.last(), Some(&(6, Some(6))));
}

#[test]
fn untrusted_or_damaged_prefixes_restart_safely() {
    let rt = test_runtime();
    let _entered = rt.enter();
    for (prefix, foreign, responses, expected) in [
        ("abc", true, vec![reply("abcdef")], vec!["/m"]),
        ("abc", false, vec![reply("abcdef")], vec!["/mbytes=3-"]),
        (
            "bad",
            false,
            vec![range("bytes 3-5/6", "def"), reply("abcdef")],
            vec!["/mbytes=3-", "/m"],
        ),
        (
            "abc",
            false,
            vec![range("bytes 2-5/6", "cdef"), reply("abcdef")],
            vec!["/mbytes=3-", "/m"],
        ),
        (
            "abc",
            false,
            vec![
                Response::builder().status(416).body(Body::empty()).unwrap(),
                reply("abcdef"),
            ],
            vec!["/mbytes=3-", "/m"],
        ),
        ("abcdef", false, vec![], vec![]),
    ] {
        let dir = temp();
        let server = rt.block_on(Server::new(responses));
        let url = server.url("m");
        let pin = Pin {
            url: &url,
            sha256: &cache::key("abcdef"),
            size: None,
        };
        let path = dir.path().join("m");
        fs::write(cache::sidecar(&path, ".part"), prefix).unwrap();
        fs::write(
            cache::sidecar(&path, ".part.source"),
            if foreign { "foreign" } else { &url },
        )
        .unwrap();
        worker(&dir).blob(pin, &path).unwrap();
        assert_eq!(server.calls(), expected);
        assert_eq!(fs::read(&path).unwrap(), b"abcdef");
    }
}

#[test]
fn digest_and_length_errors_stop_publication() {
    let rt = test_runtime();
    let _entered = rt.enter();
    let dir = temp();
    let work = worker(&dir);
    let server = rt.block_on(Server::new(vec![
        reply("bad"),
        reply("toolong"),
        reply("vad"),
    ]));
    let url = server.url("vad");
    let pin = Pin {
        url: &url,
        sha256: &cache::key("vad"),
        size: Some(3),
    };
    let path = dir.path().join("vad");
    for _ in 0..2 {
        assert!(matches!(work.blob(pin, &path), Err(Error::Invalid(_))));
        assert!(!path.exists());
    }
    work.blob(pin, &path).unwrap();
    assert_eq!(server.calls(), ["/vad", "/vad", "/vad"]);
}

#[test]
fn cuda_unavailability_falls_back_but_a_bad_digest_stops_the_load() {
    let rt = test_runtime();
    let _entered = rt.enter();
    let dir = temp();
    let work = worker(&dir);
    let archive = zip(&[("whisper.dll", b"cpu")]);
    let digest = cache::digest(Sha256::new().chain_update(&archive));
    let server = rt.block_on(Server::new(vec![
        Response::builder().status(503).body(Body::empty()).unwrap(),
        reply(archive),
        reply("model"),
        reply("tainted"),
    ]));
    let cuda_url = server.url("cuda.zip");
    let cpu_url = server.url("cpu.zip");
    let model_url = server.url("model");
    let cuda = runtime(&cuda_url, &digest);
    let cpu = Runtime {
        platform: "cpu",
        gpu: false,
        ..runtime(&cpu_url, &digest)
    };
    let model = Pin {
        url: &model_url,
        sha256: &cache::key("model"),
        size: None,
    };
    let assets = work.acquire(cuda, Some(cpu), [model; 3]).unwrap();
    assert!(!assets.gpu);
    assert_eq!(fs::read(assets.library).unwrap(), b"cpu");
    assert!(matches!(
        work.acquire(cuda, Some(cpu), [model; 3]),
        Err(Error::Invalid(_))
    ));
    assert_eq!(
        server.calls(),
        ["/cuda.zip", "/cpu.zip", "/model", "/cuda.zip"]
    );
}

#[test]
fn extraction_rejects_escaping_special_missing_and_ambiguous_members() {
    let rt = test_runtime();
    let _entered = rt.enter();
    let mut link = zip::ZipWriter::new(Cursor::new(Vec::new()));
    link.add_symlink("whisper.dll", "../outside", SimpleFileOptions::default())
        .unwrap();
    let mut archives = vec![
        link.finish().unwrap().into_inner(),
        zip(&[("a/whisper.dll", b"one"), ("b/whisper.dll", b"two")]),
        zip(&[("ggml.dll", b"sibling")]),
    ];
    for name in [
        "../outside",
        "a/../../outside",
        "a\\..\\outside",
        "/absolute",
        "x:stream",
        "NUL.dll",
        ".runvil-install",
    ] {
        archives.push(zip(&[("whisper.dll", b"library"), (name, b"bad")]));
    }
    let server = rt.block_on(Server::new(vec![]));
    let url = server.url("runtime.zip");
    for archive in archives {
        let dir = temp();
        let work = worker(&dir);
        let digest = cache::digest(Sha256::new().chain_update(&archive));
        let downloads = cache::directory(&work.root, "downloads").unwrap();
        fs::write(downloads.join("runtime.zip"), archive).unwrap();
        assert!(work.library(runtime(&url, &digest)).is_err());
        assert_eq!(
            fs::read_dir(dir.path().join("whisper.cpp"))
                .unwrap()
                .count(),
            0
        );
    }
    assert!(server.calls().is_empty());
}

#[test]
fn stopping_during_extraction_preserves_only_the_verified_archive() {
    let rt = test_runtime();
    let _entered = rt.enter();
    let dir = temp();
    let mut work = worker(&dir);
    let token = work.cancel.clone();
    work.progress = Box::new(move |event| {
        if event.label.starts_with("Extracting") && event.downloaded != 0 {
            token.cancel();
        }
    });
    let archive = zip(&[("whisper.dll", b"library"), ("ggml.dll", b"sibling")]);
    let digest = cache::digest(Sha256::new().chain_update(&archive));
    let server = rt.block_on(Server::new(vec![reply(archive)]));
    let url = server.url("runtime.zip");
    let build = runtime(&url, &digest);
    assert!(matches!(work.library(build), Err(Error::Cancelled)));
    assert_eq!(
        fs::read_dir(dir.path().join("whisper.cpp"))
            .unwrap()
            .count(),
        0
    );
    let library = worker(&dir).library(build).unwrap();
    assert_eq!(fs::read(library).unwrap(), b"library");
    assert_eq!(server.calls(), ["/runtime.zip"]);
}

#[tokio::test]
async fn pre_cancelled_prepare_leaves_the_cache_untouched() {
    let dir = temp();
    let root = dir.path().join("cache");
    let token = CancellationToken::new();
    token.cancel();
    let result = prepare(&root, |_| panic!("unexpected progress"), token).await;
    assert!(matches!(result, Err(Error::Cancelled)));
    assert!(!root.exists());
}

#[tokio::test]
async fn cancellation_stops_a_contending_writer() {
    let dir = temp();
    let first = worker(&dir);
    let mut second = worker(&dir);
    let path = dir.path().join("model");
    let held = path.clone();
    let _held = tokio::task::spawn_blocking(move || first.lock(&held))
        .await
        .unwrap()
        .unwrap();
    let cancel = second.cancel.clone();
    let waiting = Arc::new(tokio::sync::Notify::new());
    let signal = Arc::clone(&waiting);
    second.progress = Box::new(move |_| signal.notify_one());
    let mut writer = tokio::task::spawn_blocking(move || second.lock(&path));
    tokio::select! {
        () = waiting.notified() => cancel.cancel(),
        result = &mut writer => panic!("second publisher did not wait: {result:?}"),
    }
    assert!(matches!(writer.await.unwrap(), Err(Error::Cancelled)));
}

#[tokio::test]
async fn stalled_body_is_cancellable_on_a_single_thread_runtime() {
    let dir = temp();
    let mut work = worker(&dir);
    let cancel = work.cancel.clone();
    let received = Arc::new(tokio::sync::Notify::new());
    let signal = Arc::clone(&received);
    work.progress = Box::new(move |event| {
        if event.downloaded == 3 {
            signal.notify_one();
        }
    });
    let stream = stream::iter([Ok::<_, io::Error>("abc")]).chain(stream::pending());
    let server = Server::new(vec![reply(Body::from_stream(stream))]).await;
    let url = server.url("stalled");
    let path = dir.path().join("stalled");
    let mut transfer = tokio::task::spawn_blocking(move || {
        let pin = Pin {
            url: &url,
            sha256: &cache::key("abcdef"),
            size: None,
        };
        work.blob(pin, &path)
    });
    tokio::select! {
        () = received.notified() => cancel.cancel(),
        result = &mut transfer => panic!("body did not stall: {result:?}"),
    }
    assert!(matches!(transfer.await.unwrap(), Err(Error::Cancelled)));
    assert_eq!(fs::read(dir.path().join("stalled.part")).unwrap(), b"abc");
}

#[cfg(unix)]
#[test]
fn cache_links_and_shared_writable_roots_are_refused() {
    use std::os::unix::fs::{PermissionsExt as _, symlink};

    let dir = temp();
    let root = dir.path().join("root");
    cache::open(&root).unwrap();
    let outside = dir.path().join("outside");
    fs::create_dir(&outside).unwrap();
    symlink(&outside, root.join("models")).unwrap();
    assert!(matches!(
        cache::directory(&root, "models"),
        Err(Error::UnsafePath(_))
    ));
    symlink(outside.join("blob"), root.join("model.part")).unwrap();
    assert!(matches!(
        cache::file_size(&root.join("model.part")),
        Err(Error::UnsafePath(_))
    ));
    fs::set_permissions(&root, fs::Permissions::from_mode(0o777)).unwrap();
    assert!(matches!(cache::open(&root), Err(Error::UnsafePath(_))));
}
