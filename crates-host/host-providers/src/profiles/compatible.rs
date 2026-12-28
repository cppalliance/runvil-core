//! Provider-specific Chat Completions routes at the API roots in `catalog`.

use runvil_types::ModelControlSupport::{Supported, Unsupported, WithoutThinking};
use runvil_types::ThinkingActivation;
use runvil_types::ThinkingSupport::{Always, Switchable};

use super::{EXTENDED, FULL, Profile, STANDARD, model};

// https://openrouter.ai/api/v1/models (2026-12-24: reasoning, supported_parameters)
// https://openrouter.ai/docs/guides/best-practices/reasoning-tokens-providers
// Use the router's own defaults and active supported_efforts, not upstream
// defaults or levels the router rounds. Opus 4.6 advertises supports_max_tokens;
// on 4.5 the documented manual mode applies. Both require an output cap.
pub(super) fn openrouter() -> Vec<Profile> {
    let mut rows = vec![
        model(&["openai/gpt-5.4-mini", "openai/gpt-5.4-nano"], Switchable)
            .limits(400_000, 128_000)
            .effort(EXTENDED, Some("medium"))
            .controls(|c| c.default_thinking = Some(false)),
        model(&["openai/gpt-5.4"], Switchable)
            .limits(1_050_000, 128_000)
            .effort(EXTENDED, Some("medium"))
            .controls(|c| c.default_thinking = Some(false)),
        model(&["openai/gpt-5.5"], Switchable)
            .limits(1_050_000, 128_000)
            .effort(EXTENDED, Some("medium"))
            .controls(|c| c.default_thinking = Some(true)),
        model(&["anthropic/claude-opus-4.5"], Switchable)
            .limits(200_000, 64_000)
            .budget(1024, 63_999)
            .controls(|c| {
                c.budget_below_max_tokens = true;
                c.temperature = WithoutThinking;
            }),
        model(&["anthropic/claude-opus-4.6"], Switchable)
            .limits(1_000_000, 128_000)
            .effort(&["low", "medium", "high", "max"], Some("high"))
            .budget(1024, 127_999)
            .controls(|c| {
                c.budget_below_max_tokens = true;
                c.default_thinking = Some(false);
                c.temperature = WithoutThinking;
            }),
        model(&["anthropic/claude-sonnet-4.6"], Switchable)
            .limits(1_000_000, 128_000)
            .effort(&["low", "medium", "high", "max"], Some("medium"))
            .controls(|c| c.temperature = WithoutThinking),
        model(
            &["anthropic/claude-opus-4.7", "anthropic/claude-opus-4.8"],
            Switchable,
        )
        .limits(1_000_000, 128_000)
        .effort(FULL, Some("high"))
        .controls(|c| c.default_thinking = Some(false)),
        model(
            &["anthropic/claude-opus-5.5", "anthropic/claude-sonnet-5.5"],
            Always,
        )
        .limits(1_000_000, 128_000)
        .effort(FULL, Some("high")),
        model(
            &["anthropic/claude-opus-5.6", "anthropic/claude-sonnet-5.6"],
            Always,
        )
        .limits(1_000_000, 128_000)
        .effort(FULL, Some("medium")),
        model(&["google/gemini-4-carbon", "google/gemini-4-argon"], Always)
            .limits(1_048_576, 943_718)
            .effort(STANDARD, Some("medium")),
        model(
            &["google/gemini-4-neon", "google/gemini-4-hydrogen"],
            Always,
        )
        .limits(1_048_576, 943_718)
        .effort(EXTENDED, Some("medium")),
        model(&["deepseek/deepseek-v4-pro"], Switchable)
            .limits(1_048_576, 393_216)
            .effort(&["high", "xhigh"], Some("high"))
            .controls(|c| c.temperature = WithoutThinking),
        model(&["deepseek/deepseek-v4.1-flash"], Switchable)
            .limits(1_048_576, 943_718)
            .effort(&["low", "high", "max"], Some("high"))
            .controls(|c| {
                c.default_thinking = Some(true);
                c.temperature = WithoutThinking;
            }),
        model(&["qwen/qwen4-max"], Switchable)
            .limits(1_000_000, 131_072)
            .effort(&["low", "high", "xhigh"], Some("high"))
            .controls(|c| {
                c.default_thinking = Some(true);
                c.temperature = Supported;
            }),
        model(&["x-ai/grok-4.7"], Always)
            .limits(500_000, 450_000)
            .effort(EXTENDED, Some("high"))
            .controls(|c| c.temperature = Supported),
        model(&["moonshotai/kimi-k3"], Switchable)
            .limits(1_048_576, 943_718)
            .effort(&["low", "high", "max"], Some("max"))
            .controls(|c| {
                c.default_thinking = Some(true);
                c.temperature = Supported;
            }),
        model(&["mistralai/mistral-large-4-0"], Switchable)
            .limits(1_048_576, 262_144)
            .effort(&["high"], Some("high"))
            .controls(|c| {
                c.default_thinking = Some(true);
                c.temperature = Supported;
            }),
    ];
    for row in &mut rows {
        row.controls.tools = Supported;
        if row.controls.temperature == runvil_types::ModelControlSupport::Unknown {
            row.controls.temperature = Unsupported;
        }
    }
    rows
}

// https://www.alibabacloud.com/help/en/model-studio/qwen-api-via-openai-chat-completions
// https://www.alibabacloud.com/help/en/model-studio/deep-thinking
// Only list actual levels, not compatibility spellings. The budget table
// retains positive values through 262144. Effort and budget are exclusive.
pub(super) fn qwen() -> Vec<Profile> {
    let hybrid = |ids| model(ids, Switchable).controls(|c| c.default_thinking = Some(true));
    vec![
        hybrid(&["qwen4-max", "qwen4-35b-a3b"])
            .effort(&["low", "high", "xhigh"], Some("high"))
            .budget(1, 262_144),
        hybrid(&[
            "qwen3.8-max",
            "qwen3.8-max-0902",
            "qwen3.8-flash",
            "qwen3.6-flash",
        ])
        .effort(&["low", "medium", "xhigh"], Some("xhigh"))
        .budget(1, 262_144),
        hybrid(&["qwen3.6-plus", "qwen3.5-plus", "qwen3.5-flash"]),
    ]
}

// https://docs.x.ai/developers/model-capabilities/text/reasoning
pub(super) fn xai() -> Vec<Profile> {
    vec![
        model(&["grok-4.3"], Switchable)
            .context(1_000_000)
            .effort(&["low", "medium"], Some("low"))
            .controls(|c| c.default_thinking = Some(true)),
        model(&["grok-4.5"], Always)
            .context(500_000)
            .effort(STANDARD, Some("high")),
        model(&["grok-4.6", "grok-4.7"], Always)
            .context(500_000)
            .effort(EXTENDED, Some("high")),
    ]
}

// https://api-docs.deepseek.com/guides/thinking_mode
// https://api-docs.deepseek.com/quick_start/pricing (explicit legacy Flash aliases)
pub(super) fn deepseek() -> Vec<Profile> {
    vec![
        model(
            &[
                "deepseek-flash",
                "deepseek-v4-flash",
                "deepseek-v4-flash-vision-exp",
                "deepseek-v4-pro",
            ],
            Switchable,
        )
        .limits(1_048_576, 393_216)
        .effort(&["low", "high", "max"], Some("high"))
        .controls(|c| {
            c.default_thinking = Some(true);
            c.temperature = WithoutThinking;
            c.tools = Supported;
        }),
    ]
}

// https://docs.mistral.ai/inference/conversations/reasoning
// Requires the chunk-list decoder (thinking + text). Small and Medium's
// "none" still thinks minimally, so it cannot satisfy a true off request.
pub(super) fn mistral() -> Vec<Profile> {
    vec![
        model(&["mistral-large-4-0"], Always).effort(STANDARD, None),
        model(&["mistral-small-2603", "mistral-medium-3-5"], Always)
            .context(262_144)
            .effort(&["high"], None)
            .controls(|c| c.tools = Supported),
    ]
}

// https://docs.cohere.com/docs/compatibility-api
// https://docs.cohere.com/docs/reasoning
// https://docs.cohere.com/docs/command-a-plus
pub(super) fn cohere() -> Vec<Profile> {
    let command = |ids| {
        model(ids, Switchable)
            .effort(&["high"], Some("high"))
            .controls(|c| {
                c.default_thinking = Some(true);
                c.thinking_on = ThinkingActivation::DefaultEffort;
                c.tools = Supported;
                c.temperature = Supported;
            })
    };
    vec![
        command(&["command-a-reasoning-08-2025"]).context(288_768),
        command(&["command-a-plus-05-2026"]).context(436_000),
    ]
}

// https://platform.kimi.ai/docs/api/chat
pub(super) fn moonshot() -> Vec<Profile> {
    vec![
        model(&["kimi-k2.6"], Switchable)
            .context(262_144)
            .controls(|c| {
                c.default_thinking = Some(true);
                c.temperature = Unsupported;
            }),
        model(&["kimi-k2.7-code", "kimi-k2.7-code-highspeed"], Always)
            .context(262_144)
            .controls(|c| c.temperature = Unsupported),
        model(&["kimi-k3", "kimi-k3.1-pro"], Always)
            .context(1_048_576)
            .effort(&["low", "high", "max"], Some("max"))
            .controls(|c| c.temperature = Unsupported),
    ]
}

// https://platform.minimax.io/docs/guides/text-models-matrix
// https://platform.minimax.io/docs/api-reference/text-openai-api
pub(super) fn minimax() -> Vec<Profile> {
    let mut rows = vec![
        model(&["MiniMax-M3"], Switchable).controls(|c| c.default_thinking = Some(true)),
        model(
            &["MiniMax-M3.1-Flash", "MiniMax-M4", "MiniMax-M4-Highspeed"],
            Always,
        )
        .effort(FULL, Some("max")),
    ];
    for row in &mut rows {
        row.context = Some(super::tokens(1_000_000));
        row.adaptive = true;
        row.controls.temperature = Unsupported;
    }
    rows
}

// https://console.groq.com/docs/reasoning
// https://console.groq.com/docs/models
pub(super) fn groq() -> Vec<Profile> {
    vec![
        model(&["openai/gpt-oss-20b", "openai/gpt-oss-120b"], Always)
            .limits(131_072, 65_536)
            .effort(STANDARD, None),
        model(&["qwen/qwen3.8-27b"], Switchable)
            .limits(131_072, 16_384)
            .effort(STANDARD, Some("medium"))
            .controls(|c| {
                c.default_thinking = Some(false);
                c.thinking_on = ThinkingActivation::DefaultEffort;
            }),
        model(&["meta-models/muse-spark-open"], Always)
            .limits(131_072, 131_072)
            .effort(EXTENDED, Some("xhigh")),
    ]
}

// https://platform.stepfun.ai/docs/en/guides/developer/reasoning
// https://platform.stepfun.ai/docs/en/api-reference/chat/chat-completion-create
pub(super) fn stepfun() -> Vec<Profile> {
    vec![
        model(&["step-3.5-flash", "step-3.5-flash-2603"], Always).effort(&["low", "high"], None),
        model(&["step-3.7-flash", "step-5-preview"], Always).effort(STANDARD, None),
        model(&["step-5"], Always).effort(FULL, None),
        model(&["deepseek-v4.1-flash"], Switchable)
            .effort(&["low", "high", "max"], Some("high"))
            .controls(|c| {
                c.default_thinking = Some(true);
                c.temperature = WithoutThinking;
            }),
    ]
}
