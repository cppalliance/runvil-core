//! Unit tests for proving that a gateway discovery file names a live Gateway,
//! including the one-connection health and bearer probe.

use std::net::TcpListener;
use std::sync::mpsc;

use super::*;

/// The 100 ms attempt budget that connection-probe tests give one probe
/// attempt, so a stalled attempt ends quickly.
const SHORT_ATTEMPT_TIMEOUT: Duration = Duration::from_millis(100);

/// [`prove_live`] against a caller-named process image, so tests can run the
/// full proof from a test binary, which is never named `runvil-gateway`.
fn prove_live_named(file: DiscoveryFile, image_name: &str) -> Result<DiscoveryFile, StaleReason> {
    prove_live_before(file, image_name, Instant::now() + LIVENESS_BUDGET)
}

/// Performs one proof with the default budget, and lets unit tests observe
/// the process and the network deterministically.
fn prove_with(
    file: DiscoveryFile,
    image_name: &str,
    observe_process: impl FnMut(u32) -> Option<ProcessIdentity>,
    prove_connection: impl FnOnce(&str, &str, Instant) -> ConnectionProbe,
) -> Result<DiscoveryFile, StaleReason> {
    prove_before_with(
        file,
        image_name,
        Instant::now() + LIVENESS_BUDGET,
        observe_process,
        prove_connection,
    )
}

/// Proves that one address is healthy and accepts the presented bearer.
/// Both requests use one TCP connection, so authority cannot come from a
/// listener that replaced the endpoint after the health response.
fn probe_connection(
    address: &str,
    bearer_path: &str,
    bearer: &str,
    health_budget: Duration,
) -> ConnectionProbe {
    probe_connection_until(address, bearer_path, bearer, Instant::now() + health_budget)
}

/// The test process's own image name, so the pid and image checks
/// pass and the test reaches the probe under test.
fn own_image_name() -> String {
    std::env::current_exe()
        .expect("current exe")
        .file_name()
        .expect("the exe has a file name")
        .to_string_lossy()
        .into_owned()
}

/// A gateway discovery file pointing at the test process itself.
fn live_file(port: u16, api_key: &str) -> DiscoveryFile {
    DiscoveryFile {
        port,
        api_key: api_key.to_owned(),
        pid: std::process::id(),
        epoch: 1_778_000_000,
        version: "0.2.0".to_owned(),
        started_at: "2026-05-05T12:00:00Z".to_owned(),
    }
}

/// A pid guaranteed dead: a short-lived child, reaped and dropped so
/// no handle keeps the process object alive.
fn dead_pid() -> u32 {
    let mut child = std::process::Command::new(std::env::current_exe().expect("current exe"))
        .arg("--list")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn a short-lived child");
    let pid = child.id();
    child.wait().expect("the child exits");
    drop(child);
    pid
}

/// A fixture gateway: answers `GET /health` with 200 and the key
/// probe with 200 only when the bearer matches `expected_key`.
fn fixture_gateway(expected_key: &'static str) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind fixture");
    let port = listener.local_addr().expect("fixture address").port();
    std::thread::spawn(move || {
        while let Ok((mut stream, _)) = listener.accept() {
            for _ in 0..2 {
                let mut buffer = [0_u8; 1024];
                // lint-allow(swallowed-error): peer closing socket ends fixture connection cleanly
                let Ok(read) = stream.read(&mut buffer) else {
                    break;
                };
                let request = String::from_utf8_lossy(&buffer[..read]);
                let accepted = request.starts_with("GET /health ")
                    || request.contains(&format!("Authorization: Bearer {expected_key}\r\n"));
                let response = if accepted {
                    &b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}"[..]
                } else {
                    &b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n"[..]
                };
                if stream.write_all(response).is_err() {
                    break;
                }
            }
        }
    });
    port
}

/// Binds one loopback TCP listener, reads one request on a background
/// thread, runs `respond` on the accepted socket, and returns its address.
fn spawn_scripted_tcp(respond: impl FnOnce(&mut std::net::TcpStream) + Send + 'static) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind scripted tcp fixture");
    let address = listener
        .local_addr()
        .expect("scripted tcp fixture address")
        .to_string();
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept scripted probe");
        let mut request = [0_u8; 1024];
        let _ = stream.read(&mut request);
        respond(&mut stream);
    });
    address
}

type StaleCase = (
    &'static str,
    fn(&mut DiscoveryFile),
    Option<&'static str>,
    StaleReason,
);

const STALE_CASES: &[StaleCase] = &[
    (
        "wrong image",
        |_| {},
        Some("not-the-test-binary"),
        StaleReason::ImageMismatch,
    ),
    ("dead pid", |_| {}, None, StaleReason::ProcessDead),
    (
        "zero epoch",
        |f| f.epoch = 0,
        None,
        StaleReason::BootIdentityInvalid,
    ),
    (
        "empty started_at",
        |f| f.started_at.clear(),
        None,
        StaleReason::BootIdentityInvalid,
    ),
    (
        "blank started_at",
        |f| f.started_at = "  \t\n ".to_owned(),
        None,
        StaleReason::BootIdentityInvalid,
    ),
    ("port zero", |f| f.port = 0, None, StaleReason::Invalid),
    ("pid zero", |f| f.pid = 0, None, StaleReason::Invalid),
    ("failed health", |_| {}, None, StaleReason::HealthFailed),
    (
        "rejected bearer",
        |f| f.api_key = "rejected".to_owned(),
        None,
        StaleReason::KeyRejected,
    ),
];

#[test]
fn stale_discovery_files_fail_with_their_expected_reason() {
    let own = own_image_name();
    let dead = dead_pid();
    let rejected_port = fixture_gateway("accepted");
    for &(label, mutate, image_override, expected) in STALE_CASES {
        let port = if expected == StaleReason::KeyRejected {
            rejected_port
        } else {
            1
        };
        let mut file = live_file(port, "key");
        mutate(&mut file);
        if expected == StaleReason::ProcessDead {
            file.pid = dead;
        }
        let image = image_override.unwrap_or(&own);
        assert_eq!(prove_live_named(file, image), Err(expected), "{label}");
    }
}

#[test]
fn an_absolute_validation_deadline_bounds_a_slow_owner() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind slow owner");
    let port = listener.local_addr().expect("slow owner address").port();
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept validation");
        let mut request = [0_u8; 1024];
        let _ = stream.read(&mut request);
        std::thread::sleep(Duration::from_secs(1));
    });
    let timeout = Duration::from_millis(100);
    let started = Instant::now();

    let result = prove_live_before(live_file(port, "key"), &own_image_name(), started + timeout);

    assert_eq!(result, Err(StaleReason::HealthFailed));
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "the caller's deadline caps the real network proof"
    );
}

#[test]
fn debug_output_never_contains_the_bearer() {
    let secret = "capability-secret";
    let port = fixture_gateway(secret);
    let mut raw = live_file(port, secret);
    raw.version = format!("version-{secret}\r\n");
    raw.started_at = format!("started-{secret}\t");
    let proven = prove_live_named(raw, &own_image_name()).expect("the connection validates");

    let debug = format!("{proven:?}");
    assert!(!debug.contains(secret), "debug output redacts the bearer");
    assert!(
        !debug.contains(['\r', '\n', '\t']),
        "untrusted metadata cannot inject debug output"
    );
    assert!(debug.contains(&port.to_string()), "the endpoint is visible");
}

#[test]
fn a_process_boot_change_during_the_network_proof_is_rejected() {
    let image = std::path::PathBuf::from(own_image_name());
    let before = ProcessIdentity::new(image.clone(), 41);
    let after = ProcessIdentity::new(image, 42);
    let mut observations = [Some(before), Some(after)].into_iter();

    assert_eq!(
        prove_with(
            live_file(8081, "key"),
            &own_image_name(),
            |_| observations.next().flatten(),
            |_, _, _| ConnectionProbe::Accepted,
        ),
        Err(StaleReason::ProcessChanged),
        "a reused pid cannot complete a mixed proof"
    );
}

#[test]
fn validation_errors_never_contain_the_bearer_or_metadata() {
    let secret = "capability-secret";
    let mut raw = live_file(8081, secret);
    raw.version = format!("version-{secret}\r\n");
    raw.started_at = format!("started-{secret}\t");
    let image = std::path::PathBuf::from(own_image_name());
    let identity = ProcessIdentity::new(image, 41);
    let error = prove_with(
        raw,
        &own_image_name(),
        |_| Some(identity.clone()),
        |_, _, _| ConnectionProbe::KeyRejected,
    )
    .expect_err("the bearer is rejected");

    let debug = format!("{error:?}");
    let display = format!("{error}");
    for rendered in [debug, display] {
        assert!(!rendered.contains(secret), "errors redact the bearer");
        assert!(
            !rendered.contains(['\r', '\n', '\t']),
            "untrusted metadata cannot inject errors"
        );
    }
}

#[test]
fn an_alive_pid_with_a_foreign_image_is_stale() {
    // The test binary is never named runvil-gateway, so the real
    // image name must reject the test process's own pid.
    assert_eq!(
        prove_live(live_file(1, "key")),
        Err(StaleReason::ImageMismatch)
    );
}

#[test]
fn a_transiently_silent_health_endpoint_is_not_stale() {
    // The first probe connection is hung up without a response; only
    // a retried probe learns the gateway is live.
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind fixture");
    let port = listener.local_addr().expect("fixture address").port();
    std::thread::spawn(move || {
        let mut first = true;
        while let Ok((mut stream, _)) = listener.accept() {
            if std::mem::take(&mut first) {
                drop(stream);
                continue;
            }
            for _ in 0..2 {
                let mut buffer = [0u8; 1024];
                if stream.read(&mut buffer).is_err() {
                    break;
                }
                if stream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}")
                    .is_err()
                {
                    break;
                }
            }
        }
    });
    let file = live_file(port, "key");

    assert_eq!(
        prove_live_named(file.clone(), &own_image_name()),
        Ok(file),
        "one dropped probe must not reject a live gateway"
    );
}

#[test]
fn a_fully_live_file_proves_live() {
    let port = fixture_gateway("right");
    let file = live_file(port, "right");

    assert_eq!(prove_live_named(file.clone(), &own_image_name()), Ok(file));
}

#[test]
fn the_probe_sends_the_bound_address_as_host() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind recording server");
    let address = listener.local_addr().expect("recording server address");
    let (requests, received) = mpsc::channel();
    std::thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            for _ in 0..2 {
                let mut buffer = [0u8; 1024];
                let Ok(read) = stream.read(&mut buffer) else {
                    break;
                };
                let _ = requests.send(String::from_utf8_lossy(&buffer[..read]).into_owned());
                if stream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}")
                    .is_err()
                {
                    break;
                }
            }
        }
    });
    assert_eq!(
        probe_connection(
            &address.to_string(),
            "/v1/models",
            "key",
            Duration::from_secs(5)
        ),
        ConnectionProbe::Accepted,
        "the stub answers 200 to both requests"
    );
    for _ in 0..2 {
        let request = received
            .recv_timeout(Duration::from_secs(5))
            .expect("the probe's request arrived");
        assert!(
            request.contains(&format!("Host: {address}\r\n")),
            "the Host header is the bound address, not localhost: {request:?}"
        );
    }
}

#[test]
fn connection_proof_cannot_mix_health_and_bearer_across_endpoints() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind replacement fixture");
    let address = listener
        .local_addr()
        .expect("replacement fixture address")
        .to_string();
    let (accepted, received) = mpsc::channel();
    let handle = std::thread::spawn(move || {
        let (mut health, _) = listener.accept().expect("accept health probe");
        let mut buffer = [0_u8; 1024];
        let read = health.read(&mut buffer).expect("read health probe");
        assert!(
            String::from_utf8_lossy(&buffer[..read]).starts_with("GET /health "),
            "the first endpoint receives health"
        );
        health
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}")
            .expect("answer health");
        drop(health);

        listener
            .set_nonblocking(true)
            .expect("make replacement observation bounded");
        let deadline = Instant::now() + Duration::from_millis(500);
        let mut connection_count = 1;
        while Instant::now() < deadline {
            match listener.accept() {
                Ok((mut bearer, _)) => {
                    connection_count += 1;
                    let read = bearer.read(&mut buffer).expect("read bearer probe");
                    assert!(
                        String::from_utf8_lossy(&buffer[..read])
                            .contains("Authorization: Bearer accepted\r\n"),
                        "the replacement endpoint accepts the bearer"
                    );
                    bearer
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}")
                        .expect("answer bearer");
                    break;
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(error) => panic!("observe replacement connection: {error}"),
            }
        }
        accepted
            .send(connection_count)
            .expect("report accepted connections");
    });

    assert_eq!(
        probe_connection(
            &address,
            "/v1/models",
            "accepted",
            Duration::from_millis(250)
        ),
        ConnectionProbe::HealthFailed,
        "one capability cannot combine health from one socket with authority from another"
    );
    assert_eq!(
        received
            .recv_timeout(Duration::from_secs(2))
            .expect("fixture reports its connection count"),
        1,
        "validation never reconnects after health succeeds"
    );
    handle
        .join()
        .expect("fixture thread finished without panicking");
}

#[test]
fn a_real_connect_attempt_obeys_one_absolute_deadline() {
    let started = Instant::now();
    let result = probe_connection_once(
        "192.0.2.1:9",
        "/v1/models",
        "key",
        Instant::now() + Duration::from_millis(100),
    );

    assert_eq!(result, ConnectionAttempt::HealthFailed);
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "connect_timeout bounds a stalled or unreachable route"
    );
}

#[test]
fn slow_drip_response_head_cannot_refresh_the_attempt_budget() {
    let address = spawn_scripted_tcp(|stream| {
        for byte in b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}" {
            if stream.write_all(&[*byte]).is_err() {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    });

    let started = Instant::now();
    let result = probe_connection_once(
        &address,
        "/v1/models",
        "key",
        Instant::now() + SHORT_ATTEMPT_TIMEOUT,
    );

    assert_eq!(result, ConnectionAttempt::HealthFailed);
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "one absolute deadline bounds a slow-drip response head"
    );
}

#[test]
fn slow_drip_response_body_cannot_refresh_the_attempt_budget() {
    let address = spawn_scripted_tcp(|stream| {
        if stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 16\r\n\r\n")
            .is_err()
        {
            return;
        }
        for byte in b"0123456789abcdef" {
            if stream.write_all(&[*byte]).is_err() {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    });

    let started = Instant::now();
    let result = probe_connection_once(
        &address,
        "/v1/models",
        "key",
        Instant::now() + SHORT_ATTEMPT_TIMEOUT,
    );

    assert_eq!(result, ConnectionAttempt::HealthFailed);
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "one absolute deadline bounds a slow-drip response body"
    );
}

#[test]
fn an_unbounded_declared_body_is_rejected_without_draining() {
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
        RESPONSE_BODY_LIMIT + 1
    );
    let address = spawn_scripted_tcp(move |stream| {
        if stream.write_all(response.as_bytes()).is_ok() {
            std::thread::sleep(Duration::from_secs(1));
        }
    });

    let started = Instant::now();
    let result = probe_connection_once(
        &address,
        "/v1/models",
        "key",
        Instant::now() + SHORT_ATTEMPT_TIMEOUT,
    );

    assert_eq!(result, ConnectionAttempt::HealthFailed);
    assert!(
        started.elapsed() < Duration::from_millis(250),
        "an oversized declared body is rejected before its bytes arrive"
    );
}
