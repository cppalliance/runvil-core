//! Shared HTTP connections and per-credential pacing for direct inference.

use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use reqwest::Client as HttpClient;
use sha2::{Digest, Sha256};
use url::Url;

use crate::pacer::{DEFAULT_MIN_GAP, PacerRegistry};
use crate::transport::{DEFAULT_MAX_RESPONSE_BYTES, DEFAULT_RECEIVE_TIMEOUT};
use crate::{Client, Endpoint};
use runvil_types::{Error, ErrorCode};

/// Shared connections and rate limits for independently configured clients and brokers.
///
/// Keep one pool across runs to preserve cooldowns even when the last client or
/// broker using a credential has been dropped. Clones share the same pool.
/// Creating the pool is cheap: the first client initializes HTTP. Each endpoint
/// supplies its own credentials and request limits.
///
/// The pool trims idle quota records on use. Active clients and unexpired
/// windows stay available even when many other credentials are in use.
#[derive(Clone, Default)]
pub struct BrokerPool {
    inner: Arc<Pool>,
}

impl fmt::Debug for BrokerPool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BrokerPool").finish_non_exhaustive()
    }
}

#[derive(Default)]
struct Pool {
    // reqwest already pools by destination. Authentication is per request.
    http: Mutex<Option<HttpClient>>,
    pacers: PacerRegistry<Quota>,
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct Quota {
    service: String,
    port: Option<u16>,
    credential: Option<[u8; 32]>,
}

impl Quota {
    fn for_endpoint(endpoint: &Endpoint) -> Result<Self, Error> {
        let url = Url::parse(endpoint.base_url().url()).map_err(|error| {
            Error::setup("invalid_config", "invalid API root").with_cause(&error)
        })?;
        let domain = url
            .host_str()
            .ok_or_else(|| Error::setup("invalid_config", "expected an API server name"))?
            .trim_end_matches('.');
        let credential = endpoint
            .key()
            .map(|key| Sha256::digest(key.expose_secret().as_bytes()).into());
        // Deployment subdomains of the RunPod API share its quota. A
        // separately hosted proxy still represents its own service.
        let service = if domain.ends_with(".api.runpod.ai") {
            "api.runpod.ai"
        } else {
            domain
        };
        Ok(Self {
            service: service.to_owned(),
            port: url.port_or_known_default(),
            credential,
        })
    }
}

impl BrokerPool {
    pub(crate) fn shares_transport(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }

    pub(crate) fn http_client(&self) -> Result<HttpClient, Error> {
        let mut slot = self
            .inner
            .http
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(http) = slot.as_ref() {
            return Ok(http.clone());
        }
        let http = HttpClient::builder()
            .tls_backend_rustls()
            .build()
            .map_err(|err| {
                Error::specific(ErrorCode::Transport, "failed to initialize HTTP client")
                    .with_cause(&err)
            })?;
        *slot = Some(http.clone());
        Ok(http)
    }

    #[cfg(test)]
    pub(crate) fn has_http(&self) -> bool {
        self.inner
            .http
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some()
    }

    /// Creates a [`Client`] for `endpoint` sharing this pool's HTTP
    /// connections and per-credential rate limits.
    ///
    /// # Errors
    /// Returns [`Error`] if the endpoint URL cannot be mapped to a quota key
    /// or HTTP client initialization fails.
    pub fn client(&self, endpoint: Endpoint) -> Result<Client, Error> {
        self.route_client(
            endpoint,
            (DEFAULT_RECEIVE_TIMEOUT, DEFAULT_MAX_RESPONSE_BYTES),
        )
    }

    /// Creates a [`GatewayBroker`](crate::GatewayBroker) sharing this pool's
    /// HTTP client connections.
    ///
    /// # Errors
    /// Returns [`Error`] if HTTP client initialization fails.
    pub fn gateway(&self, config: crate::GatewayConfig) -> Result<crate::GatewayBroker, Error> {
        let http = self.http_client()?;
        Ok(crate::GatewayBroker::from_http(config, http))
    }

    pub(crate) fn route_client(
        &self,
        endpoint: Endpoint,
        limits: (Duration, u64),
    ) -> Result<Client, Error> {
        let quota = Quota::for_endpoint(&endpoint)?;
        let http = self.http_client()?;
        let min_gap = if endpoint.base_url().is_loopback() {
            Duration::ZERO
        } else {
            DEFAULT_MIN_GAP
        };
        let pacer = self.inner.pacers.get_with_min_gap(quota, min_gap);
        Ok(Client::from_transport(endpoint, http, pacer, limits))
    }
}

#[cfg(test)]
#[path = "pool-tests.rs"]
mod tests;
