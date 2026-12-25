//! Validated API roots and redacted credentials shared by clients.

use std::fmt;
use std::sync::Arc;

use runvil_types::{Error, ModelInfo, ModelKind, ThinkingMode, ThinkingOn};
use url::{Host, Url};

use crate::{Dialect, ProviderSpec, provider_by_name};

/// One configured route to a provider. Its ID is the server part of a
/// `ModelId`. Different accounts or installations can share a provider.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Endpoint {
    id: String,
    provider: Arc<ProviderSpec>,
    base_url: BaseUrl,
    key: Option<SecretString>,
}

impl Endpoint {
    /// Configures an endpoint independently of the model selected for a request.
    ///
    /// # Errors
    /// Rejects empty IDs, whitespace, control characters and the model separator.
    pub fn new(
        id: impl Into<String>,
        provider: Arc<ProviderSpec>,
        base_url: BaseUrl,
        key: Option<SecretString>,
    ) -> Result<Self, Error> {
        let id = id.into();
        if id.is_empty()
            || id.contains(['/', '\\'])
            || id.chars().any(|c| c.is_control() || c.is_whitespace())
        {
            return Err(Error::setup(
                "invalid_endpoint_id",
                "expected a single endpoint ID",
            ));
        }
        Ok(Self {
            id,
            provider,
            base_url,
            key,
        })
    }

    /// Uses the provider's canonical name and default API root.
    ///
    /// # Errors
    /// Returns an error if the name is not a valid endpoint ID.
    pub fn from_provider(
        provider: Arc<ProviderSpec>,
        key: Option<SecretString>,
    ) -> Result<Self, Error> {
        let base_url = provider.base_url.clone();
        Self::new(provider.name.clone(), provider, base_url, key)
    }

    /// Local routing name, independent of the upstream model name.
    #[must_use]
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Derive the Responses route for the built-in OpenAI credential.
    /// Preserve the selected root, including an explicit override.
    #[must_use]
    pub fn responses_sibling(&self) -> Option<Self> {
        if self.id() != "openai"
            || self.provider.name != "openai"
            || self.dialect() != Dialect::OpenAi
            || self.provider.key_env != "OPENAI_API_KEY"
        {
            return None;
        }
        let mut route = self.clone();
        Dialect::OpenAiResponses.as_str().clone_into(&mut route.id);
        Arc::make_mut(&mut route.provider).dialect = Dialect::OpenAiResponses;
        Some(route)
    }

    /// Shared provider defaults for this route.
    #[must_use]
    pub fn provider(&self) -> &Arc<ProviderSpec> {
        &self.provider
    }

    /// Effective API root, including any port or path override.
    #[must_use]
    pub fn base_url(&self) -> &BaseUrl {
        &self.base_url
    }

    /// The provider determines the wire protocol.
    #[must_use]
    pub fn dialect(&self) -> Dialect {
        self.provider.dialect
    }

    /// Checks the deployment identity and any explicit template opt-in.
    /// Set [`verified_template_switch`](runvil_types::ModelControls::verified_template_switch)
    /// only after verifying that this model honors both boolean values of
    /// `chat_template_kwargs.enable_thinking` on this server.
    ///
    /// # Errors
    /// Rejects another endpoint or provider. The template switch requires a
    /// switchable chat model on a custom Chat Completions route or NVIDIA NIM,
    /// and supports on/off only, without adaptive mode, effort or budgets.
    pub fn validate_model_info(&self, info: &ModelInfo) -> Result<(), Error> {
        let provider = self.provider.name.as_str();
        if info.id().server() != self.id() || info.provider().is_some_and(|name| name != provider) {
            return Err(Error::setup(
                "provider_config",
                "deployment profile must match the endpoint and provider",
            ));
        }
        if info.controls.verified_template_switch
            && (self.dialect() != Dialect::OpenAi
                || (provider != "nvidia" && provider_by_name(provider).is_some())
                || info.kind().is_some_and(|kind| kind != ModelKind::Chat)
                || info.thinking() != Some(ThinkingMode::Switchable)
                || info.controls.thinking_on != ThinkingOn::Enabled
                || info.adaptive_thinking()
                || !info.effort_levels().is_empty()
                || info.default_effort().is_some()
                || info.controls.budget_range.is_some())
        {
            return Err(Error::setup(
                "provider_config",
                "a verified template requires a compatible chat deployment with only a boolean thinking switch",
            ));
        }
        Ok(())
    }

    /// Credential to present, if the server requires one.
    #[must_use]
    pub fn key(&self) -> Option<&SecretString> {
        self.key.as_ref()
    }
}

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
                format!("base URL is not a valid URL: {error}"),
            )
        })?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(Error::setup(
                "invalid_config",
                "base URL must use the http or https scheme",
            ));
        }
        let loopback = match parsed.host() {
            None | Some(Host::Domain("")) => {
                return Err(Error::setup(
                    "invalid_config",
                    "base URL requires a server name or address",
                ));
            }
            // The parser lowercases HTTP(S) domain names, including `LOCALHOST`.
            Some(Host::Domain(domain)) => domain == "localhost",
            Some(Host::Ipv4(ip)) => ip.is_loopback(),
            Some(Host::Ipv6(ip)) => ip.is_loopback(),
        };
        if !parsed.username().is_empty() || parsed.password().is_some() {
            return Err(Error::setup(
                "invalid_config",
                "base URL must not embed credentials (user:pass@)",
            ));
        }
        if parsed.query().is_some() || parsed.fragment().is_some() {
            return Err(Error::setup(
                "invalid_config",
                "base URL must not include a query or fragment",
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
    use std::sync::Arc;

    use crate::{BaseUrl, Dialect, Endpoint, ProviderSpec, SecretString};
    use runvil_types::{ErrorCode, ErrorFact};

    #[test]
    fn endpoints_share_a_dynamic_provider_but_choose_their_own_address_and_key() {
        let provider = Arc::new(ProviderSpec {
            name: "unsloth".into(),
            display_name: "Unsloth".into(),
            base_url: BaseUrl::new("http://localhost:8888/v1").unwrap(),
            key_env: "UNSLOTH_STUDIO_AUTH_TOKEN".into(),
            dialect: Dialect::OpenAi,
        });
        let default = Endpoint::from_provider(Arc::clone(&provider), None).unwrap();
        let alternate = Endpoint::new(
            "unsloth-work",
            Arc::clone(&provider),
            BaseUrl::new("http://localhost:9999/v1/").unwrap(),
            Some(SecretString::new("test-only-secret").unwrap()),
        )
        .unwrap();
        assert!(Arc::ptr_eq(default.provider(), alternate.provider()));
        assert_eq!(default.id(), "unsloth");
        assert_eq!(default.base_url().url(), "http://localhost:8888/v1");
        assert!(default.key().is_none());
        assert_eq!(alternate.id(), "unsloth-work");
        assert_eq!(alternate.base_url().url(), "http://localhost:9999/v1");
        assert_eq!(alternate.key().unwrap().expose_secret(), "test-only-secret");
        assert!(!format!("{alternate:?}").contains("test-only-secret"));
        for id in ["", " ", "bad/name", "bad\nname", "two words"] {
            assert!(
                Endpoint::new(id, Arc::clone(&provider), provider.base_url.clone(), None).is_err()
            );
        }
    }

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
    fn base_url_validates_the_scheme_and_address() {
        for input in ["", "http://", "ftp://example.com/v1"] {
            let error = BaseUrl::new(input).expect_err("invalid base URL");
            assert_eq!(error.code, ErrorCode::InvalidValue);
            assert_eq!(error.facts[&ErrorFact::Reason], "invalid_config");
            assert_eq!(error.message, error.prose);
        }
        let error = BaseUrl::new("not a url").expect_err("malformed URL");
        assert_eq!(
            error.message,
            format!(
                "base URL is not a valid URL: {}",
                url::ParseError::RelativeUrlWithoutBase
            )
        );
        for address in ["127.0.0.1", "[::1]"] {
            let root = format!("http://{address}:8081/v1");
            let url = BaseUrl::new(&format!("  {root}/  ")).unwrap();
            assert!(url.is_loopback());
            assert_eq!(url.url(), root);
        }
    }

    #[test]
    fn rejected_urls_keep_credentials_out_of_diagnostics() {
        for url in [
            "not a URL private-key",
            "ftp://user:private-key@example.com",
            "https://private-key@example.com",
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
        assert_eq!(error.code, ErrorCode::InvalidValue);
        assert_eq!(error.facts[&ErrorFact::Reason], "empty_secret");
        assert_eq!(error.message, "secret must not be empty");
        assert_eq!(
            error.prose,
            "The secret is empty. Supply a non-empty secret."
        );
    }
}
