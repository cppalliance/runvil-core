//! The `runvil/web-search` resource entry: Gateway and direct Brave Search
//! backend descriptors, `HostResources` JSON parsing, and secret-redacting
//! formatting.

use std::fmt;

use runvil_types::{Error, ErrorCode};
use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value};

use super::RateLimit;
use crate::gateway::{GatewayEndpoint, SecretString};

/// Resource key in `HostResources` naming the web search backend.
pub const WEB_SEARCH_RESOURCE: &str = "runvil/web-search";

/// Default API root for direct Brave Web Search requests.
pub const DEFAULT_BRAVE_BASE_URL: &str = "https://api.search.brave.com/res/v1";

/// Supported `runvil/web-search` resource schema version.
const VERSION: u32 = 1;

/// Internal backend target held inside [`WebSearchResource`].
#[derive(Clone)]
pub(super) enum BackendKind {
    /// Runvil Gateway `POST {url}` endpoint (`.../v1/tools/web_search`).
    Gateway {
        url: String,
        api_key: Option<SecretString>,
    },
    /// Direct Brave Search `GET {base_url}/web/search` endpoint.
    Brave {
        base_url: String,
        api_key: SecretString,
    },
}

/// Configures where [`super::WebSearchClient`] sends a search and serializes
/// as the `"runvil/web-search"` entry in `HostResources`.
///
/// Supports both version-1 Gateway entries (`{"version": 1, "url": "...", "api_key": "..."}`)
/// and direct Brave Search entries (`{"version": 1, "provider": "brave", "api_key": "...", "base_url": "..."}`),
/// with an optional `"max_rps"` client-side rate limit.
///
/// Its [`fmt::Debug`] implementation prints only `version`, never exposing
/// `api_key` or endpoint URLs.
#[derive(Clone)]
pub struct WebSearchResource {
    pub(super) version: u32,
    pub(super) backend: BackendKind,
    pub(super) max_rps: Option<(f64, RateLimit)>,
}

impl fmt::Debug for WebSearchResource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WebSearchResource")
            .field("version", &self.version)
            .finish_non_exhaustive()
    }
}

impl WebSearchResource {
    /// Builds a Gateway web-search resource targeting `{endpoint}/tools/web_search`,
    /// presenting `api_key` as a bearer credential when `Some`.
    #[must_use]
    pub fn gateway(endpoint: &GatewayEndpoint, api_key: Option<SecretString>) -> WebSearchResource {
        WebSearchResource {
            version: VERSION,
            backend: BackendKind::Gateway {
                url: format!("{}/tools/web_search", endpoint.url()),
                api_key,
            },
            max_rps: None,
        }
    }

    /// Builds a Gateway web-search resource from an explicit `/tools/web_search`
    /// route `url` and optional `api_key`.
    ///
    /// # Errors
    /// Returns [`ErrorCode::InvalidValue`] if `url` is not a valid `http` or
    /// `https` URL without embedded credentials, query, or fragment.
    pub fn gateway_url(
        url: &str,
        api_key: Option<SecretString>,
    ) -> Result<WebSearchResource, Error> {
        let validated = GatewayEndpoint::new(url)?;
        Ok(WebSearchResource {
            version: VERSION,
            backend: BackendKind::Gateway {
                url: validated.url().to_owned(),
                api_key,
            },
            max_rps: None,
        })
    }

    /// Builds a direct Brave Web Search resource authenticated with `api_key`,
    /// targeting [`DEFAULT_BRAVE_BASE_URL`].
    #[must_use]
    pub fn brave(api_key: SecretString) -> WebSearchResource {
        WebSearchResource {
            version: VERSION,
            backend: BackendKind::Brave {
                base_url: DEFAULT_BRAVE_BASE_URL.to_owned(),
                api_key,
            },
            max_rps: None,
        }
    }

    /// Overrides the API base URL on a direct Brave Search resource (for
    /// example to point at a local mock server).
    ///
    /// # Errors
    /// Returns [`ErrorCode::InvalidValue`] if `self` is not a Brave resource
    /// or if `base_url` is not a valid `http` or `https` base URL.
    pub fn with_base_url(mut self, base_url: &str) -> Result<WebSearchResource, Error> {
        let endpoint = GatewayEndpoint::new(base_url)?;
        match &mut self.backend {
            BackendKind::Brave {
                base_url: target, ..
            } => {
                endpoint.url().clone_into(target);
                Ok(self)
            }
            BackendKind::Gateway { .. } => Err(Error::setup(
                "invalid_config",
                "with_base_url applies only to a direct Brave web search resource",
            )),
        }
    }

    /// Sets an explicit requests-per-second cap carried in `"max_rps"`.
    ///
    /// # Errors
    /// Returns [`ErrorCode::InvalidValue`] if `rps` is non-finite or `<= 0.0`.
    pub fn with_max_rps(mut self, rps: f64) -> Result<WebSearchResource, Error> {
        let limit = RateLimit::per_second(rps)?;
        self.max_rps = Some((rps, limit));
        Ok(self)
    }

    /// Returns the schema version (`1`).
    #[must_use]
    pub const fn version(&self) -> u32 {
        self.version
    }

    /// Returns whether this resource targets the Runvil Gateway.
    #[must_use]
    pub const fn is_gateway(&self) -> bool {
        matches!(self.backend, BackendKind::Gateway { .. })
    }

    /// Returns whether this resource targets Brave Web Search directly.
    #[must_use]
    pub const fn is_brave(&self) -> bool {
        matches!(self.backend, BackendKind::Brave { .. })
    }

    /// Returns the explicit [`RateLimit`] configured via `"max_rps"`, when set.
    #[must_use]
    pub fn rate_limit(&self) -> Option<RateLimit> {
        self.max_rps.map(|(_, limit)| limit)
    }

    /// Extracts and validates the `"runvil/web-search"` entry from a
    /// serialized `HostResources` JSON object string.
    ///
    /// # Errors
    /// Returns [`ErrorCode::Transport`] when `resources` holds no
    /// `"runvil/web-search"` entry, and [`ErrorCode::ToolOther`] when the
    /// entry is not version 1 or does not match a supported version-1 shape.
    /// Neither error ever echoes `resources`, URLs, or credentials.
    pub fn from_resources_json(resources: &str) -> Result<WebSearchResource, Error> {
        let Ok(Value::Object(map)) = serde_json::from_str::<Value>(resources) else {
            return Err(no_entry());
        };
        let Some(entry) = map.get(WEB_SEARCH_RESOURCE) else {
            return Err(no_entry());
        };
        if entry.get("version").and_then(Value::as_u64) != Some(u64::from(VERSION)) {
            return Err(not_version_1());
        }
        WebSearchResource::deserialize(entry).map_err(|_| not_version_1())
    }

    /// Alias for [`WebSearchResource::from_resources_json`].
    ///
    /// # Errors
    /// Returns the errors of [`WebSearchResource::from_resources_json`].
    pub fn read(resources: &str) -> Result<WebSearchResource, Error> {
        Self::from_resources_json(resources)
    }
}

impl Serialize for WebSearchResource {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = Map::new();
        map.insert("version".to_owned(), Value::from(self.version));
        match &self.backend {
            BackendKind::Gateway { url, api_key } => {
                map.insert("url".to_owned(), Value::String(url.clone()));
                if let Some(key) = api_key {
                    map.insert(
                        "api_key".to_owned(),
                        Value::String(key.expose_secret().to_owned()),
                    );
                }
            }
            BackendKind::Brave { base_url, api_key } => {
                map.insert("provider".to_owned(), Value::String("brave".to_owned()));
                map.insert("base_url".to_owned(), Value::String(base_url.clone()));
                map.insert(
                    "api_key".to_owned(),
                    Value::String(api_key.expose_secret().to_owned()),
                );
            }
        }
        if let Some((rps, _)) = self.max_rps {
            map.insert("max_rps".to_owned(), Value::from(rps));
        }
        map.serialize(serializer)
    }
}

#[derive(Deserialize)]
struct RawWebSearchResource {
    version: u32,
    #[serde(default)]
    provider: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    base_url: Option<String>,
    #[serde(default)]
    api_key: Option<String>,
    #[serde(default)]
    max_rps: Option<f64>,
}

impl<'de> Deserialize<'de> for WebSearchResource {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = RawWebSearchResource::deserialize(deserializer)?;
        if raw.version != VERSION {
            return Err(D::Error::custom("unsupported web-search resource version"));
        }
        let max_rps = match raw.max_rps {
            None => None,
            Some(rps) => {
                let limit = RateLimit::per_second(rps)
                    .map_err(|_| D::Error::custom("invalid max_rps value"))?;
                Some((rps, limit))
            }
        };
        let backend = match raw.provider.as_deref() {
            None | Some("gateway") => {
                let url = raw
                    .url
                    .filter(|u| !u.trim().is_empty())
                    .ok_or_else(|| D::Error::custom("gateway web-search entry requires url"))?;
                let api_key = raw
                    .api_key
                    .filter(|k| !k.is_empty())
                    .map(SecretString::new)
                    .transpose()
                    .map_err(|_| D::Error::custom("invalid gateway api_key"))?;
                BackendKind::Gateway { url, api_key }
            }
            Some("brave") => {
                let key_text = raw
                    .api_key
                    .filter(|k| !k.is_empty())
                    .ok_or_else(|| D::Error::custom("brave web-search entry requires api_key"))?;
                let api_key = SecretString::new(key_text)
                    .map_err(|_| D::Error::custom("invalid brave api_key"))?;
                let base_url = match raw.base_url {
                    None => DEFAULT_BRAVE_BASE_URL.to_owned(),
                    Some(given) => {
                        let trimmed = given.trim().trim_end_matches('/');
                        if trimmed.is_empty() {
                            return Err(D::Error::custom("brave base_url must not be empty"));
                        }
                        trimmed.to_owned()
                    }
                };
                BackendKind::Brave { base_url, api_key }
            }
            Some(_) => return Err(D::Error::custom("unknown web-search provider")),
        };
        Ok(WebSearchResource {
            version: VERSION,
            backend,
            max_rps,
        })
    }
}

fn no_entry() -> Error {
    let text = "web_search: the host offers no web search right now";
    Error::new(ErrorCode::Transport, text, text)
}

fn not_version_1() -> Error {
    let text = "web_search: the host's runvil/web-search entry is not version 1";
    Error::new(ErrorCode::ToolOther, text, text)
}
