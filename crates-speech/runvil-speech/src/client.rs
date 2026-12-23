//! Client transport for a Realtime speech-to-text endpoint.

use std::sync::Arc;
use std::time::Duration;

use tokio_tungstenite::Connector;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use tokio_tungstenite::tungstenite::http::header::AUTHORIZATION;

use crate::{Error, ErrorCode, ErrorFact};

/// A connected Realtime transcription socket.
pub type RealtimeSocket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// A client bound to the transcription endpoint of one HTTP or HTTPS service.
#[derive(Debug, Clone)]
pub struct RealtimeClient {
    endpoint: url::Url,
    tls: Option<Arc<rustls::ClientConfig>>,
}

impl RealtimeClient {
    /// Resolves the fixed Realtime transcription endpoint under a service URL.
    ///
    /// # Errors
    /// Rejects URLs with unsupported schemes or embedded credentials. For
    /// HTTPS, returns an error if a system root certificate store cannot be loaded.
    pub fn new(base_url: &str) -> Result<Self, Error> {
        let mut endpoint = url::Url::parse(base_url).map_err(|cause| {
            Error::new(
                ErrorCode::InvalidValue,
                "Invalid speech service URL",
                "Supply an HTTP or HTTPS service URL.",
            )
            .with_cause(&cause)
        })?;
        let scheme = match endpoint.scheme() {
            "http" => "ws",
            "https" => "wss",
            actual => {
                let mut error = Error::new(
                    ErrorCode::InvalidValue,
                    format!(
                        "Speech service URL scheme {actual:?} cannot be upgraded to a WebSocket"
                    ),
                    "Use an HTTP or HTTPS service URL.",
                );
                error.facts.insert(ErrorFact::Name, actual.into());
                return Err(error);
            }
        };
        if !endpoint.username().is_empty() || endpoint.password().is_some() {
            return Err(Error::new(
                ErrorCode::InvalidValue,
                "The speech service URL contains credentials",
                "Supply the credential separately when connecting.",
            ));
        }
        endpoint.set_scheme(scheme).map_err(|()| {
            Error::new(
                ErrorCode::InvalidValue,
                "Invalid WebSocket URL scheme",
                "Use an HTTP or HTTPS service URL.",
            )
        })?;
        let path = format!("{}/v1/realtime", endpoint.path().trim_end_matches('/'));
        endpoint.set_path(&path);
        endpoint.set_query(Some("intent=transcription"));
        endpoint.set_fragment(None);
        let tls = (scheme == "wss").then(tls_config).transpose()?;
        Ok(Self { endpoint, tls })
    }

    /// The resolved WebSocket URL.
    #[must_use]
    pub fn endpoint(&self) -> &url::Url {
        &self.endpoint
    }

    /// Opens a transcription socket with an optional bearer key and a
    /// handshake deadline.
    ///
    /// # Errors
    /// Returns an error for invalid credentials, a failed handshake or
    /// expiration of the deadline. HTTP refusals include the status as
    /// [`ErrorFact::Reason`] (for example, `http_429`).
    pub async fn connect(
        &self,
        bearer: Option<&str>,
        timeout: Duration,
    ) -> Result<RealtimeSocket, Error> {
        let mut request = self
            .endpoint
            .as_str()
            .into_client_request()
            .map_err(|cause| handshake_error(&cause))?;
        if let Some(key) = bearer.filter(|key| !key.is_empty()) {
            let value = format!("Bearer {key}").parse().map_err(|cause| {
                Error::new(
                    ErrorCode::InvalidValue,
                    "Invalid speech service bearer credential",
                    "Supply a valid bearer token.",
                )
                .with_cause(&cause)
            })?;
            request.headers_mut().insert(AUTHORIZATION, value);
        }
        let connector = self
            .tls
            .as_ref()
            .map(|tls| Connector::Rustls(Arc::clone(tls)));
        let handshake =
            tokio_tungstenite::connect_async_tls_with_config(request, None, false, connector);
        let (socket, _) = tokio::time::timeout(timeout, handshake)
            .await
            .map_err(|cause| {
                Error::new(
                    ErrorCode::Timeout,
                    "Speech service WebSocket handshake timed out",
                    "Check that the speech service is reachable.",
                )
                .with_cause(&cause)
            })?
            .map_err(|cause| handshake_error(&cause))?;
        Ok(socket)
    }
}

fn tls_config() -> Result<Arc<rustls::ClientConfig>, Error> {
    let certificates = rustls_native_certs::load_native_certs();
    let mut roots = rustls::RootCertStore::empty();
    let (loaded, _) = roots.add_parsable_certificates(certificates.certs);
    if loaded == 0 {
        let mut error = Error::new(
            ErrorCode::RequirementsUnmet,
            "The system has no usable TLS root certificates",
            "Install the certificates required to trust the speech service.",
        );
        for cause in &certificates.errors {
            error = error.with_cause(cause);
        }
        return Err(error);
    }
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let builder = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|cause| {
            Error::new(
                ErrorCode::Internal,
                "Could not configure the speech client's TLS protocol",
                "The speech client could not start TLS.",
            )
            .with_cause(&cause)
        })?;
    Ok(Arc::new(
        builder.with_root_certificates(roots).with_no_client_auth(),
    ))
}

fn handshake_error(cause: &tokio_tungstenite::tungstenite::Error) -> Error {
    let tokio_tungstenite::tungstenite::Error::Http(response) = cause else {
        return Error::new(
            ErrorCode::Transport,
            "Speech service WebSocket handshake failed",
            "Check the endpoint and network connection.",
        )
        .with_cause(cause);
    };
    let status = response.status().as_u16();
    let (code, prose) = match status {
        401 | 403 => (
            ErrorCode::PermissionDenied,
            "Check the speech service bearer credential.",
        ),
        404 => (ErrorCode::NotFound, "Check the speech service URL."),
        408 | 504 => (
            ErrorCode::Timeout,
            "The speech service timed out during the handshake.",
        ),
        429 => (
            ErrorCode::Overloaded,
            "The speech service is at capacity. Retry later.",
        ),
        503 => (
            ErrorCode::Unavailable,
            "The speech service is unavailable. Retry later.",
        ),
        500..=599 => (
            ErrorCode::ServerError,
            "The speech service failed during the handshake.",
        ),
        _ => (
            ErrorCode::Rejected,
            "Check the speech service URL and request settings.",
        ),
    };
    let mut error = Error::new(
        code,
        "Speech service refused the WebSocket handshake",
        prose,
    )
    .with_cause(cause);
    error
        .facts
        .insert(ErrorFact::Reason, format!("http_{status}").into());
    error
}
