//! Liveness and raw loopback health/key probing: proving that a `gateway.json`
//! names a live, authorized Gateway.
//!
//! A file is live when one OS process boot with a `runvil-gateway` image is
//! unchanged across a same-socket health and bearer proof, and the file
//! includes a boot identity. Anything else is stale: the process that wrote
//! the file may have died, and its pid may now belong to another program.
//! The proof is a point in time. It does not say the Gateway stays up after
//! it returns. Nothing here deletes the file.
//!
//! The health and key probe speaks raw loopback HTTP/1.x over
//! `std::net::TcpStream`, enough to read a status line, with no HTTP client
//! dependency. The `Host` header is the bound loopback address, matching the
//! Gateway's loopback `Host` allowlist.

#[cfg(not(windows))]
use std::ffi::OsStr;
use std::io::{Read, Write as _};
use std::net::{SocketAddr, TcpStream};
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use super::DiscoveryFile;
use super::sys::{ProcessIdentity, process_identity};

/// The image file name a live Gateway process must have.
#[cfg(windows)]
const GATEWAY_IMAGE_NAME: &str = "runvil-gateway.exe";
/// The image file name a live Gateway process must have.
#[cfg(not(windows))]
const GATEWAY_IMAGE_NAME: &str = "runvil-gateway";

/// The bearer-gated route used to prove the presented key is accepted.
const KEY_PROBE_PATH: &str = "/v1/models";

/// Budget for proving health without rejecting one transient failure.
const LIVENESS_BUDGET: Duration = Duration::from_secs(2);

/// Delay between probes while the server comes up.
const RETRY_INTERVAL: Duration = Duration::from_millis(25);

/// Per-attempt connect and read timeout, so one hung attempt cannot eat
/// the whole budget.
const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(2);

/// Maximum accepted response head for the two-request validation proof.
const RESPONSE_HEAD_LIMIT: usize = 16 * 1024;
/// Maximum body drained between the health and bearer responses.
const RESPONSE_BODY_LIMIT: usize = 64 * 1024;

/// Why a gateway discovery file was judged stale.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub(crate) enum StaleReason {
    /// The file failed the static checks on its fields.
    #[error("the gateway discovery file is invalid")]
    Invalid,
    /// The pid is dead.
    #[error("the recorded gateway process is dead")]
    ProcessDead,
    /// The pid is alive but its image is not a `runvil-gateway`
    /// binary (a reused pid).
    #[error("the recorded pid belongs to another process image")]
    ImageMismatch,
    /// The gateway discovery file has no usable boot identity.
    #[error("the gateway discovery file has no usable boot identity")]
    BootIdentityInvalid,
    /// The pid changed process boot while validation was in progress.
    #[error("the recorded process identity changed during validation")]
    ProcessChanged,
    /// The health endpoint did not answer 200.
    #[error("the recorded gateway does not answer its health probe")]
    HealthFailed,
    /// The bearer key was rejected.
    #[error("the gateway discovery file bearer was rejected")]
    KeyRejected,
}

/// The combined readiness and authority proof for one connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConnectionProbe {
    /// Health answered and the bearer was accepted.
    Accepted,
    /// Health failed, including a bearer probe that became unreachable.
    HealthFailed,
    /// Health answered but the bearer was rejected.
    KeyRejected,
}

/// One coherent proof attempt over one TCP connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConnectionAttempt {
    Accepted,
    HealthFailed,
    KeyRejected,
    ProofInterrupted,
}

/// Proves that `file` names a live, authorized Gateway, and gives the file
/// back.
///
/// The proof checks the process image, the boot identity, the health
/// endpoint, and bearer acceptance. It observes the OS process boot
/// immediately before and after the one TCP connection that makes both
/// network checks. That closes the gap between the health answer and the
/// bearer answer, and it rejects pid reuse during that interval.
///
/// # Errors
/// Returns the first `StaleReason` that prevents the file from proving a
/// live, authorized Gateway boot.
pub(crate) fn prove_live(file: DiscoveryFile) -> Result<DiscoveryFile, StaleReason> {
    prove_live_before(file, GATEWAY_IMAGE_NAME, Instant::now() + LIVENESS_BUDGET)
}

/// The proof, with the network step bounded by an absolute `deadline`.
fn prove_live_before(
    file: DiscoveryFile,
    image_name: &str,
    deadline: Instant,
) -> Result<DiscoveryFile, StaleReason> {
    prove_before_with(
        file,
        image_name,
        deadline,
        process_identity,
        |address, bearer, deadline| {
            probe_connection_until(address, KEY_PROBE_PATH, bearer, deadline)
        },
    )
}

/// Production passes only the platform process observer and the shared
/// connection probe.
fn prove_before_with(
    file: DiscoveryFile,
    image_name: &str,
    deadline: Instant,
    mut observe_process: impl FnMut(u32) -> Option<ProcessIdentity>,
    prove_connection: impl FnOnce(&str, &str, Instant) -> ConnectionProbe,
) -> Result<DiscoveryFile, StaleReason> {
    if Instant::now() >= deadline {
        return Err(StaleReason::HealthFailed);
    }
    if file.validation_error().is_some() {
        return Err(StaleReason::Invalid);
    }
    let Some(before) = observe_process(file.pid) else {
        return Err(StaleReason::ProcessDead);
    };
    if !image_name_matches(&before.image, image_name) {
        return Err(StaleReason::ImageMismatch);
    }
    if !file.has_boot_identity() {
        return Err(StaleReason::BootIdentityInvalid);
    }
    if Instant::now() >= deadline {
        return Err(StaleReason::HealthFailed);
    }
    let address = format!("127.0.0.1:{}", file.port);
    match prove_connection(&address, &file.api_key, deadline) {
        ConnectionProbe::HealthFailed => return Err(StaleReason::HealthFailed),
        ConnectionProbe::KeyRejected => return Err(StaleReason::KeyRejected),
        ConnectionProbe::Accepted => {}
    }
    let Some(after) = observe_process(file.pid) else {
        return Err(StaleReason::ProcessChanged);
    };
    if before != after {
        return Err(StaleReason::ProcessChanged);
    }
    Ok(file)
}

fn image_name_matches(image: &Path, expected: &str) -> bool {
    let Some(name) = image.file_name() else {
        return false;
    };
    #[cfg(windows)]
    {
        name.to_string_lossy().eq_ignore_ascii_case(expected)
    }
    #[cfg(not(windows))]
    {
        name == OsStr::new(expected)
    }
}

/// Proves one connection within the caller's absolute deadline. A failed
/// health step is retried until the deadline, so one dropped connection
/// does not reject a Gateway that is coming up.
fn probe_connection_until(
    address: &str,
    bearer_path: &str,
    bearer: &str,
    deadline: Instant,
) -> ConnectionProbe {
    loop {
        let attempt_deadline = (Instant::now() + ATTEMPT_TIMEOUT).min(deadline);
        match probe_connection_once(address, bearer_path, bearer, attempt_deadline) {
            ConnectionAttempt::Accepted => return ConnectionProbe::Accepted,
            ConnectionAttempt::KeyRejected => return ConnectionProbe::KeyRejected,
            ConnectionAttempt::ProofInterrupted => return ConnectionProbe::HealthFailed,
            ConnectionAttempt::HealthFailed if Instant::now() >= deadline => {
                return ConnectionProbe::HealthFailed;
            }
            ConnectionAttempt::HealthFailed => thread::sleep(RETRY_INTERVAL),
        }
    }
}

/// Checks health and bearer acceptance over one socket. Once health has
/// succeeded, any socket loss fails the proof instead of reconnecting to a
/// potentially different endpoint.
fn probe_connection_once(
    address: &str,
    bearer_path: &str,
    bearer: &str,
    deadline: Instant,
) -> ConnectionAttempt {
    let Ok(socket) = address.parse::<SocketAddr>() else {
        return ConnectionAttempt::HealthFailed;
    };
    let Some(timeout) = remaining(deadline) else {
        return ConnectionAttempt::HealthFailed;
    };
    let Ok(mut stream) = TcpStream::connect_timeout(&socket, timeout) else {
        return ConnectionAttempt::HealthFailed;
    };
    if write_request(&mut stream, address, "/health", None, false, deadline).is_none() {
        return ConnectionAttempt::HealthFailed;
    }
    let Some(health_status) = read_framed_response_head(&mut stream, deadline) else {
        return ConnectionAttempt::HealthFailed;
    };
    if health_status != 200 {
        return ConnectionAttempt::HealthFailed;
    }
    if write_request(
        &mut stream,
        address,
        bearer_path,
        Some(bearer),
        true,
        deadline,
    )
    .is_none()
    {
        return ConnectionAttempt::ProofInterrupted;
    }
    let Some(bearer_status) = read_framed_response_head(&mut stream, deadline) else {
        return ConnectionAttempt::ProofInterrupted;
    };
    if (200..300).contains(&bearer_status) {
        ConnectionAttempt::Accepted
    } else {
        ConnectionAttempt::KeyRejected
    }
}

/// Applies the remaining absolute attempt budget to reads and writes.
fn configure_stream(stream: &TcpStream, deadline: Instant) -> Option<()> {
    let timeout = remaining(deadline)?;
    stream.set_read_timeout(Some(timeout)).ok()?;
    stream.set_write_timeout(Some(timeout)).ok()
}

fn remaining(deadline: Instant) -> Option<Duration> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|remaining| !remaining.is_zero())
}

/// Writes one GET request, retaining or closing the connection as directed.
fn write_request(
    stream: &mut TcpStream,
    address: &str,
    path: &str,
    bearer: Option<&str>,
    close: bool,
    deadline: Instant,
) -> Option<()> {
    let connection = if close { "close" } else { "keep-alive" };
    let mut request =
        format!("GET {path} HTTP/1.1\r\nHost: {address}\r\nConnection: {connection}\r\n");
    if let Some(key) = bearer {
        request.push_str("Authorization: Bearer ");
        request.push_str(key);
        request.push_str("\r\n");
    }
    request.push_str("\r\n");
    configure_stream(stream, deadline)?;
    // lint-allow(swallowed-error): socket write failure means the liveness probe failed
    stream.write_all(request.as_bytes()).ok()
}

/// Reads one response head, drains its fixed-length body so the next
/// response starts at a framing boundary on the same socket, and returns
/// its parsed status code (or `0` if the response was validly framed with
/// an unparseable status line).
fn read_framed_response_head(stream: &mut TcpStream, deadline: Instant) -> Option<u16> {
    let mut response = Vec::with_capacity(512);
    let header_end = loop {
        if let Some(end) = response.windows(4).position(|bytes| bytes == b"\r\n\r\n") {
            break end + 4;
        }
        if response.len() >= RESPONSE_HEAD_LIMIT {
            return None;
        }
        let mut buffer = [0_u8; 512];
        let available = RESPONSE_HEAD_LIMIT - response.len();
        let chunk = available.min(buffer.len());
        configure_stream(stream, deadline)?;
        let read = stream.read(&mut buffer[..chunk]).ok()?;
        if read == 0 {
            return None;
        }
        response.extend_from_slice(&buffer[..read]);
    };
    let (content_length, status) = {
        let head = String::from_utf8_lossy(&response[..header_end]);
        let status = head
            .split_whitespace()
            .nth(1)
            .and_then(|code| code.parse::<u16>().ok())
            .unwrap_or(0);
        (response_content_length(&head)?, status)
    };
    if content_length > RESPONSE_BODY_LIMIT {
        return None;
    }
    let body_already_read = response.len() - header_end;
    if body_already_read > content_length {
        return None;
    }
    if body_already_read < content_length {
        let mut remaining = content_length - body_already_read;
        let mut buffer = [0_u8; 512];
        while remaining > 0 {
            let chunk_len = remaining.min(buffer.len());
            configure_stream(stream, deadline)?;
            let read = stream.read(&mut buffer[..chunk_len]).ok()?;
            if read == 0 {
                return None;
            }
            remaining -= read;
        }
    }
    Some(status)
}

/// Parses a decimal Content-Length from a response head.
fn response_content_length(head: &str) -> Option<usize> {
    head.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.eq_ignore_ascii_case("content-length")
            .then(|| value.trim().parse().ok())
            .flatten()
    })
}

#[cfg(test)]
#[path = "liveness-tests.rs"]
mod tests;
