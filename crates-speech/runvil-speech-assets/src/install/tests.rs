#![expect(
    clippy::expect_used,
    reason = "asset tests identify the failing setup or installation step"
)]

use std::io::Cursor;
use std::net::TcpListener;
use std::thread;

use super::*;

fn acquire_file(
    root: &Path,
    version: &str,
    url: &str,
    digest: &str,
    seed: Option<&Path>,
) -> Result<PathBuf, AssetError> {
    acquire(
        root,
        version,
        &Pin {
            url: url.into(),
            digest,
            filename: "model.bin".into(),
            runtime: None,
        },
        seed,
        None,
        &CancellationToken::new(),
    )
}

fn serve(body: &'static [u8]) -> (String, thread::JoinHandle<()>) {
    serve_with_interval(body, Duration::ZERO)
}

fn serve_with_interval(
    body: &'static [u8],
    interval: Duration,
) -> (String, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("listen");
    let url = format!(
        "http://{}/model.bin",
        listener.local_addr().expect("address")
    );
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept");
        let mut request = Vec::new();
        while !request.ends_with(b"\r\n\r\n") {
            let mut byte = [0];
            stream.read_exact(&mut byte).expect("read request");
            request.push(byte[0]);
        }
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .expect("write headers");
        for byte in body.chunks(1) {
            thread::sleep(interval);
            stream.write_all(byte).expect("write body");
        }
    });
    (url, server)
}

#[test]
fn a_streaming_download_can_outlast_the_read_timeout() {
    let directory = tempfile::tempdir().expect("cache");
    let body = b"slow model";
    // Ten bytes at 150 ms each exceed the one-second timeout in total.
    let (url, server) = serve_with_interval(body, Duration::from_millis(150));
    let pin = Pin {
        url,
        digest: &hex_digest(&Sha256::digest(body)),
        filename: "model.bin".into(),
        runtime: None,
    };
    let path = directory.path().join(&pin.filename);
    download(
        &path,
        &pin,
        None,
        &CancellationToken::new(),
        Duration::from_secs(1),
    )
    .expect("verify the entire slow response");
    server.join().expect("slow response");
    assert_eq!(fs::read(path).expect("read model"), body);
}

// Keep the connection open until the client cancels or times out.
fn stalled_response(
    prefix: &'static [u8],
    stop: Option<CancellationToken>,
) -> (Pin<'static>, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("listen");
    let url = format!(
        "http://{}/model.bin",
        listener.local_addr().expect("address")
    );
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept");
        let mut request = [0; 1024];
        assert!(stream.read(&mut request).expect("read request") > 0);
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("set deadline");
        stream.write_all(prefix).expect("partial response");
        if let Some(cancel) = stop {
            cancel.cancel();
        }
        if let Err(error) = stream.read_to_end(&mut Vec::new()) {
            assert_eq!(error.kind(), io::ErrorKind::ConnectionReset, "{error}");
        }
    });
    (
        Pin {
            url,
            digest: "unused",
            filename: "model.bin".into(),
            runtime: None,
        },
        server,
    )
}

#[test]
fn cancellation_interrupts_a_stalled_response_and_removes_the_stage() {
    let directory = tempfile::tempdir().expect("cache");
    let cancel = CancellationToken::new();
    let (pin, server) = stalled_response(b"", Some(cancel.clone()));
    let error = acquire(directory.path(), "v1", &pin, None, None, &cancel)
        .expect_err("cancelled before headers");
    server.join().expect("client disconnected");
    assert!(matches!(error, AssetError::Cancelled), "{error}");
    assert_eq!(directory.path().read_dir().expect("list cache").count(), 0);
}

#[test]
fn stalled_headers_are_reported_as_a_download_timeout() {
    assert_download_timeout(b"");
}

#[test]
fn stalled_body_is_reported_as_a_download_timeout() {
    assert_download_timeout(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\na");
}

fn assert_download_timeout(prefix: &'static [u8]) {
    let directory = tempfile::tempdir().expect("cache");
    let (pin, server) = stalled_response(prefix, None);
    let path = directory.path().join(&pin.filename);
    let error = download(
        &path,
        &pin,
        None,
        &CancellationToken::new(),
        Duration::from_secs(1),
    )
    .expect_err("stalled response");
    server.join().expect("client disconnected");
    assert_eq!(crate::Error::from(error).code, crate::ErrorCode::Timeout);
}

#[test]
fn verified_upgrade_preserves_the_previous_version() {
    let directory = tempfile::tempdir().expect("cache");
    let root = directory.path();
    let original = b"original model";
    let next = b"upgraded model";
    let original_pin = hex_digest(&Sha256::digest(original));
    let next_pin = hex_digest(&Sha256::digest(next));

    let (url, server) = serve(original);
    let first = acquire_file(root, "v1", &url, &original_pin, None).expect("install v1");
    server.join().expect("first response");

    let (url, server) = serve(b"corrupt model");
    let result = acquire_file(root, "v2", &url, &next_pin, None);
    assert!(
        matches!(result, Err(AssetError::Digest { .. })),
        "{result:?}"
    );
    server.join().expect("corrupt response");
    assert!(!root.join("v2").exists());

    let (url, server) = serve(next);
    let second = acquire_file(root, "v2", &url, &next_pin, None).expect("install v2 after retry");
    server.join().expect("second response");
    assert_eq!(fs::read(&first).expect("first version remains"), original);
    assert_eq!(fs::read(&second).expect("read upgraded model"), next);
    assert_eq!(
        acquire_file(root, "v2", &url, &next_pin, None).expect("reuse without network"),
        second
    );

    fs::write(second, original).expect("corrupt cached model");
    let result = acquire_file(root, "v2", &url, &next_pin, None);
    assert!(
        matches!(result, Err(AssetError::Digest { .. })),
        "{result:?}"
    );
}

#[test]
fn concurrent_installers_reuse_one_verified_publication() {
    let directory = tempfile::tempdir().expect("cache");
    let cache = directory.path();
    let seed = cache.join("seed.bin");
    let bytes = b"same pinned model";
    fs::write(&seed, bytes).expect("write seed");
    let digest = hex_digest(&Sha256::digest(bytes));
    thread::scope(|scope| {
        let install = || acquire_file(cache, "v1", "", &digest, Some(&seed)).expect("seed install");
        let first = scope.spawn(install);
        let second = scope.spawn(install);
        let path = first.join().expect("first installer");
        assert_eq!(path, second.join().expect("second installer"));
        assert_eq!(fs::read(path).expect("read installed model"), bytes);
    });
}

#[test]
fn a_cancelled_install_does_not_publish() {
    let cache = tempfile::tempdir().expect("cache");
    let cancel = CancellationToken::new();
    cancel.cancel();
    let pin = Pin {
        url: String::new(),
        digest: "",
        filename: "model.bin".into(),
        runtime: None,
    };
    let error = acquire(cache.path(), "v1", &pin, None, None, &cancel).expect_err("cancelled");
    assert!(matches!(error, AssetError::Cancelled));
    assert_eq!(
        fs::read_dir(cache.path()).expect("cache directory").count(),
        0
    );
}

fn runtime_zip(path: &Path, library: &str) -> String {
    write_zip(path, &[(library, b"runtime"), ("ggml.dll", b"dependency")])
}

fn write_zip(path: &Path, entries: &[(&str, &[u8])]) -> String {
    let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
    for &(name, data) in entries {
        zip.start_file(name, zip::write::SimpleFileOptions::default())
            .expect("start zip entry");
        zip.write_all(data).expect("write zip entry");
    }
    let file = zip.finish().expect("complete zip").into_inner();
    fs::write(path, &file).expect("write archive");
    hex_digest(&Sha256::digest(&file))
}

#[test]
fn reject_escaped_entries_and_tampered_runtime_dependencies() {
    let cache = tempfile::tempdir().expect("cache");
    let seed = cache.path().join("seed.zip");
    let runtime = |version, digest| {
        acquire(
            cache.path(),
            version,
            &Pin {
                url: String::new(),
                digest,
                filename: "runtime.zip".into(),
                runtime: Some(Runtime::WindowsCuda),
            },
            Some(&seed),
            None,
            &CancellationToken::new(),
        )
    };

    let digest = runtime_zip(&seed, "../whisper.dll");
    let error = runtime("v1", &digest).expect_err("escaped entry");
    assert!(matches!(error, AssetError::InvalidEntry(_)), "{error}");
    assert!(!cache.path().join("v1").exists());

    let digest = runtime_zip(&seed, "whisper.dll");
    let library = runtime("v2", &digest).expect("install runtime");
    assert_eq!(fs::read(&library).expect("read library"), b"runtime");
    assert_eq!(runtime("v2", &digest).expect("verify all files"), library);

    fs::write(library.with_file_name("ggml.dll"), b"tampered").expect("overwrite dependency");
    let error = runtime("v2", &digest).expect_err("tampered runtime");
    assert!(matches!(error, AssetError::Digest { .. }), "{error}");
}

#[test]
fn cpu_upgrades_verify_every_loader_name_and_preserve_other_backends() {
    check_cpu_upgrade(
        Runtime::WindowsX86,
        Runtime::WindowsCuda,
        "ggml-base.dll",
        &["ggml-cpu.dll"],
    );
    check_cpu_upgrade(
        Runtime::MacArm,
        Runtime::MacX86,
        "libggml-metal.0.dylib",
        &[
            "libggml-cpu.0.dylib",
            "libggml-cpu.dylib",
            "libggml-cpu.0.20.2.dylib",
        ],
    );
    check_cpu_upgrade(
        Runtime::LinuxX86,
        Runtime::LinuxCuda,
        "libggml-base.so.0",
        &[
            "libggml-cpu.so.0",
            "libggml-cpu.so",
            "libggml-cpu.so.0.20.2",
        ],
    );
}

fn check_cpu_upgrade(runtime: Runtime, unchanged: Runtime, dependency: &str, names: &[&str]) {
    let cache = tempfile::tempdir().expect("cache");
    let seed = cache.path().join("release.zip");
    let mut files: Vec<(&str, &[u8])> =
        vec![(runtime.library_name(), b"runtime"), (dependency, b"base")];
    files.extend(names.iter().map(|&name| (name, b"stock".as_slice())));
    let digest = write_zip(&seed, &files);
    // Mimic an archive-only cache key from the previous release. A bad
    // extracted file there must neither be reused nor overwritten.
    let previous = cache.path().join(&digest);
    fs::create_dir_all(previous.join("lib")).expect("old installation");
    let archive = previous.join(runtime.archive_name());
    fs::rename(&seed, &archive).expect("old archive");
    let old_cpu = previous.join("lib").join(names[0]);
    fs::write(&old_cpu, b"stale").expect("old CPU library");
    let install = |runtime: Runtime| {
        acquire(
            cache.path(),
            &runtime.cache_version(),
            &Pin {
                digest: &digest,
                url: String::new(),
                ..runtime.pin()
            },
            (runtime == unchanged).then_some(archive.as_path()),
            None,
            &CancellationToken::new(),
        )
    };
    let cpu = runtime.cpu_library().expect("bundled backend");
    assert!(runtime.cache_version().contains(cpu.digest));
    let main = install(runtime).expect("offline upgrade");
    assert_eq!(fs::read(old_cpu).expect("old version preserved"), b"stale");
    assert_eq!(install(runtime).expect("verify CPU"), main);
    assert_eq!(fs::read(&main).expect("whisper"), b"runtime");
    assert_eq!(
        fs::read(main.with_file_name(dependency)).expect("base"),
        b"base"
    );

    assert_eq!(unchanged.cache_version(), unchanged.sha256());
    let other = install(unchanged).expect("other runtime");
    for name in names {
        let path = main.with_file_name(name);
        assert_eq!(fs::read(&path).expect("optimized"), cpu.bytes);
        assert_eq!(
            fs::read(other.with_file_name(name)).expect("stock CPU"),
            b"stock"
        );
        fs::write(&path, b"stock").expect("downgrade one dependency");
        assert!(matches!(install(runtime), Err(AssetError::Digest { .. })));
        fs::write(path, cpu.bytes).expect("restore dependency");
    }

    // A fresh install of the first optimized runtime has only a two-digest
    // cache key. It must also be a usable offline source for a new CPU pin.
    let earlier = cache.path().join(format!("{digest}-{}", "a".repeat(64)));
    fs::rename(&previous, &earlier).expect("move previous cache");
    let next = format!("{digest}-{}", "b".repeat(64));
    let upgraded = acquire(
        cache.path(),
        &next,
        &Pin {
            digest: &digest,
            url: String::new(),
            ..runtime.pin()
        },
        None,
        None,
        &CancellationToken::new(),
    )
    .expect("offline CPU revision");
    assert_eq!(
        fs::read(upgraded.with_file_name(names[0])).expect("new CPU"),
        cpu.bytes
    );
    assert_eq!(
        fs::read(earlier.join("lib").join(names[0])).expect("previous CPU"),
        b"stale"
    );
}

#[test]
fn cpu_install_requires_the_pinned_backend() {
    let cache = tempfile::tempdir().expect("cache");
    let seed = cache.path().join("release.zip");
    let digest = runtime_zip(&seed, "libwhisper.so");
    let pin = Pin {
        digest: &digest,
        ..Runtime::LinuxX86.pin()
    };
    let result = acquire(
        cache.path(),
        "version",
        &pin,
        Some(&seed),
        None,
        &CancellationToken::new(),
    );
    assert!(matches!(result, Err(AssetError::InvalidEntry(_))));
    assert!(!cache.path().join("version").exists());
}

#[test]
fn offline_lookup_distinguishes_absent_incomplete_and_corrupt_models() {
    use crate::{AssetStore, ErrorCode, Model};

    let dir = tempfile::tempdir().expect("cache");
    let store = AssetStore::new(dir.path());
    let model = Model::Silero;
    let cancel = CancellationToken::new();
    let lookup = || store.cached_model(model, &cancel);
    assert_eq!(lookup().expect("empty cache"), None);
    assert!(!dir.path().join("models").exists());

    let release = dir
        .path()
        .join("models")
        .join(model.name())
        .join(model.cache_version());
    fs::create_dir_all(&release).expect("make incomplete installation");
    assert_eq!(
        lookup().expect_err("missing model file").code,
        ErrorCode::Io
    );
    let path = release.join(model.filename());
    fs::write(&path, b"damaged").expect("write invalid model");
    assert_eq!(
        lookup().expect_err("bad digest").code,
        ErrorCode::MalformedResponse
    );
    assert_eq!(fs::read(path).expect("original file"), b"damaged");

    cancel.cancel();
    assert_eq!(lookup().expect_err("cancelled").code, ErrorCode::Canceled);
}

#[cfg(unix)]
#[test]
fn offline_lookup_rejects_symlinked_parents_and_releases() {
    use crate::{AssetStore, ErrorCode, Model};
    use std::os::unix::fs::symlink;

    let cache = tempfile::tempdir().expect("cache");
    let outside = tempfile::tempdir().expect("outside cache");
    let store = AssetStore::new(cache.path());
    let model = Model::Silero;
    let cancel = CancellationToken::new();
    let lookup = || store.cached_model(model, &cancel);
    let parent = cache.path().join("models").join(model.name());
    fs::create_dir(parent.parent().expect("models")).expect("create models");
    symlink(outside.path(), &parent).expect("link parent");
    assert_eq!(
        lookup().expect_err("linked parent").code,
        ErrorCode::InvalidPath
    );

    fs::remove_file(&parent).expect("unlink parent");
    fs::create_dir(&parent).expect("create parent");
    symlink(outside.path(), parent.join(model.cache_version())).expect("link release");
    assert_eq!(
        lookup().expect_err("linked release").code,
        ErrorCode::InvalidPath
    );
}
