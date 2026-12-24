//! Validated API roots and redacted credentials shared by clients.

use std::fmt;

use runvil_types::Error;
use url::{Host, Url};

/// A non-empty credential whose `Debug` and `Display` output is redacted.
#[derive(Clone, PartialEq, Eq)]
pub struct SecretString(String);

impl SecretString {
    /// Wraps a credential so it is redacted whenever it is formatted.
    ///
    /// # Errors
    /// Returns [`InvalidValue`](runvil_types::ErrorCode::InvalidValue) with
    /// reason `empty_secret` when `secret` is empty.
    pub fn new(secret: impl Into<String>) -> Result<SecretString, Error> {
        let secret = secret.into();
        if secret.is_empty() {
            return Err(Error::setup("empty_secret", "secret must not be empty")
                .with_prose("The secret is empty. Supply a non-empty secret."));
        }
        Ok(SecretString(secret))
    }

    /// Borrows the raw credential, for example to set an authentication header.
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

/// A validated HTTP or HTTPS API root with trailing slashes removed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BaseUrl {
    url: String,
    loopback: bool,
}

impl BaseUrl {
    /// Validates and normalizes an API root.
    ///
    /// # Errors
    /// Returns [`InvalidValue`](runvil_types::ErrorCode::InvalidValue) with
    /// reason `invalid_config` unless `url` is an absolute HTTP or HTTPS URL
    /// with a server name or address and without credentials, query or fragment.
    /// Errors omit the input because it may contain credentials.
    pub fn new(url: &str) -> Result<BaseUrl, Error> {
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
            // The parser lowercases HTTP(S) domain names, including `LOCALHOST`.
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
        // Trim in place so request paths join cleanly without a second allocation.
        let mut url: String = parsed.into();
        url.truncate(url.trim_end_matches('/').len());
        Ok(BaseUrl { url, loopback })
    }

    /// Returns the normalized base URL.
    #[must_use]
    pub fn url(&self) -> &str {
        &self.url
    }

    /// Returns whether the URL names `localhost`, an address in `127.0.0.0/8`,
    /// or `::1`. Other names are never resolved.
    #[must_use]
    pub fn is_loopback(&self) -> bool {
        self.loopback
    }
}

impl TryFrom<&str> for BaseUrl {
    type Error = Error;

    fn try_from(url: &str) -> Result<BaseUrl, Error> {
        BaseUrl::new(url)
    }
}

impl From<BaseUrl> for String {
    fn from(base: BaseUrl) -> String {
        base.url
    }
}

#[cfg(test)]
mod tests {
    use crate::{BaseUrl, SecretString};
    use runvil_types::{ErrorCode, ErrorFact};

    #[test]
    fn base_url_conversion_normalizes_before_comparing() {
        let url = BaseUrl::try_from("  HTTPS://LOCALHOST:443/v1///  ").expect("valid URL");
        assert_eq!(url.url(), "https://localhost/v1");
        assert_eq!(
            url,
            BaseUrl::new("https://localhost/v1").expect("valid URL")
        );
        assert!(url.is_loopback());
        assert_eq!(String::from(url), "https://localhost/v1");
        assert!(
            !BaseUrl::new("https://localhost.example")
                .expect("valid URL")
                .is_loopback()
        );
    }

    #[test]
    fn rejected_urls_keep_credentials_out_of_diagnostics() {
        for url in [
            "https://user:private-key@example.com",
            "https://example.com?key=private-key",
            "https://example.com#private-key",
            "https://example.com:private-key",
        ] {
            let error = BaseUrl::try_from(url).expect_err("invalid base URL");
            assert_eq!(error.code, ErrorCode::InvalidValue);
            assert_eq!(error.facts[&ErrorFact::Reason], "invalid_config");
            assert!(!format!("{error:?} {error}").contains("private-key"));
        }
    }

    #[test]
    fn secrets_compare_by_value_but_format_as_redacted() {
        let key = SecretString::new("key").expect("non-empty key");
        assert_eq!(
            key,
            SecretString::new(String::from("key")).expect("same key")
        );
        assert_ne!(key, SecretString::new("other").expect("different key"));
        assert_eq!(key.expose_secret(), "key");
        assert_eq!(
            format!("{key} {key:?}"),
            "<redacted> SecretString(<redacted>)"
        );
        let error = SecretString::new("").expect_err("empty key");
        assert_eq!(error.facts[&ErrorFact::Reason], "empty_secret");
    }
}
