//! Built-in provider metadata and lookup by name, alias or key variable.

use std::sync::OnceLock;

use serde::{Deserialize, Serialize};

use runvil_types::Error;

const RAW_PROVIDERS_TOML: &str = include_str!("../providers.toml");

static CATALOG: OnceLock<Vec<ProviderEntry>> = OnceLock::new();

/// Service that accepts a provider's credential.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderKind {
    /// Direct model inference.
    Model,
    /// Web search.
    Search,
    /// Model and tokenizer downloads.
    Asset,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ProviderCategory {
    Frontier,
    Fast,
    Local,
    Tools,
}

/// Request a caller can use to verify a provider credential.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProbeKind {
    /// List models using the OpenAI API.
    OpenaiModels,
    /// List models using the Anthropic API.
    AnthropicModels,
    /// List models using the Gemini API.
    GeminiModels,
    /// Retrieve information about the current OpenRouter key.
    OpenrouterKey,
    /// Issue a Brave Search query.
    BraveSearch,
    /// Check the bearer token at the Hub's `/api/whoami-v2` endpoint.
    HuggingFaceWhoami,
}

/// Provider endpoints for an OAuth authorization code flow with PKCE.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OAuthPkceSpec {
    /// URL where the user authorizes access.
    pub authorize_url: String,
    /// URL where the caller exchanges the code and verifier for a credential.
    pub token_url: String,
}

/// Credential metadata for a built-in provider or custom endpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderEntry {
    /// Canonical lowercase provider identifier.
    pub id: String,
    /// Alternate lookup names, such as `"google"` for `"gemini"`.
    #[serde(default)]
    pub aliases: Vec<String>,
    /// Human-readable provider name.
    pub display_name: String,
    /// Service that accepts this credential.
    pub kind: ProviderKind,
    pub(crate) category: ProviderCategory,
    /// Name of the environment variable holding the API key.
    pub key_env: String,
    /// Name of the environment variable overriding the API root.
    pub url_env: String,
    /// Default API root URL.
    pub base_url: String,
    /// Key management page, or the API root for a custom endpoint.
    pub console_url: String,
    /// Key prefix hint for display, empty when unknown.
    #[serde(default)]
    pub key_prefix: String,
    /// How a caller can check the credential.
    pub probe: ProbeKind,
    /// Custom inference protocol, independent of the credential probe.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) dialect: Option<runvil_providers::Dialect>,
    /// Login endpoints for providers that support OAuth with PKCE.
    pub oauth: Option<OAuthPkceSpec>,
}

#[derive(Debug, Deserialize)]
struct RawCatalogFile {
    provider: Vec<ProviderEntry>,
}

fn parse_embedded_catalog() -> Vec<ProviderEntry> {
    let Ok(parsed) = toml::from_str::<RawCatalogFile>(RAW_PROVIDERS_TOML) else {
        return Vec::new();
    };
    parsed.provider
}

/// Returns built-in providers in the order declared in `providers.toml`.
#[must_use]
pub fn catalog() -> &'static [ProviderEntry] {
    CATALOG.get_or_init(parse_embedded_catalog)
}

/// Looks up a built-in provider by ID, alias or API key variable name.
/// Ignores surrounding whitespace and ASCII case.
///
/// # Errors
/// Returns an error if the query is empty or matches no built-in provider.
pub fn find_provider(query: &str) -> Result<&'static ProviderEntry, Error> {
    let trimmed = query.trim();
    catalog()
        .iter()
        .find(|entry| {
            entry.id.eq_ignore_ascii_case(trimmed)
                || entry.key_env.eq_ignore_ascii_case(trimmed)
                || entry
                    .aliases
                    .iter()
                    .any(|alias| alias.eq_ignore_ascii_case(trimmed))
        })
        .ok_or_else(|| {
            Error::setup(
                "unknown_provider",
                "unknown provider; use a built-in ID, alias or API key variable name",
            )
        })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use runvil_providers::ALL_PROVIDERS;

    use super::{ProbeKind, ProviderKind, catalog, find_provider};
    use crate::endpoints::validate_http_base;

    #[test]
    fn embedded_catalog_matches_cloud_providers_and_has_unique_keys() {
        let entries = catalog();
        let expected: BTreeSet<_> = ALL_PROVIDERS
            .iter()
            .map(|spec| spec.name.as_str())
            .chain(["unsloth", "runpod", "brave", "huggingface"])
            .collect();
        assert_eq!(
            entries
                .iter()
                .map(|entry| entry.id.as_str())
                .collect::<BTreeSet<_>>(),
            expected
        );
        let mut names = BTreeSet::new();
        let mut url_envs = BTreeSet::new();
        for entry in entries {
            for name in [&entry.id, &entry.key_env]
                .into_iter()
                .chain(&entry.aliases)
            {
                assert!(!name.trim().is_empty());
                assert!(names.insert(name.to_ascii_lowercase()), "duplicate {name}");
                assert_eq!(find_provider(name).expect("lookup by name"), entry);
            }
            assert!(url_envs.insert(&entry.url_env));
            validate_http_base(&entry.base_url).expect("valid API root");
            validate_http_base(&entry.console_url).expect("valid console URL");
        }

        for spec in ALL_PROVIDERS.iter() {
            let entry = find_provider(&spec.name).expect("provider present in providers.toml");
            assert_eq!(entry.kind, ProviderKind::Model);
            assert_eq!(entry.id, spec.name);
            assert_eq!(entry.display_name, spec.display_name);
            assert_eq!(entry.key_env, spec.key_env);
            assert_eq!(entry.base_url, spec.base_url.url());
        }
        let unsloth = find_provider("unsloth-desktop").expect("Unsloth alias");
        assert_eq!(unsloth.id, "unsloth");
        assert_eq!(unsloth.kind, ProviderKind::Model);
        let runpod = find_provider("runpod").expect("RunPod");
        assert_eq!(runpod.kind, ProviderKind::Model);
        assert_eq!(runpod.key_env, "RUNPOD_API_KEY");
        assert_eq!(find_provider("brave").unwrap().kind, ProviderKind::Search);
    }

    #[test]
    fn hugging_face_is_a_download_service() {
        let hub = find_provider(" HuggingFace ").unwrap();
        assert_eq!(hub.kind, ProviderKind::Asset);
        assert_eq!(hub.probe, ProbeKind::HuggingFaceWhoami);
        assert_eq!(hub.key_env, "HF_TOKEN");
        assert_eq!(hub.url_env, "HF_ENDPOINT");
        assert_eq!(hub.base_url, "https://huggingface.co");
        assert_eq!(find_provider("HF").unwrap(), hub);
        assert_eq!(find_provider("hf_token").unwrap(), hub);
        assert!(hub.model_provider().is_err());
    }

    #[test]
    fn lookup_normalizes_names_and_keeps_unknown_input_private() {
        for query in [" Gemini ", "GoOgLe", "gemini_api_key"] {
            assert_eq!(find_provider(query).unwrap().id, "gemini");
        }
        assert!(find_provider("  ").is_err());
        let error = find_provider("synthetic-secret").unwrap_err();
        assert!(!format!("{error:?}").contains("synthetic-secret"));
    }

    #[test]
    fn openrouter_exposes_probe_and_login_endpoints() {
        let entry = find_provider("openrouter").unwrap();
        assert_eq!(entry.probe, ProbeKind::OpenrouterKey);
        let oauth = entry.oauth.as_ref().expect("OpenRouter supports PKCE");
        assert_eq!(oauth.authorize_url, "https://openrouter.ai/auth");
        assert_eq!(oauth.token_url, "https://openrouter.ai/api/v1/auth/keys");
    }
}
