//! Human-friendly model base-name normalization and context/reasoning badges.

use std::num::NonZeroU32;

use runvil_types::{InferenceOptions, ModelDescriptor, ThinkingEffort, ThinkingRequest};

/// Formats a clean human-readable base model title.
///
/// Prefers an explicit `display_name` when non-blank (stripping aggregator
/// `"Vendor: "` prefixes on OpenRouter). Falls back to normalizing `model_id`
/// for local, custom, or unlisted deployments.
#[must_use]
pub fn format_base_name(
    provider: Option<&str>,
    model_id: &str,
    display_name: Option<&str>,
) -> String {
    if let Some(name) = display_name.map(str::trim).filter(|s| !s.is_empty()) {
        if provider == Some("openrouter") {
            return clean_openrouter(name);
        }
        return name.to_owned();
    }
    synthesize(provider, model_id)
}

/// Formats a model display label with optional compact context and effective
/// reasoning badges (for example `"Gemini 4 Carbon 1M"` or
/// `"Gemini 4 Carbon 1M Low"`).
#[must_use]
pub fn format_model_label(info: &ModelDescriptor, options: Option<&InferenceOptions>) -> String {
    let mut out = format_base_name(info.provider(), info.id().name(), info.display_name());
    if let Some(context) = info.context() {
        let badge = format_tokens_badge(context);
        if !ends_with_word(&out, &badge) {
            out.push(' ');
            out.push_str(&badge);
        }
    }
    if let Some(options) = options {
        if options.thinking == Some(ThinkingRequest::Disabled) {
            out.push_str(" Off");
        }
        if let Some(ThinkingEffort::Exact(level)) = &options.effort {
            let badge = format_effort_badge(level);
            if !badge.is_empty() {
                out.push(' ');
                out.push_str(&badge);
            }
        } else if let Some(budget) = options.thinking_budget {
            out.push(' ');
            out.push_str(&format_tokens_badge(budget));
        }
    }
    out
}

fn ends_with_word(text: &str, word: &str) -> bool {
    text.rsplit_once(' ')
        .map_or(text, |(_, last)| last)
        .eq_ignore_ascii_case(word)
}

fn format_tokens_badge(tokens: NonZeroU32) -> String {
    let n = u64::from(tokens.get());
    if n >= 1_000_000 {
        if n.is_multiple_of(1_048_576) {
            return format!("{}M", n / 1_048_576);
        }
        return format!("{}M", (n + 500_000) / 1_000_000);
    }
    if n >= 1_000 {
        if n.is_multiple_of(1_024) && (n / 1_024).is_power_of_two() {
            return format!("{}K", n / 1_024);
        }
        let k = (n + 500) / 1_000;
        if k >= 1_000 {
            return format!("{}M", k / 1_000);
        }
        return format!("{k}K");
    }
    n.to_string()
}

fn format_effort_badge(level: &str) -> String {
    let trimmed = level.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed.eq_ignore_ascii_case("xhigh") {
        return "XHigh".to_owned();
    }
    title_case(trimmed)
}

fn clean_openrouter(name: &str) -> String {
    let trimmed = name.trim();
    if let Some((prefix, rest)) = trimmed.split_once(": ")
        && !prefix.is_empty()
        && !prefix.contains('/')
        && !rest.is_empty()
    {
        return rest.trim().to_owned();
    }
    trimmed.to_owned()
}

fn synthesize(provider: Option<&str>, id: &str) -> String {
    let trimmed = id.trim();
    if trimmed.is_empty() || is_uuid(trimmed) {
        return trimmed.to_owned();
    }
    let mut core = trimmed;
    if let Some((_, rest)) = core.rsplit_once('/')
        && !rest.is_empty()
    {
        core = rest;
    } else if provider == Some("bedrock")
        && let Some((_, rest)) = core.split_once('.')
        && !rest.is_empty()
    {
        core = rest;
    }
    if let Some((base, _)) = core.split_once(':')
        && !base.is_empty()
    {
        core = base;
    }
    core = strip_trailing_date(core);
    format_tokens(core)
}

fn is_uuid(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() == 36
        && bytes[8] == b'-'
        && bytes[13] == b'-'
        && bytes[18] == b'-'
        && bytes[23] == b'-'
        && bytes
            .iter()
            .enumerate()
            .all(|(i, b)| matches!(i, 8 | 13 | 18 | 23) || b.is_ascii_hexdigit())
}

fn strip_trailing_date(s: &str) -> &str {
    // `-YYYY-MM-DD` (11 bytes)
    if s.len() > 11 && s.is_ascii() {
        let tail = &s[s.len() - 11..];
        if tail.as_bytes()[0] == b'-'
            && tail.as_bytes()[5] == b'-'
            && tail.as_bytes()[8] == b'-'
            && tail[1..5].bytes().all(|b| b.is_ascii_digit())
            && tail[6..8].bytes().all(|b| b.is_ascii_digit())
            && tail[9..11].bytes().all(|b| b.is_ascii_digit())
        {
            return &s[..s.len() - 11];
        }
    }
    // `-YYYYMMDD` (9 bytes)
    if s.len() > 9 && s.is_ascii() {
        let tail = &s[s.len() - 9..];
        if tail.as_bytes()[0] == b'-' && tail[1..].bytes().all(|b| b.is_ascii_digit()) {
            return &s[..s.len() - 9];
        }
    }
    // `-MM-YYYY` (8 bytes)
    if s.len() > 8 && s.is_ascii() {
        let tail = &s[s.len() - 8..];
        if tail.as_bytes()[0] == b'-'
            && tail.as_bytes()[3] == b'-'
            && tail[1..3].bytes().all(|b| b.is_ascii_digit())
            && tail[4..8].bytes().all(|b| b.is_ascii_digit())
        {
            return &s[..s.len() - 8];
        }
    }
    s
}

fn format_tokens(core: &str) -> String {
    let raw: Vec<&str> = core
        .split(['-', '_'])
        .filter(|part| !part.is_empty())
        .collect();
    let mut parts = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        let token = raw[i];
        let lower = token.to_ascii_lowercase();
        if lower == "gpt"
            && let Some(&next) = raw.get(i + 1)
            && is_version_token_o(next)
        {
            parts.push(format!("GPT-{next}"));
            i += 2;
            continue;
        }
        if lower == "dall"
            && raw
                .get(i + 1)
                .is_some_and(|next| next.eq_ignore_ascii_case("e"))
        {
            parts.push("DALL-E".to_owned());
            i += 2;
            continue;
        }
        if let Some(rest) = lower.strip_prefix("qwen")
            && !rest.is_empty()
            && is_version_token(rest)
        {
            parts.push(format!("Qwen {rest}"));
            i += 1;
            continue;
        }
        parts.push(format_single_token(token, &lower));
        i += 1;
    }
    parts.join(" ")
}

fn format_single_token(token: &str, lower: &str) -> String {
    if let Some(known) = known_token(lower) {
        return known.to_owned();
    }
    if is_param_or_context_size(lower) || is_short_series_code(lower) {
        return token.to_ascii_uppercase();
    }
    if is_version_token_o(lower) {
        return lower.to_owned();
    }
    title_case(token)
}

fn known_token(lower: &str) -> Option<&'static str> {
    Some(match lower {
        "gpt" => "GPT",
        "claude" => "Claude",
        "gemini" => "Gemini",
        "grok" => "Grok",
        "deepseek" => "DeepSeek",
        "llama" => "Llama",
        "qwen" => "Qwen",
        "qwq" => "QwQ",
        "minimax" => "MiniMax",
        "ernie" => "ERNIE",
        "kimi" => "Kimi",
        "command" => "Command",
        "step" => "Step",
        "mistral" => "Mistral",
        "ministral" => "Ministral",
        "codestral" => "Codestral",
        "pixtral" => "Pixtral",
        "magistral" => "Magistral",
        "mixtral" => "Mixtral",
        "devstral" => "Devstral",
        "whisper" => "Whisper",
        "sora" => "Sora",
        "o1" => "o1",
        "o3" => "o3",
        "o4" => "o4",
        "tts" => "TTS",
        "stt" => "STT",
        "asr" => "ASR",
        "rt" => "RT",
        "vl" => "VL",
        "oss" => "OSS",
        "hd" => "HD",
        "it" => "IT",
        "ai" => "AI",
        "pro" => "Pro",
        "flash" => "Flash",
        "lite" => "Lite",
        "mini" => "Mini",
        "nano" => "Nano",
        _ => return None,
    })
}

fn is_version_token(token: &str) -> bool {
    !token.is_empty()
        && token.bytes().all(|b| b.is_ascii_digit() || b == b'.')
        && token.bytes().any(|b| b.is_ascii_digit())
}

fn is_version_token_o(token: &str) -> bool {
    is_version_token(token.strip_suffix('o').unwrap_or(token))
}

fn is_param_or_context_size(lower: &str) -> bool {
    let trimmed = lower.strip_prefix('a').unwrap_or(lower);
    let Some(num) = trimmed.strip_suffix(['b', 'k', 'm']) else {
        return false;
    };
    is_version_token(num)
}

fn is_short_series_code(lower: &str) -> bool {
    let bytes = lower.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && is_version_token(&lower[1..])
}

fn title_case(token: &str) -> String {
    let mut chars = token.chars();
    let Some(first) = chars.next() else {
        return String::new();
    };
    let mut out = String::with_capacity(token.len());
    out.extend(first.to_uppercase());
    out.push_str(chars.as_str());
    out
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;

    use runvil_types::{
        InferenceOptions, ModelDescriptor, ModelId, ThinkingEffort, ThinkingRequest,
    };

    use super::*;

    fn desc(
        provider: &str,
        name: &str,
        context: Option<u32>,
        display: Option<&str>,
    ) -> ModelDescriptor {
        let mut info = ModelDescriptor::new(
            ModelId::new(provider, name).expect("valid id"),
            "",
            context.and_then(NonZeroU32::new),
            None,
        )
        .with_provider(provider);
        if let Some(title) = display {
            info = info.with_display_name(title);
        }
        info
    }

    #[test]
    fn base_name_prefers_sheet_display_name_and_synthesizes_unlisted_slugs() {
        assert_eq!(
            format_base_name(Some("gemini"), "gemini-4-carbon", Some("Gemini 4 Carbon")),
            "Gemini 4 Carbon"
        );
        assert_eq!(
            format_base_name(
                Some("openrouter"),
                "google/gemini-4-carbon",
                Some("Google: Gemini 4 Carbon"),
            ),
            "Gemini 4 Carbon"
        );
        assert_eq!(
            format_base_name(Some("openai"), "gpt-5.4-2026-03-05", None),
            "GPT-5.4"
        );
        assert_eq!(
            format_base_name(Some("ollama"), "meta/qwen3-vl-70b-instruct:free", None),
            "Qwen 3 VL 70B Instruct"
        );
    }

    #[test]
    fn model_label_appends_binary_and_decimal_context_and_reasoning_badges() {
        let carbon = desc(
            "gemini",
            "gemini-4-carbon",
            Some(1_048_576),
            Some("Gemini Carbon"),
        );
        assert_eq!(format_model_label(&carbon, None), "Gemini Carbon 1M");

        let low = InferenceOptions::default().with_effort(ThinkingEffort::from("low"));
        assert_eq!(
            format_model_label(&carbon, Some(&low)),
            "Gemini Carbon 1M Low"
        );

        let xhigh = InferenceOptions::default().with_effort(ThinkingEffort::from("xhigh"));
        assert_eq!(
            format_model_label(&carbon, Some(&xhigh)),
            "Gemini Carbon 1M XHigh"
        );

        let off = InferenceOptions::default().with_thinking(ThinkingRequest::Disabled);
        assert_eq!(
            format_model_label(&carbon, Some(&off)),
            "Gemini Carbon 1M Off"
        );

        let budgeted = InferenceOptions::default()
            .with_thinking_budget(NonZeroU32::new(16_384).expect("non-zero"));
        assert_eq!(
            format_model_label(&carbon, Some(&budgeted)),
            "Gemini Carbon 1M 16K"
        );

        let claude = desc(
            "anthropic",
            "claude-opus-5-6",
            Some(200_000),
            Some("Claude Opus 5.6"),
        );
        assert_eq!(format_model_label(&claude, None), "Claude Opus 5.6 200K");

        let local = desc("vllm", "llama-3.3-70b", Some(131_072), None);
        assert_eq!(format_model_label(&local, None), "Llama 3.3 70B 128K");

        let small = desc("vllm", "small-32k", Some(32_768), Some("Small 32K"));
        assert_eq!(format_model_label(&small, None), "Small 32K");

        let near_million = desc("vllm", "near-1m", Some(999_999), Some("Near"));
        assert_eq!(format_model_label(&near_million, None), "Near 1M");

        let huge = desc("vllm", "huge", Some(u32::MAX), Some("Huge"));
        assert_eq!(format_model_label(&huge, None), "Huge 4295M");
    }
}
