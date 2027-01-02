use std::collections::HashSet;
use std::io::Write;
use std::num::NonZeroU32;

use flate2::Compression;
use flate2::write::GzEncoder;
use runvil_context::InferenceRequest;
use runvil_types::ModelControlSupport::{Supported, WithoutThinking};
use runvil_types::ThinkingSupport::{Always, Never, Switchable};
use runvil_types::{
    InferenceOptions, ModelDescriptor, ModelId, ModelWorkload, SamplingTemperature, ThinkingRequest,
};
use sha2::{Digest, Sha256};

use super::*;
use crate::{ModelSheet, encode_for_provider, install_model_sheet, provider_by_name};

const PINNED_DECOMPRESSED_SHA256: &str =
    "b33606286787c00d884b12419f8183e7ebcfebad4f2882add78fcc35446357e1";

fn tokens(n: u32) -> NonZeroU32 {
    NonZeroU32::new(n).expect("positive profile limit")
}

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

fn gzip_bytes(raw: &[u8]) -> Vec<u8> {
    let mut enc = GzEncoder::new(Vec::new(), Compression::default());
    enc.write_all(raw).expect("gzip write");
    enc.finish().expect("gzip finish")
}

#[test]
fn embedded_snapshot_matches_pinned_sha256_and_covers_all_profiled_providers() {
    let gz = include_bytes!("../data/cloud-provider-models.json.gz");
    let mut dec = flate2::read::GzDecoder::new(&gz[..]);
    let mut raw = Vec::new();
    std::io::Read::read_to_end(&mut dec, &mut raw).expect("decompress snapshot");
    let digest = Sha256::digest(&raw);
    let hex = digest.iter().fold(String::with_capacity(64), |mut s, b| {
        use std::fmt::Write as _;
        let _ = write!(s, "{b:02x}");
        s
    });
    assert_eq!(hex, PINNED_DECOMPRESSED_SHA256);

    let sheet = ModelSheet::embedded();
    for provider in [
        "anthropic",
        "cohere",
        "deepseek",
        "gemini",
        "groq",
        "minimax",
        "mistral",
        "moonshot",
        "openai",
        "openrouter",
        "qwen",
        "stepfun",
        "xai",
    ] {
        assert!(
            !sheet.controlled_models(provider).is_empty(),
            "missing controlled models for {provider}"
        );
    }
    assert!(sheet.provider_names().contains(&"openai"));
}

#[test]
fn bundled_gemini_reroutes_keep_dates_and_report_the_suggested_model() {
    for (name, replacement) in [
        ("gemini-2.5-pro", "gemini-3.8-flash"),
        ("gemini-2.5-flash", "gemini-3.5-flash-lite"),
    ] {
        let info = profile("gemini", name);
        assert_eq!(info.controls.tools_with_image_input, None);
        let entry = info.deprecation().unwrap();
        assert_eq!(entry.status, "rerouted");
        assert_eq!(entry.date.as_deref(), Some("2026-12-01"));
        assert_eq!(entry.replacement.as_deref(), Some(replacement));
        let err = info.validate_available().unwrap_err();
        assert!(err.prose.contains(&format!("local-name/{name}")));
        assert!(err.prose.contains(replacement));
    }
}

#[test]
fn newer_sheet_overrides_image_tool_support_per_api_in_both_directions() {
    for (base, delta, expected) in [
        (Some(true), Some(false), Some(false)),
        (Some(false), Some(true), Some(true)),
        (Some(true), None, Some(true)),
        (None, None, None),
    ] {
        let raw = serde_json::json!({
            "schema_version": 3,
            "generated_at": "2099-01-01T00:00:00Z",
            "providers": {"openai": {"models": [{
                "id": "review",
                "controls": {"tools_with_image_input": base},
                "dialects": {"openai-responses": {
                    "controls": {"tools_with_image_input": delta}
                }}
            }]}}
        });
        let sheet = ModelSheet::parse_gzip(&gzip_bytes(raw.to_string().as_bytes())).unwrap();
        assert!(sheet.is_newer_than(ModelSheet::embedded()));
        for (api, value) in [
            (Dialect::OpenAi, base),
            (Dialect::OpenAiResponses, expected),
        ] {
            let mut info =
                ModelDescriptor::new(ModelId::new("test", "review").unwrap(), "", None, None);
            sheet.apply_to("openai", api, &mut info);
            assert_eq!(info.controls.tools_with_image_input, value);
        }
    }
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
        ("Google", Dialect::Gemini, "gemini-2.5-flash"),
    ] {
        let original = ModelDescriptor::new(
            ModelId::new(provider, name).unwrap(),
            "local",
            tokens(512),
            None,
        );
        let mut info = original.clone();
        apply_profile(provider, dialect, &mut info);
        assert_eq!(info, original, "{provider}/{name}");
    }
    let original = ModelDescriptor::new(ModelId::new("test", "gpt-5.4").unwrap(), "", None, None)
        .with_kind(ModelWorkload::Embedding);
    let mut info = original.clone();
    apply_profile("openai", Dialect::OpenAi, &mut info);
    assert_eq!(info, original);
}

#[test]
fn profiles_are_unique_and_ordered_and_only_available_models_encode() {
    let order = ["minimal", "low", "medium", "high", "xhigh", "max"];
    let sheet = ModelSheet::embedded();
    for provider in [
        "anthropic",
        "cohere",
        "deepseek",
        "gemini",
        "groq",
        "minimax",
        "mistral",
        "moonshot",
        "openai",
        "openrouter",
        "qwen",
        "stepfun",
        "xai",
    ] {
        let dialect = provider_by_name(provider).unwrap().dialect;
        let mut seen = HashSet::new();
        for (name, adaptive) in sheet.controlled_models(provider) {
            assert!(seen.insert(name), "duplicate {provider}/{name}");
            let info = profile(provider, name);
            assert_eq!(info.provider(), Some(provider));
            assert_eq!(info.id.server(), "local-name");
            assert_eq!(info.description(), "test");
            assert!(!info.controls.verified_template_switch);
            let sorted = order
                .iter()
                .copied()
                .filter(|s| info.effort_levels.iter().any(|l| l == s))
                .collect::<Vec<_>>();
            assert_eq!(info.effort_levels, sorted, "{provider}/{name}");
            assert!(
                info.default_effort()
                    .is_none_or(|default| info.effort_levels.iter().any(|l| l == default)),
                "{provider}/{name}"
            );
            let Some(mode) = info.thinking else {
                continue;
            };
            let check = |options| {
                let request = InferenceRequest::prompt(info.id.clone(), "test")
                    .with_options(options)
                    .resolve_for(&info);
                if let Err(error) = info.validate_available() {
                    assert_eq!(request.unwrap_err(), error);
                } else {
                    encode_for_provider(provider, dialect, &request.unwrap()).unwrap();
                }
            };
            check(InferenceOptions::default());
            for (req_mode, allowed) in [
                (ThinkingRequest::Enabled, mode != Never),
                (ThinkingRequest::Disabled, mode != Always),
                (ThinkingRequest::Adaptive, adaptive),
            ] {
                let options = InferenceOptions::default().with_thinking(req_mode);
                if allowed {
                    check(options);
                } else {
                    assert!(
                        options.resolve_for(&info, false).is_err(),
                        "{provider}/{name}"
                    );
                }
            }
            for level in &info.effort_levels {
                check(InferenceOptions::default().with_effort(level.as_str()));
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
fn first_party_tool_and_sampling_restrictions_do_not_leak_to_the_router_or_responses() {
    let plain = InferenceOptions::default();
    let on = plain.clone().with_thinking(ThinkingRequest::Enabled);
    for name in ["gpt-5.4-mini", "gpt-5.4-mini-2026-03-17", "gpt-5.4-nano"] {
        let info = profile("openai", name);
        assert_eq!(info.context, Some(tokens(400_000)));
        assert_eq!(info.max_output, Some(tokens(128_000)));
        assert_eq!(runvil_context::input_limit(&info, None), Some(272_000));
        assert_eq!(info.controls.default_thinking, Some(false));
        assert_eq!(info.controls.tools, WithoutThinking);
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

        let mut responses_info = ModelDescriptor::new(
            ModelId::new("openai-responses", name).unwrap(),
            "test",
            None,
            None,
        );
        apply_profile("openai", Dialect::OpenAiResponses, &mut responses_info);
        assert_eq!(responses_info.controls.tools, Supported);
        assert_eq!(responses_info.controls.max_input, Some(tokens(272_000)));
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
    for name in ["deepseek-flash", "deepseek-v4-pro"] {
        let info = profile("deepseek", name);
        assert_eq!(info.context, Some(tokens(1_048_576)), "{name}");
        assert_eq!(info.max_output, Some(tokens(393_216)), "{name}");
        assert_eq!(info.thinking, Some(Switchable), "{name}");
        assert_eq!(info.controls.default_thinking, Some(true), "{name}");
        assert_eq!(info.effort_levels, ["low", "high", "max"], "{name}");
        assert_eq!(info.default_effort(), Some("high"), "{name}");
    }
}

#[test]
fn sheet_parser_validates_schema_bounds_additive_fields_and_preserves_verified_switch() {
    for bad in [
        r#"{"schema_version":1,"generated_at":"2027-01-01T00:00:00Z","providers":{}}"#,
        r#"{"schema_version":2,"generated_at":"2027-01-01T00:00:00Z","providers":{}}"#,
        r#"{"schema_version":3,"generated_at":"not-a-date","providers":{}}"#,
        r#"{"schema_version":3,"generated_at":"2027-+1-01T00:00:00Z","providers":{}}"#,
        r#"{"schema_version":3,"generated_at":"2027-01-01T02:00:00+-1:00","providers":{}}"#,
        r#"{"schema_version":3,"generated_at":"2027-01-01T02:00:60Z","providers":{}}"#,
        r#"{"schema_version":3,"generated_at":"2027-01-01T00:00:00Z","providers":{"openai":{"models":[{"id":"m","kind":"chat","controls":{"budget_range":[0,100]}}]}}}"#,
        r#"{"schema_version":3,"generated_at":"2027-01-01T00:00:00Z","providers":{"openai":{"models":[{"id":"m","kind":"chat","controls":{"budget_range":[200,100]}}]}}}"#,
        r#"{"schema_version":3,"generated_at":"2027-01-01T00:00:00Z","providers":{"openai":{"models":[{"id":"m","kind":"chat","controls":{"max_input":0}}]}}}"#,
        r#"{"schema_version":3,"generated_at":"2027-01-01T00:00:00Z","providers":{"openai":{"models":[{"id":"m","kind":"chat","controls":{"default_max_tokens":0}}]}}}"#,
        r#"{"schema_version":3,"generated_at":"2027-01-01T00:00:00Z","providers":{"openai":{"models":[{"id":"m","kind":"chat","default_temperature":2.5}]}}}"#,
        r#"{"schema_version":3,"generated_at":"2027-01-01T00:00:00Z","providers":{"openai":{"models":[{"id":"m","kind":"chat","controls":{"max_temperature":-0.1}}]}}}"#,
        r#"{"schema_version":3,"generated_at":"2027-01-01T00:00:00Z","providers":{"openai":{"models":[{"id":"m","kind":"chat","dialects":{"openai-responses":{"context_window":0}}}]}}}"#,
    ] {
        assert!(
            ModelSheet::parse(bad).is_err(),
            "expected failure for {bad}"
        );
    }

    let additive = r#"{
        "schema_version": 3,
        "generated_at": "2027-02-01T00:00:00.5Z",
        "future_top_level": true,
        "providers": {
            "openai": {
                "future_slice_field": "ok",
                "models": [
                    {
                        "id": "gpt-zero",
                        "display_name": "GPT Zero",
                        "kind": "chat",
                        "context_window": 0,
                        "input": { "text": true, "image": true, "pdf": false, "future_in": true },
                        "output": { "text": true, "image": false, "future_out": true },
                        "tool_calling": true,
                        "deprecation": { "status": "deprecated", "date": "2026-12-01", "replacement": "gpt-one", "future_dep": "ok" },
                        "future_model_field": 42,
                        "controls": { "tools": "unknown" }
                    },
                    {
                        "id": "non-chat",
                        "display_name": "Text Embedding",
                        "kind": "embedding",
                        "context_window": 8192,
                        "output": { "embedding": true }
                    },
                    {
                        "id": "future-kind-model",
                        "kind": "rerank",
                        "context_window": 4096
                    }
                ]
            }
        }
    }"#;
    let sheet = ModelSheet::parse(additive).expect("additive v3 sheet parses");
    assert!(sheet.has_model("openai", "non-chat"));
    assert!(!sheet.has_model("openai", "future-kind-model"));
    let mut info =
        ModelDescriptor::new(ModelId::new("openai", "gpt-zero").unwrap(), "", None, None);
    info.controls.verified_template_switch = true;
    sheet.apply_to("openai", Dialect::OpenAi, &mut info);
    assert_eq!(info.display_name(), Some("GPT Zero"));
    assert_eq!(info.context, None);
    assert_eq!(info.images(), Some(true));
    assert_eq!(info.input.pdf, Some(false));
    assert_eq!(info.output.text, Some(true));
    assert_eq!(info.output.image, Some(false));
    assert_eq!(
        info.deprecation().map(|d| d.replacement.as_deref()),
        Some(Some("gpt-one"))
    );
    assert!(info.controls.verified_template_switch);
    assert_eq!(info.controls.tools, Supported);

    let mut embed =
        ModelDescriptor::new(ModelId::new("openai", "non-chat").unwrap(), "", None, None);
    sheet.apply_to("openai", Dialect::OpenAi, &mut embed);
    assert_eq!(embed.kind(), Some(ModelWorkload::Embedding));
    assert_eq!(embed.display_name(), Some("Text Embedding"));
    assert_eq!(embed.context, Some(tokens(8192)));
    assert_eq!(embed.output.embedding, Some(true));
}

#[test]
fn sheet_gzip_rejects_corrupt_and_oversized_payloads() {
    assert!(ModelSheet::parse_gzip(b"not-gzip").is_err());
    let oversized_json = format!(
        r#"{{"schema_version":3,"generated_at":"2027-01-01T00:00:00Z","pad":"{}","providers":{{}}}}"#,
        "a".repeat(16 * 1024 * 1024)
    );
    let gz = gzip_bytes(oversized_json.as_bytes());
    let err = ModelSheet::parse_gzip(&gz).expect_err("oversized payload must fail");
    assert!(err.message.contains("16 MiB"), "{err}");
}

#[test]
fn timestamp_comparison_handles_fractional_seconds_and_offsets_and_ignores_older_installs() {
    let base = ModelSheet::parse(
        r#"{"schema_version":3,"generated_at":"2027-01-01T02:00:00Z","providers":{}}"#,
    )
    .unwrap();
    let same_offset = ModelSheet::parse(
        r#"{"schema_version":3,"generated_at":"2027-01-01T04:00:00+02:00","providers":{}}"#,
    )
    .unwrap();
    let newer_frac = ModelSheet::parse(
        r#"{"schema_version":3,"generated_at":"2027-01-01T02:00:00.001Z","providers":{}}"#,
    )
    .unwrap();
    assert!(!same_offset.is_newer_than(&base));
    assert!(!base.is_newer_than(&same_offset));
    assert!(newer_frac.is_newer_than(&base));
    assert!(!base.is_newer_than(&newer_frac));

    let older = ModelSheet::parse(
        r#"{"schema_version":3,"generated_at":"2026-01-01T00:00:00Z","providers":{}}"#,
    )
    .unwrap();
    assert!(!install_model_sheet(older));
}
