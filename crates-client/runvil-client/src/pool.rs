//! Shared HTTP connections and per-credential pacing for direct inference.

use std::collections::VecDeque;
use std::fmt;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use reqwest::Client;
use sha2::{Digest, Sha256};
use url::Url;

use crate::pacer::TokenRatePacer;
use crate::{DirectClient, Endpoint, Error, ModelInfo};

/// Shared connections and rate limits for independently configured brokers.
///
/// Keep one pool across runs to preserve cooldowns even when the last broker
/// using a credential has been dropped. Clones share the same pool. Creating
/// the pool is cheap: the first configured route initializes HTTP. Each
/// broker supplies its own credentials and request limits.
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
    http: OnceLock<Client>,
    pacers: Mutex<VecDeque<(Quota, Arc<TokenRatePacer>)>>,
}

#[derive(PartialEq, Eq)]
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

    #[cfg(test)]
    fn client(&self, endpoint: Endpoint, model: &str) -> Result<DirectClient, Error> {
        let id = crate::ModelId::new(endpoint.id(), model)?;
        let info = crate::direct::local_info(&endpoint, id);
        self.client_for(endpoint, info)
    }

    pub(crate) fn client_for(
        &self,
        endpoint: Endpoint,
        info: ModelInfo,
    ) -> Result<DirectClient, Error> {
        let quota = Quota::for_endpoint(&endpoint)?;
        let http = self.inner.http.get_or_init(Client::new).clone();
        let pacer = self.pacer(quota);
        Ok(DirectClient::with_transport(endpoint, info, http, pacer))
    }

    fn pacer(&self, quota: Quota) -> Arc<TokenRatePacer> {
        const TARGET: usize = 64;
        let mut pacers = self
            .inner
            .pacers
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let pacer = pacers
            .iter()
            .position(|(key, _)| key == &quota)
            .and_then(|index| pacers.remove(index))
            .map_or_else(|| Arc::new(TokenRatePacer::new()), |(_, pacer)| pacer);
        pacers.push_back((quota, Arc::clone(&pacer)));

        // A permit or waiter borrows a client's Arc. Only exclusive access
        // proves that nobody can reserve or publish a cooldown as we evict.
        // Recheck overflow on hits too, after a burst of active clients.
        let mut excess = pacers.len().saturating_sub(TARGET);
        if excess > 0 {
            pacers.retain_mut(|(_, entry)| {
                if excess > 0 && Arc::get_mut(entry).is_some_and(TokenRatePacer::is_idle) {
                    excess -= 1;
                    return false;
                }
                true
            });
        }
        pacer
    }
}

#[cfg(test)]
#[path = "pool-tests.rs"]
mod tests;
