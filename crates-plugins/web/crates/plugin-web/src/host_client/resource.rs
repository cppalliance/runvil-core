//! Version 1 Brave Search resources supplied by the caller.

use std::fmt;

use serde::de::Error as _;
use serde::ser::SerializeStruct;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;

use super::RateLimit;
use super::types::{BaseUrl, Error, ErrorCode, SecretString};

/// Resource key in `HostResources` naming the web search backend.
pub const WEB_SEARCH_RESOURCE: &str = "runvil/web-search";

/// Default API root for direct Brave Web Search requests.
pub const DEFAULT_BRAVE_BASE_URL: &str = "https://api.search.brave.com/res/v1";

/// Supported `runvil/web-search` resource schema version.
const VERSION: u32 = 1;

/// The `runvil/web-search` resource. Only trusted Plugins should receive
/// the serialized entry because it includes the Brave subscription key.
#[derive(Clone)]
pub struct WebSearchResource {
    pub(super) base_url: String,
    pub(super) api_key: SecretString,
    max_rps: Option<(f64, RateLimit)>,
}

impl fmt::Debug for WebSearchResource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WebSearchResource")
            .field("version", &VERSION)
            .finish_non_exhaustive()
    }
}

impl WebSearchResource {
    /// Builds a direct Brave Web Search resource authenticated with `api_key`,
    /// targeting [`DEFAULT_BRAVE_BASE_URL`].
    #[must_use]
    pub fn brave(api_key: SecretString) -> WebSearchResource {
        WebSearchResource {
            base_url: DEFAULT_BRAVE_BASE_URL.to_owned(),
            api_key,
            max_rps: None,
        }
    }

    /// Overrides the API base URL on a direct Brave Search resource (for
    /// example to point at a local mock server).
    ///
    /// # Errors
    /// Returns [`ErrorCode::InvalidValue`] if [`BaseUrl::new`] rejects the URL.
    pub fn with_base_url(mut self, base_url: &str) -> Result<WebSearchResource, Error> {
        self.base_url = BaseUrl::new(base_url)?.into();
        Ok(self)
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
    #[expect(
        clippy::unused_self,
        reason = "matches the host-client WebSearchResource::version method"
    )]
    pub const fn version(&self) -> u32 {
        VERSION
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
        WebSearchResource::deserialize(entry).map_err(|_| invalid_entry())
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
        let mut entry = serializer
            .serialize_struct("WebSearchResource", 4 + usize::from(self.max_rps.is_some()))?;
        entry.serialize_field("version", &VERSION)?;
        entry.serialize_field("provider", "brave")?;
        entry.serialize_field("base_url", &self.base_url)?;
        entry.serialize_field("api_key", self.api_key.expose_secret())?;
        if let Some((rps, _)) = self.max_rps {
            entry.serialize_field("max_rps", &rps)?;
        }
        entry.end()
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawWebSearchResource {
    version: u32,
    provider: String,
    base_url: Option<String>,
    api_key: String,
    max_rps: Option<f64>,
}

impl<'de> Deserialize<'de> for WebSearchResource {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = RawWebSearchResource::deserialize(deserializer)
            .map_err(|_| D::Error::custom("invalid web-search resource"))?;
        if raw.version != VERSION || raw.provider != "brave" {
            return Err(D::Error::custom(
                "expected a version 1 Brave search resource",
            ));
        }
        let key = SecretString::new(raw.api_key)
            .map_err(|_| D::Error::custom("invalid Brave api_key"))?;
        let mut resource = Self::brave(key);
        if let Some(base) = raw.base_url {
            resource = resource
                .with_base_url(&base)
                .map_err(|_| D::Error::custom("invalid Brave base_url"))?;
        }
        match raw.max_rps {
            None => Ok(resource),
            Some(rps) => resource
                .with_max_rps(rps)
                .map_err(|_| D::Error::custom("invalid max_rps value")),
        }
    }
}

fn no_entry() -> Error {
    let text = "web_search: the host offers no web search right now";
    Error::new(ErrorCode::Transport, text, text)
}

fn invalid_entry() -> Error {
    let text = "web_search: expected a valid version 1 runvil/web-search entry with provider brave and api_key";
    Error::new(ErrorCode::ToolOther, text, text)
}
