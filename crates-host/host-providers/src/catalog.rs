//! Shared inference provider descriptions and built-in defaults.

use std::sync::{Arc, LazyLock};

use serde::{Deserialize, Serialize};

use crate::BaseUrl;

/// Wire dialect spoken by a provider's chat completion endpoint.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Dialect {
    /// OpenAI-compatible `POST <base_url>/chat/completions` endpoint.
    #[default]
    OpenAi,
    /// OpenAI Responses with client-managed conversation history.
    #[serde(rename = "openai-responses")]
    OpenAiResponses,
    /// Anthropic Messages API (`POST <base_url>/messages`).
    Anthropic,
    /// Google Gemini `generateContent` / `streamGenerateContent` API.
    Gemini,
}

impl Dialect {
    /// Wire name used by saved endpoint configurations.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OpenAi => "openai",
            Self::OpenAiResponses => "openai-responses",
            Self::Anthropic => "anthropic",
            Self::Gemini => "gemini",
        }
    }
}

/// Defaults shared by the configured endpoints of a built-in or custom provider.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderSpec {
    /// Canonical lowercase provider slug (for example `"anthropic"`).
    pub name: String,
    /// Human-readable display name.
    pub display_name: String,
    /// Default API root URL for chat requests.
    pub base_url: BaseUrl,
    /// Environment variable holding the provider's API key.
    pub key_env: String,
    /// Wire dialect spoken at [`Self::base_url`].
    pub dialect: Dialect,
}

/// Built-in cloud inference providers ordered by primary usage.
pub static ALL_PROVIDERS: LazyLock<Vec<Arc<ProviderSpec>>> = LazyLock::new(|| {
    use Dialect::{Anthropic, Gemini, OpenAi};
    let builtin = |name: &str, display: &str, url: &str, key: &str, dialect| {
        #[expect(
            clippy::expect_used,
            reason = "the catalog contains only literals checked by the catalog tests"
        )]
        let base_url = BaseUrl::new(url).expect("valid built-in provider URL");
        Arc::new(ProviderSpec {
            name: name.into(),
            display_name: display.into(),
            base_url,
            key_env: key.into(),
            dialect,
        })
    };
    vec![
        builtin(
            "anthropic",
            "Anthropic",
            "https://api.anthropic.com/v1",
            "ANTHROPIC_API_KEY",
            Anthropic,
        ),
        builtin(
            "openai",
            "OpenAI",
            "https://api.openai.com/v1",
            "OPENAI_API_KEY",
            OpenAi,
        ),
        builtin(
            "gemini",
            "Google Gemini",
            "https://generativelanguage.googleapis.com/v1beta",
            "GEMINI_API_KEY",
            Gemini,
        ),
        builtin(
            "openrouter",
            "OpenRouter",
            "https://openrouter.ai/api/v1",
            "OPENROUTER_API_KEY",
            OpenAi,
        ),
        builtin("xai", "xAI", "https://api.x.ai/v1", "XAI_API_KEY", OpenAi),
        builtin(
            "deepseek",
            "DeepSeek",
            "https://api.deepseek.com/v1",
            "DEEPSEEK_API_KEY",
            OpenAi,
        ),
        builtin(
            "groq",
            "Groq",
            "https://api.groq.com/openai/v1",
            "GROQ_API_KEY",
            OpenAi,
        ),
        builtin(
            "mistral",
            "Mistral",
            "https://api.mistral.ai/v1",
            "MISTRAL_API_KEY",
            OpenAi,
        ),
        builtin(
            "cohere",
            "Cohere",
            "https://api.cohere.ai/compatibility/v1",
            "COHERE_API_KEY",
            OpenAi,
        ),
        builtin(
            "qwen",
            "Qwen",
            "https://dashscope-intl.aliyuncs.com/compatible-mode/v1",
            "DASHSCOPE_API_KEY",
            OpenAi,
        ),
        builtin(
            "moonshot",
            "Moonshot",
            "https://api.moonshot.ai/v1",
            "MOONSHOT_API_KEY",
            OpenAi,
        ),
        builtin(
            "minimax",
            "MiniMax",
            "https://api.minimax.io/v1",
            "MINIMAX_API_KEY",
            OpenAi,
        ),
        builtin(
            "nvidia",
            "NVIDIA NIM",
            "https://integrate.api.nvidia.com/v1",
            "NVIDIA_API_KEY",
            OpenAi,
        ),
        builtin(
            "stepfun",
            "StepFun",
            "https://api.stepfun.ai/v1",
            "STEPFUN_API_KEY",
            OpenAi,
        ),
    ]
});

/// Looks up a built-in provider by canonical slug or common alias
/// (case-insensitive; `"google"` resolves to `"gemini"`).
#[must_use]
pub fn provider_by_name(name: &str) -> Option<Arc<ProviderSpec>> {
    let trimmed = name.trim();
    let canonical = if trimmed.eq_ignore_ascii_case("google") {
        "gemini"
    } else {
        trimmed
    };
    ALL_PROVIDERS
        .iter()
        .find(|spec| spec.name.eq_ignore_ascii_case(canonical))
        .cloned()
}

/// Splits a `<provider>/<model>` slug into its built-in [`ProviderSpec`] and
/// the upstream model identifier.
///
/// Splits at the first `/`, preserving nested slashes in providers such as
/// OpenRouter (`"openrouter/anthropic/claude-sonnet-4-5"`). Returns `None`
/// when `slug` has no `/`, has an empty upstream model name, or names an
/// unknown provider.
#[must_use]
pub fn resolve_model_slug(slug: &str) -> Option<(Arc<ProviderSpec>, &str)> {
    let (provider_part, model_part) = slug.trim().split_once('/')?;
    let upstream = model_part.trim();
    if upstream.is_empty() {
        return None;
    }
    let spec = provider_by_name(provider_part)?;
    Some((spec, upstream))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aliases_share_the_provider_and_dialects_keep_the_stored_spelling() {
        let google = provider_by_name("Google").unwrap();
        let gemini = provider_by_name("gemini").unwrap();
        assert!(Arc::ptr_eq(&google, &gemini));
        for (dialect, name) in [
            (Dialect::OpenAi, "openai"),
            (Dialect::OpenAiResponses, "openai-responses"),
            (Dialect::Gemini, "gemini"),
            (Dialect::Anthropic, "anthropic"),
        ] {
            assert_eq!(dialect.as_str(), name);
            assert_eq!(serde_json::to_value(dialect).unwrap(), name);
            assert_eq!(
                serde_json::from_value::<Dialect>(name.into()).unwrap(),
                dialect
            );
        }
    }

    #[test]
    fn resolves_primary_providers_and_aliases() {
        let (spec, model) = resolve_model_slug("anthropic/claude-sonnet-4-5").expect("anthropic");
        assert_eq!(spec.name, "anthropic");
        assert_eq!(spec.dialect, Dialect::Anthropic);
        assert_eq!(spec.key_env, "ANTHROPIC_API_KEY");
        assert_eq!(model, "claude-sonnet-4-5");

        let (spec, model) = resolve_model_slug("google/gemini-2.5-pro").expect("google alias");
        assert_eq!(spec.name, "gemini");
        assert_eq!(spec.dialect, Dialect::Gemini);
        assert_eq!(model, "gemini-2.5-pro");

        let (spec, model) =
            resolve_model_slug("openrouter/anthropic/claude-sonnet-4-5").expect("openrouter");
        assert_eq!(spec.name, "openrouter");
        assert_eq!(spec.dialect, Dialect::OpenAi);
        assert_eq!(model, "anthropic/claude-sonnet-4-5");
    }

    #[test]
    fn rejects_unknown_or_empty_slugs() {
        assert!(resolve_model_slug("claude-sonnet-4-5").is_none());
        assert!(resolve_model_slug("anthropic/").is_none());
        assert!(resolve_model_slug("anthropic/   ").is_none());
        assert!(resolve_model_slug("unknown-vendor/model").is_none());
    }
}
