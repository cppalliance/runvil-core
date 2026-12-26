//! Endpoint and model role settings stored separately from API keys.

use std::collections::BTreeMap;
use std::sync::Arc;

use runvil_providers::{BaseUrl, Dialect, ProviderSpec, provider_by_name};
use runvil_types::{Error, ModelRole};
use serde::{Deserialize, Serialize};

use crate::catalog::{ProbeKind, ProviderCategory, ProviderEntry, ProviderKind, find_provider};

/// Model roles that can be assigned to model slugs.
pub const VALID_ROLES: [&str; ModelRole::ALL.len()] = {
    let mut roles = [""; ModelRole::ALL.len()];
    let mut i = 0;
    while i < roles.len() {
        roles[i] = ModelRole::ALL[i].as_str();
        i += 1;
    }
    roles
};

impl ProviderEntry {
    pub(crate) fn is_builtin(&self) -> bool {
        // Match identity only so editing display metadata never changes classification.
        find_provider(&self.id)
            .is_ok_and(|builtin| builtin.id == self.id && builtin.key_env == self.key_env)
    }

    /// Inference defaults for this credential entry, before URL overrides.
    /// Discovery and execution share the same dialect and provider identity.
    ///
    /// # Errors
    /// Rejects non-model services and invalid custom API roots.
    pub fn model_provider(&self) -> Result<Arc<ProviderSpec>, Error> {
        let invalid = || Error::setup("invalid_provider", "expected a direct model provider");
        if self.kind != ProviderKind::Model {
            return Err(invalid());
        }
        let dialect = match self.probe {
            ProbeKind::OpenaiModels | ProbeKind::OpenrouterKey => Dialect::OpenAi,
            ProbeKind::AnthropicModels => Dialect::Anthropic,
            ProbeKind::GeminiModels => Dialect::Gemini,
            ProbeKind::BraveSearch | ProbeKind::HuggingFaceWhoami => return Err(invalid()),
        };
        if self.is_builtin()
            && let Some(provider) = provider_by_name(&self.id)
        {
            return Ok(provider);
        }
        Ok(Arc::new(ProviderSpec {
            name: self.id.clone(),
            display_name: self.display_name.clone(),
            base_url: parse_base_url(&self.base_url)?,
            key_env: self.key_env.clone(),
            dialect: self.dialect.unwrap_or(dialect),
        }))
    }
}

/// One user-defined inference endpoint in the stored configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CustomEndpoint {
    pub(crate) id: String,
    pub(crate) display_name: String,
    pub(crate) base_url: String,
    #[serde(default)]
    pub(crate) dialect: Dialect,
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
            dialect: Some(self.dialect),
            probe: match self.dialect {
                Dialect::OpenAi | Dialect::OpenAiResponses => ProbeKind::OpenaiModels,
                Dialect::Anthropic => ProbeKind::AnthropicModels,
                Dialect::Gemini => ProbeKind::GeminiModels,
            },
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
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) mcp_servers: BTreeMap<String, crate::mcp::McpServerSpec>,
}

impl StoredConfig {
    pub(crate) fn is_empty(&self) -> bool {
        self.urls.is_empty()
            && self.custom.is_empty()
            && self.roles.is_empty()
            && self.mcp_servers.is_empty()
    }
}

/// Parses an HTTP or HTTPS API root and returns a normalized [`BaseUrl`] with
/// surrounding whitespace and trailing slashes removed.
///
/// # Errors
/// Returns `invalid_url` for an invalid URL, a scheme other than HTTP or HTTPS,
/// embedded credentials, a query or a fragment.
pub fn validate_http_base(raw: &str) -> Result<BaseUrl, Error> {
    parse_base_url(raw)
}

pub(crate) fn parse_base_url(raw: &str) -> Result<BaseUrl, Error> {
    BaseUrl::new(raw).map_err(|_| {
        Error::setup(
            "invalid_url",
            "enter an absolute HTTP or HTTPS endpoint URL without credentials, query or fragment",
        )
    })
}

/// Parses a role name (ignoring surrounding whitespace and ASCII case) into a
/// [`ModelRole`].
///
/// # Errors
/// Returns `invalid_role` when `raw` does not name one of [`VALID_ROLES`].
pub fn parse_role(raw: &str) -> Result<ModelRole, Error> {
    let trimmed = raw.trim();
    ModelRole::ALL
        .into_iter()
        .find(|role| role.as_str().eq_ignore_ascii_case(trimmed))
        .ok_or_else(|| {
            Error::setup(
                "invalid_role",
                format!(
                    "unknown model role; choose one of: {}",
                    VALID_ROLES.join(", ")
                ),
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
    if id == Dialect::OpenAiResponses.as_str() || find_provider(&id).is_ok() {
        return Err(Error::setup(
            "invalid_endpoint_id",
            "custom endpoint ID matches a built-in provider name, alias or key variable; choose another ID",
        ));
    }
    Ok(id)
}

/// Validates a custom endpoint and defaults a blank display name to its ID.
pub(crate) fn build_custom_endpoint(
    raw_id: &str,
    raw_display_name: &str,
    raw_base_url: &str,
    dialect: Dialect,
) -> Result<CustomEndpoint, Error> {
    let id = validate_custom_id(raw_id)?;
    let base_url = validate_http_base(raw_base_url)?.into();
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
        Dialect, ProbeKind, StoredConfig, VALID_ROLES, build_custom_endpoint, parse_role,
        validate_custom_id, validate_http_base,
    };

    #[test]
    fn normalizes_http_roots_and_rejects_credentials_without_echoing_input() {
        assert_eq!(
            validate_http_base(" HTTPS://EXAMPLE.TEST:443/v1/// ")
                .unwrap()
                .url(),
            "https://example.test/v1"
        );
        assert_eq!(
            validate_http_base("http://127.0.0.1:8080/").unwrap().url(),
            "http://127.0.0.1:8080"
        );
        for raw in [
            "synthetic-secret",
            "synthetic-secret://example.test",
            "https://synthetic-secret@example.test",
            "https://user:synthetic-secret@example.test",
            "https://example.test?key=synthetic-secret",
            "https://example.test#synthetic-secret",
        ] {
            let error = validate_http_base(raw).unwrap_err();
            assert_eq!(error.facts[&runvil_types::ErrorFact::Reason], "invalid_url");
            assert!(!format!("{error:?}").contains("synthetic-secret"));
        }
    }

    #[test]
    fn roles_are_case_insensitive_and_ids_reserve_provider_names() {
        for role in VALID_ROLES {
            let input = format!(" {} ", role.to_ascii_uppercase());
            assert_eq!(parse_role(&input).unwrap().as_str(), role);
        }
        assert!(parse_role("other").is_err());
        for invalid in ["", "-lab", "_lab", "lab box", "lab/box", "OpenAI", "GOOGLE"] {
            assert!(validate_custom_id(invalid).is_err());
        }
        assert!(validate_custom_id("gemini_api_key").is_err());
        assert!(validate_custom_id(&"a".repeat(48)).is_ok());
        assert!(validate_custom_id(&"a".repeat(49)).is_err());
    }

    #[test]
    fn custom_endpoints_keep_account_names_and_dialect_probes() {
        for (dialect, name, probe) in [
            (Dialect::OpenAi, "openai", ProbeKind::OpenaiModels),
            (
                Dialect::OpenAiResponses,
                "openai-responses",
                ProbeKind::OpenaiModels,
            ),
            (Dialect::Anthropic, "anthropic", ProbeKind::AnthropicModels),
            (Dialect::Gemini, "gemini", ProbeKind::GeminiModels),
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
            assert_eq!(entry.model_provider().unwrap().dialect, dialect);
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
        assert_eq!(settings.custom[0].dialect, Dialect::OpenAi);
    }
}
