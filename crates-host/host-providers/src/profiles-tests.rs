use std::collections::HashSet;

use runvil_context::InferenceRequest;
use runvil_types::ThinkingSupport::{Always, Never, Switchable};
use runvil_types::{
    InferenceOptions, ModelDescriptor, ModelId, SamplingTemperature, ThinkingRequest,
};

use super::*;
use crate::{encode_for_provider, provider_by_name};

fn profile(provider: &str, name: &str) -> ModelDescriptor {
    let mut info = ModelDescriptor::new(
        ModelId::new("local-name", name).unwrap(),
        "test",
        None,
        None,
    );
    apply_profile(
        provider,
        provider_by_name(provider).unwrap().dialect,
        &mut info,
    );
    info
}

#[test]
fn only_exact_chat_routes_are_changed() {
    for (provider, dialect, name) in [
        ("gemini", Dialect::OpenAi, "gemini-4-neon"),
        ("openai", Dialect::OpenAi, "gpt-5.4-mini-2026-03-18"),
        ("anthropic", Dialect::Anthropic, "claude-opus-4-6-extra"),
        ("openrouter", Dialect::OpenAi, "openai/gpt-5.4-mini:free"),
        ("openrouter", Dialect::OpenAi, "gpt-5.4-mini"),
        ("nvidia", Dialect::OpenAi, "openai/gpt-oss-20b"),
        ("unsloth", Dialect::OpenAi, "gpt-5.4-mini"),
        ("openai", Dialect::OpenAi, "GPT-5.4-mini"),
    ] {
        let original = ModelDescriptor::new(
            ModelId::new(provider, name).unwrap(),
            "local",
            tokens(512),
            None,
        );
        let mut info = original.clone();
        apply_profile(provider, dialect, &mut info);
        assert_eq!(info, original);
    }
    let original = ModelDescriptor::new(ModelId::new("test", "gpt-5.4").unwrap(), "", None, None)
        .with_kind(ModelWorkload::Embedding);
    let mut info = original.clone();
    apply_profile("openai", Dialect::OpenAi, &mut info);
    assert_eq!(info, original);
}

#[test]
fn every_profile_is_unique_ordered_and_encodable() {
    let order = ["minimal", "low", "medium", "high", "xhigh", "max"];
    let mut providers = HashSet::new();
    for route in ROUTES.iter() {
        let provider = route.provider;
        assert!(providers.insert(provider));
        assert_eq!(provider_by_name(provider).unwrap().dialect, route.dialect);
        let mut names = HashSet::new();
        for row in &route.models {
            assert!(!row.ids.is_empty());
            let sorted = order
                .iter()
                .copied()
                .filter(|s| row.levels.contains(s))
                .collect::<Vec<_>>();
            assert_eq!(row.levels, sorted, "{:?}", row.ids);
            assert!(
                row.default
                    .is_none_or(|default| row.levels.contains(&default))
            );
            for &name in row.ids {
                assert!(names.insert(name), "duplicate {provider}/{name}");
                let info = profile(provider, name);
                assert_eq!(info.provider(), Some(provider));
                assert_eq!(info.id.server(), "local-name");
                assert_eq!(info.description(), "test");
                let check = |options| {
                    let request = InferenceRequest::prompt(info.id.clone(), "test")
                        .with_options(options)
                        .resolve_for(&info)
                        .unwrap();
                    encode_for_provider(provider, route.dialect, &request).unwrap();
                };
                check(InferenceOptions::default());
                for (mode, allowed) in [
                    (ThinkingRequest::Enabled, row.mode != Never),
                    (ThinkingRequest::Disabled, row.mode != Always),
                    (ThinkingRequest::Adaptive, row.adaptive),
                ] {
                    let options = InferenceOptions::default().with_thinking(mode);
                    if allowed {
                        check(options);
                    } else {
                        assert!(
                            options.resolve_for(&info, false).is_err(),
                            "{provider}/{name}"
                        );
                    }
                }
                for &level in row.levels {
                    check(InferenceOptions::default().with_effort(level));
                }
                if let Some(range) = &info.controls.budget_range {
                    assert!(!range.is_empty());
                    for &n in [range.start(), range.end()] {
                        let mut options = InferenceOptions::default().with_thinking_budget(n);
                        if info.controls.budget_below_max_tokens {
                            options.max_tokens = info.max_output;
                        }
                        check(options);
                    }
                }
            }
        }
    }
}

#[test]
fn active_levels_and_defaults_are_specific_to_the_route() {
    for (provider, name, levels, default) in [
        ("gemini", "gemini-4-carbon", "low medium high", "medium"),
        ("gemini", "gemini-4-neon", "low medium high xhigh", "high"),
        (
            "gemini",
            "gemini-4-hydrogen",
            "low medium high xhigh",
            "high",
        ),
        (
            "gemini",
            "gemini-3.5-flash-lite",
            "minimal low medium high",
            "minimal",
        ),
        (
            "anthropic",
            "claude-opus-4-6",
            "low medium high max",
            "high",
        ),
        (
            "anthropic",
            "claude-opus-5-5",
            "low medium high xhigh max",
            "medium",
        ),
        ("openai", "gpt-5.4-mini", "low medium high xhigh", "medium"),
        (
            "openrouter",
            "google/gemini-4-neon",
            "low medium high xhigh",
            "medium",
        ),
        (
            "openrouter",
            "anthropic/claude-opus-5.5",
            "low medium high xhigh max",
            "high",
        ),
        (
            "openrouter",
            "deepseek/deepseek-v4-pro",
            "high xhigh",
            "high",
        ),
        ("openrouter", "mistralai/mistral-large-4-0", "high", "high"),
        ("deepseek", "deepseek-v4-pro", "low high max", "high"),
        ("qwen", "qwen4-max", "low high xhigh", "high"),
        ("qwen", "qwen3.8-flash", "low medium xhigh", "xhigh"),
        ("xai", "grok-4.5", "low medium high", "high"),
        ("xai", "grok-4.6", "low medium high xhigh", "high"),
        ("moonshot", "kimi-k3", "low high max", "max"),
        (
            "minimax",
            "MiniMax-M3.1-Flash",
            "low medium high xhigh max",
            "max",
        ),
        ("cohere", "command-a-reasoning-08-2025", "high", "high"),
        ("groq", "qwen/qwen3.8-27b", "low medium high", "medium"),
    ] {
        let info = profile(provider, name);
        assert_eq!(info.effort_levels.join(" "), levels, "{provider}/{name}");
        assert_eq!(info.default_effort(), Some(default), "{provider}/{name}");
    }
    for (provider, name, levels) in [
        ("stepfun", "step-3.5-flash", "low high"),
        ("stepfun", "step-3.7-flash", "low medium high"),
        ("groq", "openai/gpt-oss-120b", "low medium high"),
        ("mistral", "mistral-large-4-0", "low medium high"),
    ] {
        assert_eq!(profile(provider, name).effort_levels.join(" "), levels);
    }
}

#[test]
fn gemini_numeric_depth_and_input_accounting() {
    for (name, min, max, mode) in [
        ("gemini-2.5-pro", 128, 32_768, Always),
        ("gemini-2.5-flash", 1, 24_576, Switchable),
        ("gemini-2.5-flash-lite", 512, 24_576, Switchable),
    ] {
        let info = profile("gemini", name);
        assert_eq!(info.thinking, Some(mode));
        assert_eq!(info.controls.budget_range, Some(tokens(min)..=tokens(max)));
        assert_eq!(
            runvil_context::input_limit(&info, Some(tokens(4096))),
            Some(1_048_576)
        );
        assert_eq!(info.max_output, Some(tokens(65_536)));
        assert_eq!(
            InferenceOptions::default()
                .with_thinking(ThinkingRequest::Enabled)
                .resolve_for(&info, false)
                .unwrap()
                .thinking,
            Some(ThinkingRequest::Adaptive)
        );
    }
    let lite = profile("gemini", "gemini-3.5-flash-lite");
    assert_eq!(
        runvil_context::input_limit(&lite, Some(tokens(4096))),
        Some(1_048_576)
    );
    let carbon = profile("gemini", "gemini-4-carbon");
    assert_eq!(
        runvil_context::input_limit(&carbon, Some(tokens(4096))),
        Some(1_044_480)
    );
    assert_eq!(carbon.max_output, Some(tokens(65_536)));
    assert!(carbon.controls.budget_range.is_none());
}

#[test]
fn anthropic_manual_adaptive_and_mandatory_thinking_are_distinct() {
    let on = InferenceOptions::default().with_thinking(ThinkingRequest::Enabled);
    let manual = profile("anthropic", "claude-opus-4-5-20251101");
    let request = on
        .clone()
        .with_effort("high")
        .resolve_for(&manual, false)
        .unwrap();
    assert_eq!(request.thinking_budget, Some(tokens(1024)));
    assert_eq!(request.max_tokens, Some(tokens(4096)));
    let budget = on.clone().with_thinking_budget(tokens(2048));
    for (name, accepts_budget, mode) in [
        ("claude-opus-4-6", true, Switchable),
        ("claude-opus-4-7", false, Switchable),
        ("claude-opus-4-8", false, Switchable),
        ("claude-opus-5", false, Switchable),
        ("claude-opus-5-5", false, Always),
        ("claude-opus-5-6", false, Always),
        ("claude-sonnet-4-6", true, Switchable),
        ("claude-haiku-5-5", false, Switchable),
    ] {
        let info = profile("anthropic", name);
        assert_eq!(info.thinking, Some(mode));
        assert_eq!(info.context, Some(tokens(1_000_000)));
        assert_eq!(info.max_output, Some(tokens(128_000)));
        assert_eq!(
            on.resolve_for(&info, true).unwrap().thinking,
            Some(ThinkingRequest::Adaptive)
        );
        assert_eq!(budget.resolve_for(&info, false).is_ok(), accepts_budget);
    }
}

#[test]
fn first_party_tool_and_sampling_restrictions_do_not_leak_to_the_router() {
    let plain = InferenceOptions::default();
    let on = plain.clone().with_thinking(ThinkingRequest::Enabled);
    for name in ["gpt-5.4-mini", "gpt-5.4-mini-2026-03-17", "gpt-5.4-nano"] {
        let info = profile("openai", name);
        assert_eq!(info.context, Some(tokens(400_000)));
        assert_eq!(info.max_output, Some(tokens(128_000)));
        assert_eq!(runvil_context::input_limit(&info, None), Some(272_000));
        assert_eq!(info.controls.default_thinking, Some(false));
        assert_eq!(plain.resolve_for(&info, true).unwrap(), plain);
        assert_eq!(
            on.resolve_for(&info, false).unwrap().effort,
            Some("medium".into())
        );
        let review = on.resolve_for(&info, false).unwrap();
        assert!(review.resolve_for(&info, true).is_err());
        assert!(
            review
                .with_temperature(SamplingTemperature::new(0.5).unwrap())
                .resolve_for(&info, false)
                .is_err()
        );
    }
    assert!(
        on.resolve_for(&profile("openrouter", "openai/gpt-5.4-mini"), true)
            .is_ok()
    );
    for name in ["gpt-5.4", "gpt-5.4-mini", "gpt-5.4-nano", "gpt-5.5"] {
        let info = profile("openai", name);
        let error = plain
            .clone()
            .with_effort("lowest")
            .resolve_for(&info, true)
            .unwrap_err();
        assert_eq!(
            error.facts[&runvil_types::ErrorFact::Reason],
            "conflicting_settings"
        );
        assert!(
            plain
                .clone()
                .with_thinking(ThinkingRequest::Disabled)
                .resolve_for(&info, true)
                .is_ok()
        );
    }
    assert!(
        plain
            .resolve_for(&profile("openai", "gpt-5.5"), true)
            .is_err()
    );
    assert_eq!(profile("openai", "gpt-4.1-mini").thinking, Some(Never));
}

#[test]
fn deepseek_models_report_limits_and_thinking_controls() {
    for name in [
        "deepseek-flash",
        "deepseek-v4-flash",
        "deepseek-v4-flash-vision-exp",
        "deepseek-v4-pro",
    ] {
        let info = profile("deepseek", name);
        assert_eq!(info.context, Some(tokens(1_048_576)), "{name}");
        assert_eq!(info.max_output, Some(tokens(393_216)), "{name}");
        assert_eq!(info.thinking, Some(Switchable), "{name}");
        assert_eq!(info.controls.default_thinking, Some(true), "{name}");
        assert_eq!(info.effort_levels, ["low", "high", "max"], "{name}");
        assert_eq!(info.default_effort(), Some("high"), "{name}");
    }
}
