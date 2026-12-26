//! Built-in Google, Anthropic and OpenAI API versions.

use runvil_types::ModelControlSupport::{Supported, Unsupported, WithoutThinking};
use runvil_types::ThinkingSupport::{Always, Never, Switchable};
use runvil_types::{ContextWindowLayout, ModelControls, SamplingTemperature, ThinkingActivation};

use super::{EXTENDED, FULL, Names, Profile, STANDARD, model, tokens};

// v1beta streamGenerateContent. The sheet's 32,768 on Carbon and Argon is
// the non-streaming hop limit. Use one streaming hop, not long decode.
// https://ai.google.dev/gemini-api/docs/thinking
// https://ai.google.dev/gemini-api/docs/gemini-3
// https://ai.google.dev/gemini-api/docs/whats-new-gemini-3.5
// The November 22 thinking reference (Gemini GG33, GG34) also covers
// Argon and the 2.5 numeric controls. Zero is off, -1 is dynamic.
pub(super) fn gemini() -> Vec<Profile> {
    let flash: Names = &["minimal", "low", "medium", "high"];
    let independent = |c: &mut ModelControls| {
        c.context_kind = ContextWindowLayout::Independent;
        c.temperature = Supported;
    };
    let modern = |ids| model(ids, Always).controls(|c| c.temperature = Unsupported);
    let flash3 = |ids| modern(ids).controls(|c| c.context_kind = ContextWindowLayout::Independent);
    let mut rows = vec![
        modern(&["gemini-4-carbon", "gemini-4-argon"]).effort(STANDARD, Some("medium")),
        modern(&["gemini-4-neon", "gemini-4-hydrogen"]).effort(EXTENDED, Some("high")),
        modern(&["gemini-helium"])
            .effort(&["minimal", "low", "medium", "high", "xhigh"], Some("high")),
        flash3(&["gemini-3.8-flash"]).effort(STANDARD, Some("medium")),
        flash3(&["gemini-3.6-flash", "gemini-3.5-flash"]).effort(flash, Some("medium")),
        flash3(&["gemini-3.5-flash-lite"]).effort(flash, Some("minimal")),
        model(&["gemini-3.1-flash-lite"], Always)
            .controls(independent)
            .effort(flash, Some("minimal")),
        model(&["gemini-3.1-pro-preview"], Always)
            .controls(independent)
            .effort(STANDARD, Some("high")),
        model(&["gemini-3-flash-preview"], Always)
            .controls(independent)
            .effort(flash, Some("high")),
        model(&["gemini-3-pro-preview"], Always)
            .controls(independent)
            .effort(&["low", "high"], Some("high")),
        model(&["gemini-2.5-pro"], Always)
            .controls(independent)
            .budget(128, 32_768),
        model(&["gemini-2.5-flash"], Switchable)
            .controls(independent)
            .budget(1, 24_576)
            .controls(|c| c.default_thinking = Some(true)),
        model(&["gemini-2.5-flash-lite"], Switchable)
            .controls(independent)
            .budget(512, 24_576)
            .controls(|c| c.default_thinking = Some(false)),
    ];
    for row in &mut rows {
        row.context = Some(tokens(1_048_576));
        row.output = Some(tokens(65_536));
        row.controls.tools = Supported;
        row.adaptive = row.controls.budget_range.is_some();
    }
    rows
}

// Messages 2023-06-01. The sheet covers through 5.5. The model overview
// supplies 5.6, and the November 22 configuration table (AN20) Sonnet 4.5.
// https://platform.claude.com/docs/en/about-claude/models/overview
// https://platform.claude.com/docs/en/build-with-claude/thinking/reference/configuration
// https://platform.claude.com/docs/en/build-with-claude/effort
// https://platform.claude.com/docs/en/build-with-claude/extended-thinking
pub(super) fn anthropic() -> Vec<Profile> {
    let manual = |ids| {
        model(ids, Switchable)
            .limits(200_000, 64_000)
            .budget(1024, 63_999)
            .controls(|c| c.thinking_on = ThinkingActivation::Budget(tokens(1024)))
    };
    let adaptive = |ids, mode| {
        let mut row = model(ids, mode).limits(1_000_000, 128_000);
        row.adaptive = true;
        row
    };
    let mut rows = vec![
        manual(&["claude-opus-4-5", "claude-opus-4-5-20251101"])
            .effort(STANDARD, Some("high"))
            .controls(|c| {
                c.effort_with_budget = true;
                c.effort_when_off = true;
            }),
        manual(&[
            "claude-sonnet-4-5",
            "claude-sonnet-4-5-20250929",
            "claude-haiku-4-5",
            "claude-haiku-4-5-20251001",
        ]),
        adaptive(&["claude-opus-4-6", "claude-sonnet-4-6"], Switchable)
            .effort(&["low", "medium", "high", "max"], Some("high"))
            .budget(1024, 127_999)
            .controls(|c| c.effort_when_off = true),
        adaptive(&["claude-opus-4-7", "claude-opus-4-8"], Switchable)
            .effort(FULL, Some("high"))
            .controls(|c| c.effort_when_off = true),
        adaptive(&["claude-sonnet-5"], Switchable)
            .effort(FULL, Some("high"))
            .controls(|c| {
                c.default_thinking = Some(true);
                c.effort_when_off = true;
            }),
        // Off fails at xhigh and max on these two. A single capability
        // flag cannot describe that subset: keep off plus effort disabled.
        adaptive(&["claude-opus-5"], Switchable)
            .effort(FULL, Some("high"))
            .controls(|c| c.default_thinking = Some(true)),
        adaptive(&["claude-haiku-5-5"], Switchable)
            .effort(FULL, Some("medium"))
            .controls(|c| c.default_thinking = Some(true)),
        adaptive(
            &[
                "claude-sonnet-5-5",
                "claude-fable-5",
                "claude-fable-5-1",
                "claude-fable-5-2",
            ],
            Always,
        )
        .effort(FULL, Some("high")),
        adaptive(
            &["claude-opus-5-5", "claude-opus-5-6", "claude-sonnet-5-6"],
            Always,
        )
        .effort(FULL, Some("medium")),
    ];
    for row in &mut rows {
        let c = &mut row.controls;
        c.tools = Supported;
        c.default_max_tokens = Some(crate::anthropic::DEFAULT_MAX_TOKENS);
        c.budget_below_max_tokens = c.budget_range.is_some();
        if row.mode == Switchable {
            c.default_thinking.get_or_insert(false);
        }
        if c.budget_range.is_some() {
            c.temperature = WithoutThinking;
            let Ok(limit) = SamplingTemperature::new(1.0) else {
                unreachable!("1.0 is within the portable sampling range");
            };
            c.max_temperature = Some(limit);
        } else {
            c.temperature = Unsupported;
        }
    }
    rows
}

// Chat Completions v1. Snapshots, limits and effort sets:
// https://developers.openai.com/api/docs/models/gpt-5.4-mini (and each ID below)
// https://developers.openai.com/api/docs/guides/latest-model/gpt-5.4
// https://developers.openai.com/api/docs/guides/migrate-to-responses
// https://developers.openai.com/api/reference/resources/chat/subresources/completions/methods/create
pub(super) fn openai() -> Vec<Profile> {
    // Medium is our active selection for an explicit on request. On 5.1
    // through 5.4 the provider default for an omitted selection is off.
    let gpt = |ids, levels, window, on| {
        model(ids, Switchable)
            .limits(window, 128_000)
            .effort(levels, Some("medium"))
            .controls(|c| {
                c.thinking_on = ThinkingActivation::DefaultEffort;
                c.default_thinking = Some(on);
                c.temperature = WithoutThinking;
                c.tools = Supported;
            })
    };
    vec![
        model(&["gpt-4.1-mini", "gpt-4.1-mini-2025-04-14"], Never)
            .limits(1_047_576, 32_768)
            .controls(|c| {
                c.tools = Supported;
                c.temperature = Supported;
            }),
        model(&["gpt-5", "gpt-5-2025-08-07"], Always)
            .limits(400_000, 128_000)
            .effort(&["minimal", "low", "medium", "high"], Some("medium"))
            .controls(|c| {
                c.max_input = Some(tokens(272_000));
                c.temperature = Unsupported;
                c.tools = Supported;
            }),
        gpt(&["gpt-5.1", "gpt-5.1-2025-11-13"], STANDARD, 400_000, false),
        gpt(&["gpt-5.2", "gpt-5.2-2025-12-11"], EXTENDED, 400_000, false),
        // The Chat Completions restriction starts at 5.4. A model may
        // support tools and reasoning individually but not together.
        // https://developers.openai.com/api/docs/guides/migrate-to-responses
        gpt(
            &["gpt-5.4", "gpt-5.4-2026-03-05"],
            EXTENDED,
            1_050_000,
            false,
        )
        .controls(|c| c.tools = WithoutThinking),
        gpt(
            &[
                "gpt-5.4-mini",
                "gpt-5.4-mini-2026-03-17",
                "gpt-5.4-nano",
                "gpt-5.4-nano-2026-03-17",
            ],
            EXTENDED,
            400_000,
            false,
        )
        .controls(|c| {
            c.max_input = Some(tokens(272_000));
            c.tools = WithoutThinking;
        }),
        gpt(
            &["gpt-5.5", "gpt-5.5-2026-04-23"],
            EXTENDED,
            1_050_000,
            true,
        )
        .controls(|c| {
            c.tools = WithoutThinking;
            c.temperature = Unsupported;
        }),
    ]
}
