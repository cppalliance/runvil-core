//! Raw loopback HTTP/1.1 health probing and shutdown signaling over
//! `tokio::net::TcpStream`.

use std::io::ErrorKind;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpStream;

use crate::error::DaemonError;

const MAX_RESPONSE_BYTES: usize = 1024 * 1024;
const MAX_HEADER_BYTES: usize = 32 * 1024;
const READ_CHUNK_BYTES: usize = 4096;

/// Canonical loopback HTTP route path for authenticated graceful daemon
/// shutdown.
pub const ROUTE_SHUTDOWN: &str = "/runvil/v1/shutdown";

/// Canonical loopback HTTP route path for authenticated live credential and
/// configuration reload.
pub const ROUTE_RELOAD: &str = "/runvil/v1/reload";

/// JSON payload returned by the local daemon's `GET /health` endpoint.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HealthSnapshot {
    /// Health status string (typically `"ok"`).
    pub status: String,
    /// Package semantic version of the running daemon.
    pub version: String,
    /// Build fingerprint from [`crate::current_build_id`].
    pub build_id: String,
    /// OS process identifier of the running daemon.
    pub pid: u32,
    /// Count of in-flight jobs currently executing on the daemon.
    pub active_jobs: u64,
    /// Elapsed daemon uptime in seconds.
    pub uptime_secs: u64,
}

/// Probes `GET http://127.0.0.1:<port>/health` over a raw loopback TCP socket.
///
/// # Errors
///
/// Returns [`DaemonError::Timeout`] if the request exceeds `timeout`,
/// [`DaemonError::Io`] on socket I/O errors, [`DaemonError::Protocol`] if the
/// HTTP response is malformed or returns a non-200 status, or
/// [`DaemonError::Json`] if the response body is not a valid
/// [`HealthSnapshot`].
pub async fn probe_health(port: u16, timeout: Duration) -> Result<HealthSnapshot, DaemonError> {
    tokio::time::timeout(timeout, probe_health_inner(port))
        .await
        .map_err(|_| {
            DaemonError::Timeout(format!(
                "GET /health on 127.0.0.1:{port} timed out after {}ms",
                timeout.as_millis()
            ))
        })?
}

async fn probe_health_inner(port: u16) -> Result<HealthSnapshot, DaemonError> {
    let mut stream = TcpStream::connect(("127.0.0.1", port))
        .await
        .map_err(|err| {
            DaemonError::io_context(format!("connect GET /health to 127.0.0.1:{port}"), &err)
        })?;
    stream.set_nodelay(true).map_err(|err| {
        DaemonError::io_context(format!("configure socket for 127.0.0.1:{port}"), &err)
    })?;

    let request = format!(
        "GET /health HTTP/1.1\r\n\
         Host: 127.0.0.1:{port}\r\n\
         Accept: application/json\r\n\
         Connection: close\r\n\
         \r\n"
    );
    stream.write_all(request.as_bytes()).await.map_err(|err| {
        DaemonError::io_context(format!("write GET /health to 127.0.0.1:{port}"), &err)
    })?;
    stream.flush().await.map_err(|err| {
        DaemonError::io_context(format!("flush GET /health to 127.0.0.1:{port}"), &err)
    })?;

    let (status, body) = read_http_response(&mut stream, port).await?;
    if status != 200 {
        return Err(DaemonError::Protocol(format!(
            "GET /health returned HTTP {status}"
        )));
    }
    serde_json::from_slice(&body).map_err(DaemonError::Json)
}

/// Sends `POST http://127.0.0.1:<port>/runvil/v1/reload` with a bearer token.
///
/// Returns `Ok(true)` if the daemon reloaded its credentials and cleared
/// cached catalogs with a 2xx HTTP status, or `Ok(false)` if the port refused
/// the connection.
///
/// # Errors
///
/// Returns [`DaemonError::Protocol`] if `token` contains line breaks or the
/// HTTP response is malformed or non-2xx, [`DaemonError::Timeout`] if the
/// request exceeds `timeout`, or [`DaemonError::Io`] on unexpected socket
/// errors.
pub async fn request_reload(
    port: u16,
    token: &str,
    timeout: Duration,
) -> Result<bool, DaemonError> {
    if token.bytes().any(|b| b == b'\r' || b == b'\n') {
        return Err(DaemonError::Protocol(String::from(
            "reload bearer token must not contain CR or LF characters",
        )));
    }
    tokio::time::timeout(timeout, request_reload_inner(port, token))
        .await
        .map_err(|_| {
            DaemonError::Timeout(format!(
                "POST {ROUTE_RELOAD} on 127.0.0.1:{port} timed out after {}ms",
                timeout.as_millis()
            ))
        })?
}

async fn request_reload_inner(port: u16, token: &str) -> Result<bool, DaemonError> {
    let mut stream = match TcpStream::connect(("127.0.0.1", port)).await {
        Ok(stream) => stream,
        Err(err) if err.kind() == ErrorKind::ConnectionRefused => return Ok(false),
        Err(err) => {
            return Err(DaemonError::io_context(
                format!("connect POST {ROUTE_RELOAD} to 127.0.0.1:{port}"),
                &err,
            ));
        }
    };
    stream.set_nodelay(true).map_err(|err| {
        DaemonError::io_context(format!("configure socket for 127.0.0.1:{port}"), &err)
    })?;

    let request = format!(
        "POST {ROUTE_RELOAD} HTTP/1.1\r\n\
         Host: 127.0.0.1:{port}\r\n\
         Authorization: Bearer {token}\r\n\
         Content-Length: 0\r\n\
         Connection: close\r\n\
         \r\n"
    );
    stream.write_all(request.as_bytes()).await.map_err(|err| {
        DaemonError::io_context(
            format!("write POST {ROUTE_RELOAD} to 127.0.0.1:{port}"),
            &err,
        )
    })?;
    stream.flush().await.map_err(|err| {
        DaemonError::io_context(
            format!("flush POST {ROUTE_RELOAD} to 127.0.0.1:{port}"),
            &err,
        )
    })?;

    let (status, _body) = read_http_response(&mut stream, port).await?;
    if !(200..300).contains(&status) {
        return Err(DaemonError::Protocol(format!(
            "POST {ROUTE_RELOAD} returned HTTP {status}"
        )));
    }
    Ok(true)
}

/// Sends `POST http://127.0.0.1:<port>/runvil/v1/shutdown` with a bearer token.
///
/// Returns `Ok(true)` if the daemon accepted the shutdown with a 2xx HTTP
/// status, or `Ok(false)` if the port refused the connection.
///
/// # Errors
///
/// Returns [`DaemonError::Protocol`] if `token` contains line breaks or the
/// HTTP response is malformed or non-2xx, [`DaemonError::Timeout`] if the
/// request exceeds `timeout`, or [`DaemonError::Io`] on unexpected socket
/// errors.
pub async fn request_shutdown(
    port: u16,
    token: &str,
    timeout: Duration,
) -> Result<bool, DaemonError> {
    shutdown(port, token, timeout, Shutdown::Explicit).await
}

#[derive(Clone, Copy)]
pub(crate) enum Shutdown {
    Explicit,
    IfIdle,
}

pub(crate) async fn shutdown(
    port: u16,
    token: &str,
    timeout: Duration,
    mode: Shutdown,
) -> Result<bool, DaemonError> {
    if token.bytes().any(|b| b == b'\r' || b == b'\n') {
        return Err(DaemonError::Protocol(String::from(
            "shutdown bearer token must not contain CR or LF characters",
        )));
    }
    tokio::time::timeout(timeout, request_shutdown_inner(port, token, mode))
        .await
        .map_err(|_| {
            DaemonError::Timeout(format!(
                "POST {ROUTE_SHUTDOWN} on 127.0.0.1:{port} timed out after {}ms",
                timeout.as_millis()
            ))
        })?
}

async fn request_shutdown_inner(
    port: u16,
    token: &str,
    mode: Shutdown,
) -> Result<bool, DaemonError> {
    let mut stream = match TcpStream::connect(("127.0.0.1", port)).await {
        Ok(stream) => stream,
        Err(err) if err.kind() == ErrorKind::ConnectionRefused => return Ok(false),
        Err(err) => {
            return Err(DaemonError::io_context(
                format!("connect POST {ROUTE_SHUTDOWN} to 127.0.0.1:{port}"),
                &err,
            ));
        }
    };
    stream.set_nodelay(true).map_err(|err| {
        DaemonError::io_context(format!("configure socket for 127.0.0.1:{port}"), &err)
    })?;

    // Older daemons still get the client-side health check before replacement.
    let condition = match mode {
        Shutdown::Explicit => "",
        Shutdown::IfIdle => "X-Runvil-If-Idle: 1\r\n",
    };
    let request = format!(
        "POST {ROUTE_SHUTDOWN} HTTP/1.1\r\n\
         Host: 127.0.0.1:{port}\r\n\
         Authorization: Bearer {token}\r\n\
         {condition}Content-Length: 0\r\n\
         Connection: close\r\n\
         \r\n"
    );
    stream.write_all(request.as_bytes()).await.map_err(|err| {
        DaemonError::io_context(
            format!("write POST {ROUTE_SHUTDOWN} to 127.0.0.1:{port}"),
            &err,
        )
    })?;
    stream.flush().await.map_err(|err| {
        DaemonError::io_context(
            format!("flush POST {ROUTE_SHUTDOWN} to 127.0.0.1:{port}"),
            &err,
        )
    })?;

    let (status, _body) = read_http_response(&mut stream, port).await?;
    if status == 409 && matches!(mode, Shutdown::IfIdle) {
        return Err(DaemonError::Protocol(
            "daemon became busy; wait for active jobs to finish and retry".into(),
        ));
    }
    if !(200..300).contains(&status) {
        return Err(DaemonError::Protocol(format!(
            "POST {ROUTE_SHUTDOWN} returned HTTP {status}"
        )));
    }
    Ok(true)
}

struct ParsedHead {
    status: u16,
    content_length: Option<usize>,
    chunked: bool,
}

async fn read_http_response(
    stream: &mut TcpStream,
    port: u16,
) -> Result<(u16, Vec<u8>), DaemonError> {
    let mut buf = Vec::with_capacity(1024);
    let mut scratch = [0_u8; READ_CHUNK_BYTES];

    let header_end = loop {
        if let Some(pos) = find_crlf_crlf(&buf) {
            break pos;
        }
        if buf.len() >= MAX_HEADER_BYTES {
            return Err(DaemonError::Protocol(String::from(
                "HTTP response headers exceeded size limit",
            )));
        }
        let read = stream.read(&mut scratch).await.map_err(|err| {
            DaemonError::io_context(
                format!("read HTTP response headers from 127.0.0.1:{port}"),
                &err,
            )
        })?;
        if read == 0 {
            return Err(DaemonError::Protocol(String::from(
                "connection closed before HTTP response headers completed",
            )));
        }
        buf.extend_from_slice(&scratch[..read]);
    };

    let head = parse_http_head(&buf[..header_end])?;
    let mut body = buf.split_off(header_end + 4);

    if head.chunked {
        let decoded = read_chunked_body(stream, body, port).await?;
        return Ok((head.status, decoded));
    }

    if let Some(expected) = head.content_length {
        if expected > MAX_RESPONSE_BYTES {
            return Err(DaemonError::Protocol(format!(
                "HTTP response body length {expected} exceeds {MAX_RESPONSE_BYTES} bytes"
            )));
        }
        while body.len() < expected {
            let read = stream.read(&mut scratch).await.map_err(|err| {
                DaemonError::io_context(
                    format!("read HTTP response body from 127.0.0.1:{port}"),
                    &err,
                )
            })?;
            if read == 0 {
                return Err(DaemonError::Protocol(format!(
                    "truncated HTTP response body: expected {expected} bytes, got {}",
                    body.len()
                )));
            }
            body.extend_from_slice(&scratch[..read]);
        }
        body.truncate(expected);
        return Ok((head.status, body));
    }

    if head.status == 204 || head.status == 304 {
        body.clear();
        return Ok((head.status, body));
    }

    loop {
        if body.len() > MAX_RESPONSE_BYTES {
            return Err(DaemonError::Protocol(String::from(
                "HTTP response body exceeded size limit",
            )));
        }
        let read = stream.read(&mut scratch).await.map_err(|err| {
            DaemonError::io_context(
                format!("read HTTP response body from 127.0.0.1:{port}"),
                &err,
            )
        })?;
        if read == 0 {
            break;
        }
        body.extend_from_slice(&scratch[..read]);
    }
    Ok((head.status, body))
}

fn parse_http_head(raw: &[u8]) -> Result<ParsedHead, DaemonError> {
    let text = std::str::from_utf8(raw)
        .map_err(|_| DaemonError::Protocol(String::from("non-UTF-8 HTTP response headers")))?;
    let mut lines = text.split("\r\n");
    let status_line = lines
        .next()
        .ok_or_else(|| DaemonError::Protocol(String::from("empty HTTP status line")))?;

    let mut parts = status_line.split_ascii_whitespace();
    let version = parts
        .next()
        .ok_or_else(|| DaemonError::Protocol(format!("malformed status line `{status_line}`")))?;
    if !version.starts_with("HTTP/1.") {
        return Err(DaemonError::Protocol(format!(
            "unsupported HTTP version `{version}`"
        )));
    }
    let code_str = parts
        .next()
        .ok_or_else(|| DaemonError::Protocol(format!("missing status code in `{status_line}`")))?;
    let status: u16 = code_str
        .parse()
        .map_err(|_| DaemonError::Protocol(format!("invalid HTTP status code `{code_str}`")))?;
    if !(100..=599).contains(&status) {
        return Err(DaemonError::Protocol(format!(
            "out-of-range HTTP status code `{status}`"
        )));
    }

    let mut content_length = None;
    let mut chunked = false;

    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let trimmed = value.trim();
        if name.eq_ignore_ascii_case("content-length") {
            let parsed: usize = trimmed.parse().map_err(|_| {
                DaemonError::Protocol(format!("invalid Content-Length `{trimmed}`"))
            })?;
            if content_length.is_some_and(|prev| prev != parsed) {
                return Err(DaemonError::Protocol(String::from(
                    "conflicting Content-Length headers",
                )));
            }
            content_length = Some(parsed);
        } else if name.eq_ignore_ascii_case("transfer-encoding")
            && trimmed
                .split(',')
                .any(|token| token.trim().eq_ignore_ascii_case("chunked"))
        {
            chunked = true;
        }
    }

    Ok(ParsedHead {
        status,
        content_length,
        chunked,
    })
}

async fn read_chunked_body(
    stream: &mut TcpStream,
    mut raw: Vec<u8>,
    port: u16,
) -> Result<Vec<u8>, DaemonError> {
    let mut decoded = Vec::new();
    let mut cursor = 0_usize;
    let mut scratch = [0_u8; READ_CHUNK_BYTES];

    loop {
        let line_end = loop {
            if let Some(rel) = find_crlf(&raw[cursor..]) {
                break cursor + rel;
            }
            check_chunked_limit(&raw)?;
            if stream_read_into(stream, &mut raw, &mut scratch, port).await? == 0 {
                return Err(DaemonError::Protocol(String::from(
                    "unexpected EOF while reading chunk size",
                )));
            }
        };

        let size_line = std::str::from_utf8(&raw[cursor..line_end])
            .map_err(|_| DaemonError::Protocol(String::from("non-UTF-8 chunk size line")))?;
        let size_hex = size_line.split(';').next().unwrap_or("").trim();
        let chunk_len = usize::from_str_radix(size_hex, 16)
            .map_err(|_| DaemonError::Protocol(format!("invalid chunk size `{size_hex}`")))?;
        cursor = line_end + 2;

        if chunk_len == 0 {
            return Ok(decoded);
        }
        if decoded.len().saturating_add(chunk_len) > MAX_RESPONSE_BYTES {
            return Err(DaemonError::Protocol(String::from(
                "chunked HTTP response body exceeded size limit",
            )));
        }

        let needed = cursor
            .checked_add(chunk_len)
            .and_then(|end| end.checked_add(2))
            .ok_or_else(|| DaemonError::Protocol(String::from("chunk size overflow")))?;
        while raw.len() < needed {
            check_chunked_limit(&raw)?;
            if stream_read_into(stream, &mut raw, &mut scratch, port).await? == 0 {
                return Err(DaemonError::Protocol(String::from(
                    "unexpected EOF inside chunk payload",
                )));
            }
        }
        if &raw[cursor + chunk_len..cursor + chunk_len + 2] != b"\r\n" {
            return Err(DaemonError::Protocol(String::from(
                "missing CRLF after chunk payload",
            )));
        }
        decoded.extend_from_slice(&raw[cursor..cursor + chunk_len]);
        cursor += chunk_len + 2;
    }
}

fn check_chunked_limit(raw: &[u8]) -> Result<(), DaemonError> {
    if raw.len() > MAX_RESPONSE_BYTES {
        return Err(DaemonError::Protocol(String::from(
            "chunked HTTP response exceeded size limit",
        )));
    }
    Ok(())
}

async fn stream_read_into(
    stream: &mut TcpStream,
    buf: &mut Vec<u8>,
    scratch: &mut [u8],
    port: u16,
) -> Result<usize, DaemonError> {
    let read = stream.read(scratch).await.map_err(|err| {
        DaemonError::io_context(
            format!("read chunked HTTP response from 127.0.0.1:{port}"),
            &err,
        )
    })?;
    buf.extend_from_slice(&scratch[..read]);
    Ok(read)
}

fn find_crlf_crlf(bytes: &[u8]) -> Option<usize> {
    bytes.windows(4).position(|window| window == b"\r\n\r\n")
}

fn find_crlf(bytes: &[u8]) -> Option<usize> {
    bytes.windows(2).position(|window| window == b"\r\n")
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::net::TcpListener;

    use super::*;

    fn sample_health() -> HealthSnapshot {
        HealthSnapshot {
            status: String::from("ok"),
            version: String::from("0.2.0"),
            build_id: String::from("0.2.0-500-1700000000"),
            pid: 9876,
            active_jobs: 1,
            uptime_secs: 42,
        }
    }

    #[tokio::test]
    async fn probe_health_parses_content_length_and_chunked_responses() {
        let expected = sample_health();
        let body = serde_json::to_string(&expected).expect("serialize health");

        // Content-Length response.
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let body_clone = body.clone();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.expect("accept");
            let mut req = [0_u8; 1024];
            let n = sock.read(&mut req).await.expect("read req");
            let text = std::str::from_utf8(&req[..n]).expect("utf8 req");
            assert!(text.starts_with("GET /health HTTP/1.1\r\n"), "{text}");
            assert!(text.contains(&format!("Host: 127.0.0.1:{port}\r\n")));
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body_clone}",
                body_clone.len()
            );
            sock.write_all(resp.as_bytes()).await.expect("write resp");
        });

        let got = probe_health(port, Duration::from_secs(2))
            .await
            .expect("probe health");
        assert_eq!(got, expected);
        server.await.expect("server join");

        // Chunked response.
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind chunked");
        let port = listener.local_addr().expect("addr").port();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.expect("accept");
            let mut req = [0_u8; 1024];
            let _ = sock.read(&mut req).await.expect("read req");
            let mid = body.len() / 2;
            let chunk1 = &body[..mid];
            let chunk2 = &body[mid..];
            let resp = format!(
                "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n\
                 {:x}\r\n{chunk1}\r\n{:x}\r\n{chunk2}\r\n0\r\n\r\n",
                chunk1.len(),
                chunk2.len()
            );
            sock.write_all(resp.as_bytes()).await.expect("write resp");
        });

        let got = probe_health(port, Duration::from_secs(2))
            .await
            .expect("probe chunked");
        assert_eq!(got, expected);
        server.await.expect("server join");
    }

    #[tokio::test]
    async fn probe_health_reports_protocol_error_on_non_200_and_timeout_on_stall() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.expect("accept");
            let mut req = [0_u8; 512];
            let _ = sock.read(&mut req).await;
            let _ = sock
                .write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n")
                .await;
        });

        let err = probe_health(port, Duration::from_secs(2))
            .await
            .expect_err("non-200 must error");
        assert!(matches!(err, DaemonError::Protocol(_)), "{err:?}");
        server.await.expect("server join");

        // Stalled server triggers Timeout.
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind stall");
        let port = listener.local_addr().expect("addr").port();
        let _hold = tokio::spawn(async move {
            let (_sock, _) = listener.accept().await.expect("accept");
            tokio::time::sleep(Duration::from_secs(5)).await;
        });

        let err = probe_health(port, Duration::from_millis(80))
            .await
            .expect_err("stall must timeout");
        assert!(matches!(err, DaemonError::Timeout(_)), "{err:?}");
    }

    #[tokio::test]
    async fn request_shutdown_verifies_bearer_header_and_handles_status_codes() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();

        let server = tokio::spawn(async move {
            for expected_ok in [true, false] {
                let (mut sock, _) = listener.accept().await.expect("accept");
                let mut req = [0_u8; 1024];
                let n = sock.read(&mut req).await.expect("read req");
                let text = std::str::from_utf8(&req[..n]).expect("utf8 req");
                assert!(text.starts_with("POST /runvil/v1/shutdown HTTP/1.1\r\n"));
                assert!(text.contains(&format!("Host: 127.0.0.1:{port}\r\n")));
                let authorized = text.contains("Authorization: Bearer secret-tok\r\n");
                assert_eq!(authorized, expected_ok, "{text}");
                let resp = if authorized {
                    "HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n"
                } else {
                    "HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n"
                };
                sock.write_all(resp.as_bytes()).await.expect("write resp");
            }
        });

        let accepted = request_shutdown(port, "secret-tok", Duration::from_secs(2))
            .await
            .expect("authorized shutdown");
        assert!(accepted);

        let rejected = request_shutdown(port, "wrong-tok", Duration::from_secs(2))
            .await
            .expect_err("unauthorized shutdown");
        assert!(matches!(rejected, DaemonError::Protocol(msg) if msg.contains("401")));

        server.await.expect("server join");

        // Closed port returns Ok(false). Allow >2s for Windows loopback SYN backoff.
        let closed = request_shutdown(port, "secret-tok", Duration::from_secs(4))
            .await
            .expect("closed port");
        assert!(!closed);

        // Header injection in token is rejected.
        let err = request_shutdown(port, "bad\r\nX-Injected: 1", Duration::from_secs(1))
            .await
            .expect_err("crlf token must fail");
        assert!(matches!(err, DaemonError::Protocol(_)));
    }

    #[tokio::test]
    async fn request_reload_verifies_bearer_header_and_handles_status_codes() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();

        let server = tokio::spawn(async move {
            for expected_ok in [true, false] {
                let (mut sock, _) = listener.accept().await.expect("accept");
                let mut req = [0_u8; 1024];
                let n = sock.read(&mut req).await.expect("read req");
                let text = std::str::from_utf8(&req[..n]).expect("utf8 req");
                assert!(text.starts_with("POST /runvil/v1/reload HTTP/1.1\r\n"));
                assert!(text.contains(&format!("Host: 127.0.0.1:{port}\r\n")));
                let authorized = text.contains("Authorization: Bearer reload-tok\r\n");
                assert_eq!(authorized, expected_ok, "{text}");
                let resp = if authorized {
                    "HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n"
                } else {
                    "HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n"
                };
                sock.write_all(resp.as_bytes()).await.expect("write resp");
            }
        });

        let accepted = request_reload(port, "reload-tok", Duration::from_secs(2))
            .await
            .expect("authorized reload");
        assert!(accepted);

        let rejected = request_reload(port, "wrong-tok", Duration::from_secs(2))
            .await
            .expect_err("unauthorized reload");
        assert!(matches!(rejected, DaemonError::Protocol(msg) if msg.contains("401")));

        server.await.expect("server join");

        let closed = request_reload(port, "reload-tok", Duration::from_secs(4))
            .await
            .expect("closed port");
        assert!(!closed);

        let err = request_reload(port, "bad\r\nX-Injected: 1", Duration::from_secs(1))
            .await
            .expect_err("crlf token must fail");
        assert!(matches!(err, DaemonError::Protocol(_)));
    }
}
