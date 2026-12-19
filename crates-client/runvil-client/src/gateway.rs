//! Where a Gateway is and how to log in: [`Gateway`], [`GatewayEndpoint`],
//! [`SecretString`], and the ways to find one.
//!
//! A program that knows the address builds a [`Gateway`] with
//! [`Gateway::new`]. A program on the machine of a running Gateway finds it
//! with `Gateway::find`, which reads the file the Gateway writes. A program
//! that is configured through the environment opts in with
//! [`Gateway::find_env`] or [`Gateway::find_env_named`]. Nothing here reads
//! the environment unless the program asks.
//!
//! A setup error happens before the client sends its first request. It is an
//! [`InvalidValue`](crate::ErrorCode::InvalidValue) whose message names the
//! environment variable or the rule that failed, never a key, and whose
//! [`ErrorFact::Reason`] is `missing_env`, `invalid_env`, `invalid_config`, or
//! `empty_secret`.

use std::env::{self, VarError};
use std::fmt;
#[cfg(feature = "discovery")]
use std::path::Path;

#[cfg(feature = "discovery")]
use runvil_types::ErrorCode;
use runvil_types::{Error, ErrorFact};
use serde_json::Value;
use url::{Host, Url};

#[cfg(feature = "discovery")]
use crate::discovery::{self, DiscoveryFile};
use crate::transport::GatewayClient;

/// The environment variable that names the Gateway's API root.
const DEFAULT_URL_VAR: &str = "RUNVIL_GATEWAY_URL";
/// The environment variable that holds the Gateway's shared bearer key.
const DEFAULT_KEY_VAR: &str = "RUNVIL_GATEWAY_API_KEY";

/// A bearer credential whose contents never appear in `Debug` or `Display`
/// output or in logs.
///
/// Wrap a secret, such as the gateway bearer key, in a `SecretString` as soon
/// as you read it, so an accidental `{:?}` or log line cannot leak it. The
/// key is read in exactly two places: the `Authorization` header of a
/// request, and the entry a caller writes for a program that presents the key
/// to the gateway itself, through [`SecretString::expose_secret`].
#[derive(Clone)]
pub struct SecretString(String);

impl SecretString {
    /// Wraps a secret so it is redacted everywhere it is formatted.
    ///
    /// # Errors
    /// Returns an [`InvalidValue`](crate::ErrorCode::InvalidValue) error with
    /// the reason `empty_secret` when `secret` is empty, so a client can never
    /// be built to authenticate with a blank bearer credential.
    pub fn new(secret: impl Into<String>) -> Result<SecretString, Error> {
        let secret = secret.into();
        if secret.is_empty() {
            return Err(Error::setup("empty_secret", "secret must not be empty")
                .with_prose("The secret is empty. Supply a non-empty secret."));
        }
        Ok(SecretString(secret))
    }

    /// Borrows the raw secret. The key is read in exactly two places: the
    /// `Authorization` header of a request, and the entry a caller writes for
    /// a program that presents the key to the gateway itself.
    #[must_use]
    pub fn expose_secret(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SecretString(<redacted>)")
    }
}

impl fmt::Display for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}

/// A validated base URL for the gateway's OpenAI-compatible API (its `/v1`
/// root).
///
/// Construction requires an `http` or `https` scheme and a host, so a
/// client always points at a usable endpoint. Any trailing slash is removed
/// so request paths join cleanly.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GatewayEndpoint {
    pub(crate) url: String,
    /// Whether the host names the local machine: `localhost`, or an IP whose
    /// `is_loopback()` holds. Decided at construction from the parsed host.
    loopback: bool,
}

impl GatewayEndpoint {
    /// Validates and normalizes a gateway base URL.
    ///
    /// The URL is checked with a strict URL parser.
    ///
    /// # Errors
    /// Returns an `invalid_config` setup error
    /// ([`InvalidValue`](crate::ErrorCode::InvalidValue)) when `url` fails to
    /// parse as an absolute URL, uses a scheme other than `http` or `https`,
    /// omits the host, embeds credentials (a `user:pass@` component), or has a
    /// query or fragment.
    /// A query or fragment is rejected because an API root is a bare path.
    /// No error includes `url`, because a URL can contain a credential.
    pub fn new(url: &str) -> Result<GatewayEndpoint, Error> {
        let trimmed = url.trim();
        // The parse failure's own text names the rule, never the input.
        // lint-allow(flattened-error): universal Error preserves diagnostic text without echoing URL credentials
        let parsed = Url::parse(trimmed).map_err(|error| {
            Error::setup(
                "invalid_config",
                format!("gateway URL is not a valid URL: {error}"),
            )
        })?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(Error::setup(
                "invalid_config",
                "gateway URL must use the http or https scheme",
            ));
        }
        let loopback = match parsed.host() {
            None | Some(Host::Domain("")) => {
                return Err(Error::setup("invalid_config", "gateway URL names no host"));
            }
            // The URL parser lowercases the host of an http(s) URL, so the
            // literal comparison covers `LOCALHOST` too.
            Some(Host::Domain(domain)) => domain == "localhost",
            Some(Host::Ipv4(ip)) => ip.is_loopback(),
            Some(Host::Ipv6(ip)) => ip.is_loopback(),
        };
        if !parsed.username().is_empty() || parsed.password().is_some() {
            return Err(Error::setup(
                "invalid_config",
                "gateway URL must not embed credentials (user:pass@)",
            ));
        }
        if parsed.query().is_some() || parsed.fragment().is_some() {
            return Err(Error::setup(
                "invalid_config",
                "gateway URL must not include a query or fragment",
            ));
        }
        // Normalized by the URL parser; trim trailing slashes in place so
        // request paths (`{base}/chat/completions`) join cleanly without
        // allocating a second string.
        let mut url: String = parsed.into();
        url.truncate(url.trim_end_matches('/').len());
        Ok(GatewayEndpoint { url, loopback })
    }

    /// Returns the normalized base URL.
    #[must_use]
    pub fn url(&self) -> &str {
        &self.url
    }

    /// Returns whether the endpoint's host is the local machine.
    ///
    /// It returns `true` for `localhost`, for `127.0.0.1` and the rest of
    /// `127.0.0.0/8`, and for `::1`. It returns `false` for every other name
    /// or address. By default, a gateway on the local machine accepts callers
    /// that omit the key, so [`Gateway::find_env`] makes the bearer key
    /// optional exactly when this returns `true`.
    #[must_use]
    pub fn is_loopback(&self) -> bool {
        self.loopback
    }
}

impl TryFrom<&str> for GatewayEndpoint {
    type Error = Error;

    fn try_from(url: &str) -> Result<GatewayEndpoint, Error> {
        GatewayEndpoint::new(url)
    }
}

/// Where a Gateway is and how to log in: an API root and, when it needs one, a
/// bearer key.
///
/// The key is a [`SecretString`], so `Debug` output and logs never show it.
#[derive(Clone, Debug)]
pub struct Gateway {
    endpoint: GatewayEndpoint,
    key: Option<SecretString>,
}

impl Gateway {
    /// A Gateway at a known address, with no key.
    #[must_use]
    pub fn new(endpoint: GatewayEndpoint) -> Gateway {
        Gateway {
            endpoint,
            key: None,
        }
    }

    /// The same Gateway, logged in with `key`.
    #[must_use]
    pub fn with_key(mut self, key: SecretString) -> Gateway {
        self.key = Some(key);
        self
    }

    /// The Gateway's API root, its `/v1` URL.
    #[must_use]
    pub fn endpoint(&self) -> &GatewayEndpoint {
        &self.endpoint
    }

    /// The bearer key, when there is one.
    #[must_use]
    pub fn key(&self) -> Option<&SecretString> {
        self.key.as_ref()
    }

    /// A client for this Gateway. It sends the key when there is one.
    #[must_use]
    pub fn client(&self) -> GatewayClient {
        match &self.key {
            Some(key) => GatewayClient::new(self.endpoint.clone(), key.clone()),
            None => GatewayClient::keyless(self.endpoint.clone()),
        }
    }

    /// Reads the Gateway from `RUNVIL_GATEWAY_URL` and `RUNVIL_GATEWAY_API_KEY`.
    ///
    /// The program opts in by calling it. The URL is required. The key is
    /// optional when the URL's host is loopback (`127.0.0.1`, `::1`,
    /// `localhost`), because a Gateway on the same machine admits keyless
    /// loopback callers by default, and required for every other host. An
    /// empty key counts as missing.
    ///
    /// # Errors
    /// Returns an [`InvalidValue`](crate::ErrorCode::InvalidValue) error
    /// when the URL is missing or invalid, when either variable is set to a
    /// value that is not valid Unicode, or when the host is not loopback and
    /// the key is missing or empty.
    pub fn find_env() -> Result<Gateway, Error> {
        Gateway::find_env_named(DEFAULT_URL_VAR, DEFAULT_KEY_VAR)
    }

    /// The same read as [`Gateway::find_env`], with the variable names the
    /// program chooses.
    ///
    /// # Errors
    /// The errors of [`Gateway::find_env`], naming `url_var` and `key_var`.
    pub fn find_env_named(url_var: &str, key_var: &str) -> Result<Gateway, Error> {
        from_lookup(url_var, key_var, |name| match env::var(name) {
            Ok(value) => Ok(Some(value)),
            Err(VarError::NotPresent) => Ok(None),
            // A set-but-non-Unicode value is a real misconfiguration, surfaced
            // explicitly instead of being silently treated as "not set".
            Err(VarError::NotUnicode(_)) => Err(make_invalid_env_error(name)),
        })
    }

    /// Finds a Gateway on this machine through `<home>/.runvil/run/gateway.json`.
    ///
    /// The call blocks for up to about two seconds while it proves the Gateway
    /// is live. A program on an async runtime calls it from a blocking task.
    ///
    /// # Errors
    /// Returns an [`Unavailable`](crate::ErrorCode::Unavailable) error when
    /// the home directory cannot be found, when there is no file, when the
    /// file is invalid or names a Gateway that is not live, or when the
    /// Gateway is older than this client works with. The error says which.
    #[cfg(feature = "discovery")]
    pub fn find() -> Result<Gateway, Error> {
        let Some(run_dir) = discovery::default_run_dir() else {
            return Err(Error::specific(
                ErrorCode::Unavailable,
                "the user's home directory could not be found",
            ));
        };
        Gateway::find_in(&run_dir)
    }

    /// [`Gateway::find`] with the run directory named by the caller.
    ///
    /// # Errors
    /// The errors of [`Gateway::find`].
    #[cfg(feature = "discovery")]
    pub fn find_in(run_dir: &Path) -> Result<Gateway, Error> {
        let Some(file) = discovery::read_live(run_dir)? else {
            return Err(Error::specific(
                ErrorCode::Unavailable,
                format!(
                    "no gateway is running: there is no gateway.json in {}",
                    run_dir.display()
                ),
            ));
        };
        Gateway::from_file(file)
    }

    /// The Gateway that a live discovery file names, once its version passes.
    ///
    /// The file's loopback address gets the /v1 suffix, which is how a
    /// Gateway serves its API, and the file's key becomes the bearer key.
    #[cfg(feature = "discovery")]
    fn from_file(file: DiscoveryFile) -> Result<Gateway, Error> {
        discovery::check_version(&file.version)?;
        let endpoint = GatewayEndpoint::new(&format!("{}/v1", file.local_addr()))?;
        let key = SecretString::new(file.api_key)?;
        Ok(Gateway::new(endpoint).with_key(key))
    }
}

/// The environment read behind [`Gateway::find_env_named`], with the lookup
/// injected so tests need not touch the process environment.
///
/// The key is optional exactly when the URL's host is loopback; an empty key
/// counts as unset ([`SecretString::new`] refuses only an empty secret, and
/// `Result::ok` folds that refusal into `None`).
fn from_lookup(
    url_var: &str,
    key_var: &str,
    lookup: impl Fn(&str) -> Result<Option<String>, Error>,
) -> Result<Gateway, Error> {
    let base_url = lookup(url_var)?.ok_or_else(|| make_missing_env_error(url_var))?;
    let endpoint = GatewayEndpoint::new(&base_url)?;
    let key = lookup(key_var)?.map(SecretString::new).and_then(Result::ok);
    match key {
        Some(key) => Ok(Gateway::new(endpoint).with_key(key)),
        None if endpoint.is_loopback() => Ok(Gateway::new(endpoint)),
        None => Err(make_missing_env_error(key_var)),
    }
}

/// The setup error for a required environment variable that is not set.
fn make_missing_env_error(name: &str) -> Error {
    let mut error = Error::setup(
        "missing_env",
        format!("missing environment variable: {name}"),
    );
    error.facts.insert(ErrorFact::Name, Value::from(name));
    error
}

/// The setup error for an environment variable whose value is not valid
/// Unicode.
fn make_invalid_env_error(name: &str) -> Error {
    let mut error = Error::setup(
        "invalid_env",
        format!("environment variable is set but not valid Unicode: {name}"),
    );
    error.facts.insert(ErrorFact::Name, Value::from(name));
    error
}

#[cfg(test)]
#[path = "gateway-tests.rs"]
mod tests;
