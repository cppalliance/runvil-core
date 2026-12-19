//! Built-in static catalog of cloud inference providers: wire dialect, API
//! base URL, and default API key environment variable for direct inference.

/// Wire dialect spoken by a provider's chat completion endpoint.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Dialect {
    /// OpenAI-compatible `POST <base_url>/chat/completions` endpoint.
    OpenAi,
    /// Anthropic Messages API (`POST <base_url>/messages`).
    Anthropic,
    /// Google Gemini `generateContent` / `streamGenerateContent` API.
    Gemini,
}

/// Static descriptor for one cloud inference provider.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProviderSpec {
    /// Canonical lowercase provider slug (for example `"anthropic"`).
    pub name: &'static str,
    /// Human-readable display name.
    pub display_name: &'static str,
    /// Default API root URL for chat requests.
    pub base_url: &'static str,
    /// Environment variable holding the provider's API key.
    pub key_env: &'static str,
    /// Wire dialect spoken at [`Self::base_url`].
    pub dialect: Dialect,
}

/// Built-in cloud inference providers ordered by primary usage.
pub const ALL_PROVIDERS: &[ProviderSpec] = &[
    ProviderSpec {
        name: "anthropic",
        display_name: "Anthropic",
        base_url: "https://api.anthropic.com/v1",
        key_env: "ANTHROPIC_API_KEY",
        dialect: Dialect::Anthropic,
    },
    ProviderSpec {
        name: "openai",
        display_name: "OpenAI",
        base_url: "https://api.openai.com/v1",
        key_env: "OPENAI_API_KEY",
        dialect: Dialect::OpenAi,
    },
    ProviderSpec {
        name: "gemini",
        display_name: "Google Gemini",
        base_url: "https://generativelanguage.googleapis.com/v1beta",
        key_env: "GEMINI_API_KEY",
        dialect: Dialect::Gemini,
    },
    ProviderSpec {
        name: "openrouter",
        display_name: "OpenRouter",
        base_url: "https://openrouter.ai/api/v1",
        key_env: "OPENROUTER_API_KEY",
        dialect: Dialect::OpenAi,
    },
    ProviderSpec {
        name: "xai",
        display_name: "xAI",
        base_url: "https://api.x.ai/v1",
        key_env: "XAI_API_KEY",
        dialect: Dialect::OpenAi,
    },
    ProviderSpec {
        name: "deepseek",
        display_name: "DeepSeek",
        base_url: "https://api.deepseek.com/v1",
        key_env: "DEEPSEEK_API_KEY",
        dialect: Dialect::OpenAi,
    },
    ProviderSpec {
        name: "groq",
        display_name: "Groq",
        base_url: "https://api.groq.com/openai/v1",
        key_env: "GROQ_API_KEY",
        dialect: Dialect::OpenAi,
    },
    ProviderSpec {
        name: "mistral",
        display_name: "Mistral",
        base_url: "https://api.mistral.ai/v1",
        key_env: "MISTRAL_API_KEY",
        dialect: Dialect::OpenAi,
    },
    ProviderSpec {
        name: "cohere",
        display_name: "Cohere",
        base_url: "https://api.cohere.ai/compatibility/v1",
        key_env: "COHERE_API_KEY",
        dialect: Dialect::OpenAi,
    },
    ProviderSpec {
        name: "qwen",
        display_name: "Qwen",
        base_url: "https://dashscope-intl.aliyuncs.com/compatible-mode/v1",
        key_env: "DASHSCOPE_API_KEY",
        dialect: Dialect::OpenAi,
    },
    ProviderSpec {
        name: "moonshot",
        display_name: "Moonshot",
        base_url: "https://api.moonshot.ai/v1",
        key_env: "MOONSHOT_API_KEY",
        dialect: Dialect::OpenAi,
    },
    ProviderSpec {
        name: "minimax",
        display_name: "MiniMax",
        base_url: "https://api.minimax.io/v1",
        key_env: "MINIMAX_API_KEY",
        dialect: Dialect::OpenAi,
    },
    ProviderSpec {
        name: "nvidia",
        display_name: "NVIDIA NIM",
        base_url: "https://integrate.api.nvidia.com/v1",
        key_env: "NVIDIA_API_KEY",
        dialect: Dialect::OpenAi,
    },
    ProviderSpec {
        name: "stepfun",
        display_name: "StepFun",
        base_url: "https://api.stepfun.ai/v1",
        key_env: "STEPFUN_API_KEY",
        dialect: Dialect::OpenAi,
    },
];

/// Looks up a built-in provider by canonical slug or common alias
/// (case-insensitive; `"google"` resolves to `"gemini"`).
#[must_use]
pub fn provider_by_name(name: &str) -> Option<&'static ProviderSpec> {
    let trimmed = name.trim();
    let canonical = if trimmed.eq_ignore_ascii_case("google") {
        "gemini"
    } else {
        trimmed
    };
    ALL_PROVIDERS
        .iter()
        .find(|spec| spec.name.eq_ignore_ascii_case(canonical))
}

/// Splits a `<provider>/<model>` slug into its built-in [`ProviderSpec`] and
/// the upstream model identifier.
///
/// Splits at the first `/`, preserving nested slashes in providers such as
/// OpenRouter (`"openrouter/anthropic/claude-sonnet-4-5"`). Returns `None`
/// when `slug` has no `/`, has an empty upstream model name, or names an
/// unknown provider.
#[must_use]
pub fn resolve_model_slug(slug: &str) -> Option<(&'static ProviderSpec, &str)> {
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
