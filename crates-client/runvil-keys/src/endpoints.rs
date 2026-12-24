//! Endpoint and model role settings stored separately from API keys.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use url::Url;

use crate::Error;
use crate::catalog::{ProbeKind, ProviderCategory, ProviderEntry, ProviderKind, catalog};

/// Model roles that can be assigned to model slugs.
pub const VALID_ROLES: [&str; 5] = ["default", "strong", "small", "fast", "creative"];

/// Wire dialect spoken by a custom inference endpoint.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CustomDialect {
    /// OpenAI-compatible `POST {base_url}/chat/completions`.
    #[default]
    Openai,
    /// Anthropic Messages `POST {base_url}/messages`.
    Anthropic,
    /// Google Gemini `generateContent` or `streamGenerateContent`.
    Gemini,
}

impl CustomDialect {
    /// Returns the lowercase dialect name used in stored settings.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Openai => "openai",
            Self::Anthropic => "anthropic",
            Self::Gemini => "gemini",
        }
    }

    pub(crate) const fn probe_kind(self) -> ProbeKind {
        match self {
            Self::Openai => ProbeKind::OpenaiModels,
            Self::Anthropic => ProbeKind::AnthropicModels,
            Self::Gemini => ProbeKind::GeminiModels,
        }
    }
}

/// One user-defined inference endpoint in the stored configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CustomEndpoint {
    pub(crate) id: String,
    pub(crate) display_name: String,
    pub(crate) base_url: String,
    #[serde(default)]
    pub(crate) dialect: CustomDialect,
}

impl CustomEndpoint {
    fn env_name(&self, suffix: &str) -> String {
        let upper: String = self
            .id
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() {
                    c.to_ascii_uppercase()
                } else {
                    '_'
                }
            })
            .collect();
        format!("RUNVIL_CUSTOM_{upper}_{suffix}")
    }

    pub(crate) fn key_env(&self) -> String {
        self.env_name("API_KEY")
    }

    pub(crate) fn url_env(&self) -> String {
        self.env_name("BASE_URL")
    }

    pub(crate) fn to_provider_entry(&self) -> ProviderEntry {
        ProviderEntry {
            id: self.id.clone(),
            aliases: Vec::new(),
            display_name: self.display_name.clone(),
            kind: ProviderKind::Model,
            category: ProviderCategory::Local,
            key_env: self.key_env(),
            url_env: self.url_env(),
            base_url: self.base_url.clone(),
            console_url: self.base_url.clone(),
            key_prefix: String::new(),
            probe: self.dialect.probe_kind(),
            oauth: None,
        }
    }
}

/// Non-key settings serialized as JSON and compressed for the `config` account.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct StoredConfig {
    #[serde(default)]
    pub(crate) urls: BTreeMap<String, String>,
    #[serde(default)]
    pub(crate) custom: Vec<CustomEndpoint>,
    #[serde(default)]
    pub(crate) roles: BTreeMap<String, String>,
}

impl StoredConfig {
    pub(crate) fn is_empty(&self) -> bool {
        self.urls.is_empty() && self.custom.is_empty() && self.roles.is_empty()
    }
}

/// Parses an HTTP or HTTPS API root and returns its normalized URL with
/// surrounding whitespace and trailing slashes removed.
///
/// # Errors
/// Returns an error for an invalid URL, a scheme other than HTTP or HTTPS,
/// or an embedded username or password.
pub fn validate_http_base(raw: &str) -> Result<String, Error> {
    let parsed = Url::parse(raw.trim()).map_err(|_| {
        Error::setup(
            "invalid_url",
            "invalid endpoint URL; enter an absolute HTTP or HTTPS URL",
        )
    })?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(Error::setup(
            "invalid_url",
            "endpoint URL must use HTTP or HTTPS",
        ));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(Error::setup(
            "invalid_url",
            "remove the username and password from the endpoint URL",
        ));
    }
    Ok(parsed.as_str().trim_end_matches('/').to_owned())
}

/// Resolves a role name to its canonical spelling.
pub(crate) fn validate_role_name(raw: &str) -> Result<&'static str, Error> {
    let trimmed = raw.trim();
    VALID_ROLES
        .into_iter()
        .find(|role| role.eq_ignore_ascii_case(trimmed))
        .ok_or_else(|| {
            Error::setup(
                "invalid_role",
                "unknown model role; use default, strong, small, fast or creative",
            )
        })
}

/// Validates and normalizes a custom endpoint ID.
pub(crate) fn validate_custom_id(raw: &str) -> Result<String, Error> {
    let id = raw.trim().to_ascii_lowercase();
    if id.is_empty() || id.len() > 48 {
        return Err(Error::setup(
            "invalid_endpoint_id",
            "custom endpoint ID must be 1 to 48 ASCII characters",
        ));
    }
    if !id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        || !id.as_bytes()[0].is_ascii_alphanumeric()
    {
        return Err(Error::setup(
            "invalid_endpoint_id",
            "start the endpoint ID with an ASCII letter or digit; use only ASCII letters, digits, hyphens and underscores",
        ));
    }
    if catalog().iter().any(|entry| {
        entry.id == id
            || entry
                .aliases
                .iter()
                .any(|alias| alias.eq_ignore_ascii_case(&id))
    }) {
        return Err(Error::setup(
            "invalid_endpoint_id",
            "custom endpoint ID matches a built-in provider name or alias; choose another ID",
        ));
    }
    Ok(id)
}

/// Validates a custom endpoint and defaults a blank display name to its ID.
pub(crate) fn build_custom_endpoint(
    raw_id: &str,
    raw_display_name: &str,
    raw_base_url: &str,
    dialect: CustomDialect,
) -> Result<CustomEndpoint, Error> {
    let id = validate_custom_id(raw_id)?;
    let base_url = validate_http_base(raw_base_url)?;
    let trimmed_title = raw_display_name.trim();
    let display_name = if trimmed_title.is_empty() {
        id.clone()
    } else {
        trimmed_title.to_owned()
    };
    Ok(CustomEndpoint {
        id,
        display_name,
        base_url,
        dialect,
    })
}

#[cfg(test)]
mod tests {
    use super::{
        CustomDialect, ProbeKind, StoredConfig, VALID_ROLES, build_custom_endpoint,
        validate_custom_id, validate_http_base, validate_role_name,
    };

    #[test]
    fn normalizes_http_roots_and_rejects_credentials_without_echoing_input() {
        assert_eq!(
            validate_http_base(" HTTPS://EXAMPLE.TEST:443/v1/// ").unwrap(),
            "https://example.test/v1"
        );
        assert_eq!(
            validate_http_base("http://127.0.0.1:8080/").unwrap(),
            "http://127.0.0.1:8080"
        );
        for raw in [
            "synthetic-secret",
            "synthetic-secret://example.test",
            "https://synthetic-secret@example.test",
            "https://user:synthetic-secret@example.test",
        ] {
            let error = validate_http_base(raw).unwrap_err();
            assert!(!format!("{error:?}").contains("synthetic-secret"));
        }
    }

    #[test]
    fn roles_are_case_insensitive_and_ids_reserve_provider_names() {
        for role in VALID_ROLES {
            let input = format!(" {} ", role.to_ascii_uppercase());
            assert_eq!(validate_role_name(&input).unwrap(), role);
        }
        assert!(validate_role_name("other").is_err());
        for invalid in ["", "-lab", "_lab", "lab box", "lab/box", "OpenAI", "GOOGLE"] {
            assert!(validate_custom_id(invalid).is_err());
        }
        assert!(validate_custom_id(&"a".repeat(48)).is_ok());
        assert!(validate_custom_id(&"a".repeat(49)).is_err());
    }

    #[test]
    fn custom_endpoints_keep_account_names_and_dialect_probes() {
        for (dialect, name, probe) in [
            (CustomDialect::Openai, "openai", ProbeKind::OpenaiModels),
            (
                CustomDialect::Anthropic,
                "anthropic",
                ProbeKind::AnthropicModels,
            ),
            (CustomDialect::Gemini, "gemini", ProbeKind::GeminiModels),
        ] {
            let endpoint =
                build_custom_endpoint(" Lab-Box_2 ", " ", "https://lab.test/v1/", dialect).unwrap();
            let entry = endpoint.to_provider_entry();
            assert_eq!(entry.id, "lab-box_2");
            assert_eq!(entry.display_name, entry.id);
            assert_eq!(entry.base_url, "https://lab.test/v1");
            assert_eq!(entry.key_env, "RUNVIL_CUSTOM_LAB_BOX_2_API_KEY");
            assert_eq!(entry.url_env, "RUNVIL_CUSTOM_LAB_BOX_2_BASE_URL");
            assert_eq!(entry.probe, probe);
            assert_eq!(dialect.as_str(), name);
            assert_eq!(serde_json::to_value(dialect).unwrap(), name);
        }
    }

    #[test]
    fn missing_settings_and_dialect_use_legacy_defaults() {
        let empty: StoredConfig = serde_json::from_str("{}").unwrap();
        assert!(empty.is_empty());
        let settings: StoredConfig = serde_json::from_str(
            r#"{"custom":[{"id":"lab","display_name":"Lab","base_url":"http://lab.test"}]}"#,
        )
        .unwrap();
        assert!(!settings.is_empty());
        assert_eq!(settings.custom[0].dialect, CustomDialect::Openai);
    }
}
