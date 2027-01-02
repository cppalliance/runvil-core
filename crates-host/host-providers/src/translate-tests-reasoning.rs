use super::{decode_reply, encode_for_provider, encode_request};
use crate::Dialect::{Anthropic, Gemini, OpenAi};
use crate::test_support::signed_turn;
use crate::{Dialect, Endpoint, apply_profile, provider_by_name};
use runvil_context::InferenceRequest;
use runvil_types::{
    ErrorFact, InferenceOptions, ModelDescriptor, ModelId, ThinkingEffort, ThinkingRequest,
    ThinkingSupport, ToolReply,
};
use serde_json::json;
use std::num::NonZeroU32;

fn tokens(count: u32) -> NonZeroU32 {
    NonZeroU32::new(count).unwrap()
}

fn prompt(model: &str, options: InferenceOptions) -> InferenceRequest {
    InferenceRequest::prompt(ModelId::new("local-name", model).unwrap(), "go").with_options(options)
}

fn profile(provider: &str, dialect: Dialect, req: &InferenceRequest) -> ModelDescriptor {
    let mut info = ModelDescriptor::new(req.model().clone(), "", None, None);
    apply_profile(provider, dialect, &mut info);
    info
}

fn on() -> InferenceOptions {
    InferenceOptions::default().with_thinking(ThinkingRequest::Enabled)
}

fn off() -> InferenceOptions {
    InferenceOptions::default().with_thinking(ThinkingRequest::Disabled)
}

fn endpoint(provider: &str) -> Endpoint {
    let spec = provider_by_name(provider).unwrap();
    Endpoint::new("local-name", spec.clone(), spec.base_url.clone(), None).unwrap()
}

#[test]
fn endpoint_off_uses_verified_mode_instead_of_the_pin() {
    let endpoint = endpoint("openai");
    for (model, mode, expected, pinned) in [
        (
            "gpt-4.1-mini",
            ThinkingSupport::Switchable,
            Some("none"),
            None,
        ),
        ("gpt-5.4-mini", ThinkingSupport::Never, None, Some("none")),
    ] {
        let req = prompt(model, off());
        let info = ModelDescriptor::new(req.model().clone(), "", None, mode);
        let resolved = req.resolve_for(&info).unwrap();
        let generic = encode_for_provider("openai", OpenAi, &resolved).unwrap();
        assert_eq!(generic["reasoning_effort"].as_str(), pinned);
        let body = endpoint.encode_request(&info, resolved).unwrap();
        assert_eq!(body["reasoning_effort"].as_str(), expected);
    }
}

#[test]
fn endpoint_on_uses_verified_default_instead_of_the_pin() {
    let req = prompt("unlisted", on());
    let mut info = ModelDescriptor::new(req.model().clone(), "", None, ThinkingSupport::Switchable);
    info.controls.default_thinking = Some(true);
    assert!(encode_for_provider("openai", OpenAi, &req).is_err());
    let body = endpoint("openai").encode_request(&info, req).unwrap();
    assert!(body.get("reasoning_effort").is_none());
}

#[test]
fn anthropic_endpoint_bounds_omitted_output_before_validation() {
    let endpoint = endpoint("anthropic");
    let req = prompt("unlisted", InferenceOptions::default());
    let borrowed = |info: &ModelDescriptor| {
        endpoint.encode_parts(
            info,
            req.model(),
            req.messages(),
            req.tools(),
            req.options(),
        )
    };
    let mut info =
        ModelDescriptor::new(req.model().clone(), "", None, None).with_max_output(tokens(1024));
    for default in [None, Some(tokens(4096)), Some(tokens(512))] {
        info.controls.default_max_tokens = default;
        let body = endpoint.encode_request(&info, req.clone()).unwrap();
        assert_eq!(borrowed(&info).unwrap(), body);
        assert_eq!(
            body["max_tokens"],
            default.unwrap_or(tokens(4096)).get().min(1024)
        );
        let explicit = req
            .clone()
            .with_options(InferenceOptions::default().with_max_tokens(tokens(1025)));
        let error = endpoint.encode_request(&info, explicit).unwrap_err();
        assert_eq!(error.facts[&ErrorFact::Reason], "invalid_value");
    }
    info.controls.default_max_tokens = None;
    info.context = Some(tokens(1024));
    assert_eq!(
        borrowed(&info).unwrap_err(),
        endpoint.encode_request(&info, req).unwrap_err()
    );
}

#[test]
fn provider_encoding_rejects_reserved_exact_levels() {
    let req = prompt(
        "m",
        on().with_effort(ThinkingEffort::Exact("highest".into())),
    );
    for (provider, dialect) in [
        ("openai", OpenAi),
        ("anthropic", Anthropic),
        ("gemini", Gemini),
    ] {
        assert!(encode_for_provider(provider, dialect, &req).is_err());
    }
}

#[test]
fn first_party_caps_and_effort_depend_on_endpoint_not_model_or_server_name() {
    let req = prompt(
        "gpt-5.4-mini",
        InferenceOptions::default()
            .with_effort(ThinkingEffort::Highest)
            .with_max_tokens(tokens(8192)),
    );
    let info = profile("openai", OpenAi, &req).with_max_output(tokens(8192));
    let resolved = req.clone().resolve_for(&info).unwrap();
    let body = encode_for_provider("openai", OpenAi, &resolved).unwrap();
    assert_eq!(body["reasoning_effort"], "xhigh");
    assert_eq!(body["max_completion_tokens"], 8192);
    assert!(body.get("max_tokens").is_none());
    assert!(body.get("chat_template_kwargs").is_none());
    assert!(encode_request(OpenAi, &resolved).is_err());
    let plain = req.clone().with_options(InferenceOptions::default());
    assert!(
        encode_for_provider("openai", OpenAi, &plain)
            .unwrap()
            .get("max_completion_tokens")
            .is_none()
    );
    let capped = plain.with_options(InferenceOptions::default().with_max_tokens(tokens(8192)));
    let compatible = encode_request(OpenAi, &capped).unwrap();
    assert_eq!(compatible["max_tokens"], 8192);
    assert!(compatible.get("max_completion_tokens").is_none());
    assert_eq!(
        encode_for_provider("custom", OpenAi, &capped).unwrap(),
        compatible
    );
    let too_large = req.with_options(on().with_max_tokens(tokens(8193)));
    assert_eq!(
        too_large.resolve_for(&info).unwrap_err().facts[&ErrorFact::Reason],
        "invalid_value"
    );
}

#[test]
fn fixed_off_and_switchable_models_use_distinct_openai_requests() {
    for (model, expected) in [("gpt-4.1-mini", None), ("gpt-5.4-mini", Some("none"))] {
        let req = prompt(model, off());
        let info = profile("openai", OpenAi, &req);
        let req = req.resolve_for(&info).unwrap();
        let body = encode_for_provider("openai", OpenAi, &req).unwrap();
        assert_eq!(body["reasoning_effort"].as_str(), expected);
    }
}

#[test]
fn chat_controls_match_the_native_request_without_extra_switches() {
    let high = || on().with_effort("high");
    let budget = || on().with_thinking_budget(tokens(2048));
    let adaptive = || InferenceOptions::default().with_thinking(ThinkingRequest::Adaptive);
    for (provider, model, options, expected) in [
        (
            "openai",
            "gpt-5.4-mini",
            off(),
            json!({"reasoning_effort":"none"}),
        ),
        (
            "openrouter",
            "openai/gpt-5.4-mini",
            high(),
            json!({"reasoning":{"effort":"high"}}),
        ),
        (
            "openrouter",
            "anthropic/claude-opus-4.5",
            budget(),
            json!({"reasoning":{"max_tokens":2048}}),
        ),
        (
            "openrouter",
            "deepseek/deepseek-v4-pro",
            off(),
            json!({"reasoning":{"enabled":false}}),
        ),
        (
            "openrouter",
            "deepseek/deepseek-v4-pro",
            on(),
            json!({"reasoning":{"enabled":true}}),
        ),
        (
            "deepseek",
            "deepseek-v4-pro",
            high(),
            json!({"thinking":{"type":"enabled"},"reasoning_effort":"high"}),
        ),
        (
            "deepseek",
            "deepseek-v4-pro",
            off(),
            json!({"thinking":{"type":"disabled"}}),
        ),
        (
            "qwen",
            "qwen3.8-flash",
            budget(),
            json!({"enable_thinking":true,"thinking_budget":2048}),
        ),
        (
            "qwen",
            "qwen4-max",
            high(),
            json!({"enable_thinking":true,"reasoning_effort":"high"}),
        ),
        (
            "qwen",
            "qwen3.8-flash",
            off(),
            json!({"enable_thinking":false}),
        ),
        (
            "moonshot",
            "kimi-k3",
            high(),
            json!({"reasoning_effort":"high"}),
        ),
        ("moonshot", "kimi-k3", on(), json!({})),
        (
            "minimax",
            "MiniMax-M3",
            off(),
            json!({"thinking":{"type":"disabled"}}),
        ),
        (
            "minimax",
            "MiniMax-M3.1-Flash",
            adaptive().with_effort("max"),
            json!({"thinking":{"type":"adaptive"},"reasoning_effort":"max"}),
        ),
        (
            "xai",
            "grok-4.7",
            high(),
            json!({"reasoning_effort":"high"}),
        ),
        ("xai", "grok-4.3", off(), json!({"reasoning_effort":"none"})),
        (
            "cohere",
            "command-a-reasoning-08-2025",
            high(),
            json!({"reasoning_effort":"high"}),
        ),
        (
            "cohere",
            "command-a-reasoning-08-2025",
            off(),
            json!({"reasoning_effort":"none"}),
        ),
        (
            "stepfun",
            "step-3.7-flash",
            high(),
            json!({"reasoning_effort":"high"}),
        ),
        (
            "groq",
            "openai/gpt-oss-20b",
            high(),
            json!({"reasoning_effort":"high"}),
        ),
        (
            "groq",
            "qwen/qwen3.8-27b",
            off(),
            json!({"reasoning_effort":"none"}),
        ),
    ] {
        let req = prompt(model, options.with_max_tokens(tokens(4096)));
        let info = profile(provider, OpenAi, &req);
        let req = req.resolve_for(&info).unwrap();
        let body = encode_for_provider(provider, OpenAi, &req).unwrap();
        let mut want = json!({
            "model": model, "stream": true, "stream_options": {"include_usage":true},
            "messages":[{"role":"user","content":"go"}]
        });
        want[if provider == "openai" {
            "max_completion_tokens"
        } else {
            "max_tokens"
        }] = json!(4096);
        want.as_object_mut()
            .unwrap()
            .extend(expected.as_object().unwrap().clone());
        assert_eq!(body, want, "{provider}/{model}");
    }
    // Verify wire encoders for models no longer listed in the live sheet using explicit descriptors.
    for (provider, model, options, mode, levels, expected) in [
        (
            "moonshot",
            "kimi-k2.6",
            on(),
            ThinkingSupport::Switchable,
            vec![],
            json!({"thinking":{"type":"enabled"}}),
        ),
        (
            "moonshot",
            "kimi-k2.6",
            off(),
            ThinkingSupport::Switchable,
            vec![],
            json!({"thinking":{"type":"disabled"}}),
        ),
        (
            "mistral",
            "mistral-large-4-0",
            high(),
            ThinkingSupport::Always,
            vec!["low".to_owned(), "medium".to_owned(), "high".to_owned()],
            json!({"reasoning_effort":"high"}),
        ),
    ] {
        let req = prompt(model, options.with_max_tokens(tokens(4096)));
        let mut info =
            ModelDescriptor::new(req.model().clone(), "", None, mode).with_effort_levels(levels);
        if provider == "moonshot" {
            info.controls.default_thinking = Some(true);
        }
        let req = req.resolve_for(&info).unwrap();
        let body = encode_for_provider(provider, OpenAi, &req).unwrap();
        let mut want = json!({
            "model": model, "stream": true, "stream_options": {"include_usage":true},
            "messages":[{"role":"user","content":"go"}],
            "max_tokens": 4096
        });
        want.as_object_mut()
            .unwrap()
            .extend(expected.as_object().unwrap().clone());
        assert_eq!(body, want, "{provider}/{model}");
    }
}

#[test]
fn gemini_budget_and_depth_are_distinct_from_summaries_and_signed_history() {
    let budget = on()
        .with_thinking_budget(tokens(2048))
        .with_max_tokens(tokens(3072));
    let flash = prompt("gemini-2.5-flash-lite", budget);
    let info = profile("gemini", Gemini, &flash);
    let body = encode_for_provider("gemini", Gemini, &flash.resolve_for(&info).unwrap()).unwrap();
    assert_eq!(
        body["generationConfig"],
        json!({"thinkingConfig":{"thinkingBudget":2048},"maxOutputTokens":3072})
    );

    let req = prompt(
        "gemini-4-neon",
        InferenceOptions::default().with_effort("highest"),
    );
    let info = profile("gemini", Gemini, &req);
    assert!(req.clone().with_options(off()).resolve_for(&info).is_err());
    let default = req.clone().with_options(on()).resolve_for(&info).unwrap();
    let body = encode_for_provider("gemini", Gemini, &default).unwrap();
    assert!(body.get("generationConfig").is_none());
    let req = req.resolve_for(&info).unwrap();
    let first = encode_for_provider("gemini", Gemini, &req).unwrap();
    assert_eq!(
        first["generationConfig"]["thinkingConfig"],
        json!({"thinkingLevel":"XHIGH"})
    );
    let part = json!({"functionCall":{"name":"find","args":{}},"thoughtSignature":"sig"});
    let reply = decode_reply(
        Gemini,
        "gemini-4-neon",
        &json!({
            "candidates":[{"content":{"parts":[part]},"finishReason":"STOP"}]
        }),
    )
    .unwrap();
    let mut history = req.messages().to_vec();
    history.extend(
        reply
            .exchange(vec![ToolReply::text(reply.pending_calls()[0], "done")])
            .unwrap(),
    );
    let next = req
        .with_messages(history)
        .unwrap()
        .resolve_for(&info)
        .unwrap();
    let second = encode_for_provider("gemini", Gemini, &next).unwrap();
    assert_eq!(second["generationConfig"], first["generationConfig"]);
    assert_eq!(second["contents"][1]["parts"][0], part);
}

#[test]
fn anthropic_adaptive_and_manual_settings_preserve_effort_and_signed_history() {
    let req = prompt(
        "claude-opus-4-7",
        InferenceOptions::default().with_effort("high"),
    );
    let info = profile("anthropic", Anthropic, &req);
    let req = req.resolve_for(&info).unwrap();
    let first = encode_for_provider("anthropic", Anthropic, &req).unwrap();
    assert_eq!(first["thinking"], json!({"type":"adaptive"}));
    assert_eq!(first["output_config"], json!({"effort":"high"}));
    assert_eq!(first["max_tokens"], 4096);
    let reply = signed_turn();
    let mut history = req.messages().to_vec();
    history.extend(
        reply
            .exchange(vec![ToolReply::text(reply.pending_calls()[0], "done")])
            .unwrap(),
    );
    let next = req
        .with_messages(history)
        .unwrap()
        .resolve_for(&info)
        .unwrap();
    let second = encode_for_provider("anthropic", Anthropic, &next).unwrap();
    assert_eq!(second["thinking"], first["thinking"]);
    assert_eq!(second["output_config"], first["output_config"]);
    assert_eq!(second["messages"][1]["content"][0]["signature"], "sig-A");
    let independent = next
        .with_options(off().with_effort("high"))
        .resolve_for(&info)
        .unwrap();
    let body = encode_for_provider("anthropic", Anthropic, &independent).unwrap();
    assert_eq!(body["thinking"], json!({"type":"disabled"}));
    assert_eq!(body["output_config"], json!({"effort":"high"}));

    let manual = on()
        .with_thinking_budget(tokens(4096))
        .with_effort("high")
        .with_max_tokens(tokens(4097));
    let req = prompt("claude-opus-4-5-20251101", manual);
    let info = profile("anthropic", Anthropic, &req);
    let body =
        encode_for_provider("anthropic", Anthropic, &req.resolve_for(&info).unwrap()).unwrap();
    assert_eq!(
        body["thinking"],
        json!({"type":"enabled","budget_tokens":4096})
    );
    assert_eq!(body["output_config"], json!({"effort":"high"}));
    assert_eq!(body["max_tokens"], 4097);
}

#[test]
fn incompatible_or_unresolved_controls_never_disappear() {
    assert!(encode_request(Gemini, &prompt("m", on())).is_err());
    for provider in ["", "custom", "nvidia", "runpod", "unsloth"] {
        for options in [
            on(),
            off(),
            on().with_effort("high"),
            on().with_thinking_budget(tokens(2048)),
        ] {
            let req = prompt("qwen3.8-flash", options);
            let err = encode_for_provider(provider, OpenAi, &req).unwrap_err();
            assert_eq!(err.facts[&ErrorFact::Reason], "unsupported_setting");
        }
    }
    let budget = || on().with_thinking_budget(tokens(2048));
    for (provider, dialect, options) in [
        ("openai", OpenAi, budget()),
        ("openai", OpenAi, on().with_effort(ThinkingEffort::Lowest)),
        ("openai", OpenAi, off().with_effort("high")),
        ("moonshot", OpenAi, off()),
        ("mistral", OpenAi, off()),
        (
            "groq",
            OpenAi,
            on().with_thinking(ThinkingRequest::Adaptive),
        ),
        ("openrouter", OpenAi, budget().with_effort("high")),
        ("qwen", OpenAi, budget().with_effort("high")),
        ("gemini", Gemini, budget().with_effort("high")),
        ("gemini", Gemini, off().with_effort("low")),
        (
            "anthropic",
            Anthropic,
            budget().with_thinking(ThinkingRequest::Adaptive),
        ),
        (
            "anthropic",
            Anthropic,
            budget().with_thinking(ThinkingRequest::Disabled),
        ),
        (
            "anthropic",
            Anthropic,
            on().with_thinking_budget(tokens(1023)),
        ),
        (
            "anthropic",
            Anthropic,
            on().with_thinking_budget(tokens(4096)),
        ),
    ] {
        let req = prompt("m", options);
        assert!(
            encode_for_provider(provider, dialect, &req).is_err(),
            "{provider}: {:?}",
            req.options()
        );
    }
}
