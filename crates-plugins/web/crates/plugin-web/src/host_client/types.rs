//! Minimal local error, secret, and base-URL types used by the embedded Brave
//! Web Search client so `plugin-web` stays independent of `runvil-types` and
//! `host-client`.

use std::fmt;

use url::{Host, Url};

/// Error classification used internally by the search client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ErrorCode {
    InvalidValue,
    ToolInvalidArguments,
    Transport,
    Timeout,
    ToolBackend,
    ToolOther,
    RateLimited,
    QuotaExhausted,
}

/// Optional structured diagnostic key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ErrorFact {
    Reason,
}

/// Internal error carrying redacted message and prose text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Error {
    pub(crate) code: ErrorCode,
    pub(crate) message: String,
    pub(crate) prose: String,
}

impl Error {
    pub(crate) fn new(
        code: ErrorCode,
        message: impl Into<String>,
        prose: impl Into<String>,
    ) -> Self {
        Self {
            code,
            message: message.into(),
            prose: prose.into(),
        }
    }

    pub(crate) fn setup(_reason: &str, text: impl Into<String>) -> Self {
        let text = text.into();
        Self::new(ErrorCode::InvalidValue, text.clone(), text)
    }

    pub(crate) fn specific(code: ErrorCode, text: impl Into<String>) -> Self {
        let text = text.into();
        Self::new(code, text.clone(), text)
    }

    pub(crate) fn with_cause(self, _cause: &dyn std::error::Error) -> Self {
        self
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Error {}

pub(crate) fn with_fact(err: Error, _fact: ErrorFact, _value: &str) -> Error {
    err
}

/// Non-empty API key wrapper that never prints its contents in `Debug`.
#[derive(Clone)]
pub(crate) struct SecretString(zeroize::Zeroizing<String>);

impl fmt::Debug for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SecretString([redacted])")
    }
}

impl SecretString {
    pub(crate) fn new(value: String) -> Result<Self, Error> {
        let value = zeroize::Zeroizing::new(value);
        if value.trim().is_empty() {
            return Err(Error::setup("invalid_config", "secret must not be empty"));
        }
        Ok(Self(value))
    }

    pub(crate) fn expose_secret(&self) -> &str {
        &self.0
    }
}

/// Validated HTTP or HTTPS API base URL with no credentials, query, or fragment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BaseUrl(String);

impl BaseUrl {
    pub(crate) fn new(url: &str) -> Result<Self, Error> {
        let trimmed = url.trim();
        let parsed = Url::parse(trimmed).map_err(|error| {
            Error::setup(
                "invalid_config",
                format!("base URL is not a valid URL: {error}"),
            )
        })?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(Error::setup(
                "invalid_config",
                "base URL must use the http or https scheme",
            ));
        }
        if matches!(parsed.host(), None | Some(Host::Domain(""))) {
            return Err(Error::setup(
                "invalid_config",
                "base URL requires a server name or address",
            ));
        }
        if !parsed.username().is_empty() || parsed.password().is_some() {
            return Err(Error::setup(
                "invalid_config",
                "base URL must not include credentials",
            ));
        }
        if parsed.query().is_some() || parsed.fragment().is_some() {
            return Err(Error::setup(
                "invalid_config",
                "base URL must not include a query or fragment",
            ));
        }
        Ok(Self(parsed.as_str().trim_end_matches('/').to_owned()))
    }
}

impl From<BaseUrl> for String {
    fn from(value: BaseUrl) -> Self {
        value.0
    }
}
