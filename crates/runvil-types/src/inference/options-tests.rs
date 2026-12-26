//! Boundary and continuation checks against synthetic deployment profiles.

use std::num::NonZeroU32;

use serde_json::json;

use super::*;
use crate::{
    InferenceRequest, Message, MessageBlock, MessageRole, ModelBinding, ModelControls, ToolCall,
    ToolOffer,
};

fn n(value: u32) -> NonZeroU32 {
    NonZeroU32::new(value).expect("positive fixture")
}

fn profile() -> ModelDescriptor {
    ModelDescriptor::new(
        ModelId::new("local", "review").expect("fixture identity"),
        "text",
        n(32_768),
        ThinkingSupport::Switchable,
    )
    .with_provider("private-route")
    .with_effort_levels(vec!["minimal".into(), "high".into(), "max".into()])
    .with_default_effort("high")
    .with_max_output(n(24_576))
    .with_controls(ModelControls {
        budget_range: Some(n(1024)..=n(8192)),
        budget_below_max_tokens: true,
        default_max_tokens: Some(n(4096)),
        ..ModelControls::default()
    })
}

fn role(info: &ModelDescriptor, required: Option<bool>) -> ModelBinding {
    ModelBinding::new(
        "strong",
        info.description(),
        info.id().clone(),
        ModelBindingOptions::new().with_thinking(required),
        info.context(),
    )
    .with_catalog_info(info.clone())
}

#[track_caller]
fn refused<T: fmt::Debug>(result: Result<T, Error>, expected: &str) {
    let error = result.expect_err("selection should fail");
    assert_eq!(
        error.facts.get(&ErrorFact::Reason),
        Some(&json!(expected)),
        "{error}"
    );
    assert!(error.prose.contains("local/review:"), "{error}");
    assert!(!error.is_unsupported_effort(), "{error}");
}

#[test]
fn unknown_routes_keep_ordinary_calls_and_require_verified_reasoning() -> Result<(), Error> {
    let unknown = ModelDescriptor::new(profile().id, "", None, None);
    let plain = InferenceOptions::default()
        .with_temperature(SamplingTemperature::new(0.2)?)
        .with_max_tokens(n(100));
    assert_eq!(plain.resolve_for(&unknown, true)?, plain);
    for selected in [
        plain.clone().with_thinking(ThinkingRequest::Enabled),
        plain.clone().with_thinking(ThinkingRequest::Disabled),
        plain.clone().with_effort("highest"),
        plain.with_thinking_budget(n(1)),
    ] {
        refused(selected.resolve_for(&unknown, false), "unknown_capability");
    }
    Ok(())
}

#[test]
fn fixed_modes_honor_only_the_possible_switch_and_preserve_omission() -> Result<(), Error> {
    let plain = InferenceOptions::default();
    for (mode, valid, invalid) in [
        (
            ThinkingSupport::Always,
            ThinkingRequest::Enabled,
            ThinkingRequest::Disabled,
        ),
        (
            ThinkingSupport::Never,
            ThinkingRequest::Disabled,
            ThinkingRequest::Enabled,
        ),
    ] {
        let info = ModelDescriptor::new(profile().id, "", None, mode);
        assert_eq!(plain.resolve_for(&info, false)?, plain);
        let allowed = plain.clone().with_thinking(valid);
        assert_eq!(allowed.resolve_for(&info, false)?, allowed);
        refused(
            plain
                .clone()
                .with_thinking(invalid)
                .resolve_for(&info, false),
            "unsupported_setting",
        );
        refused(
            role(&info, Some(invalid == ThinkingRequest::Enabled)).effective_options(false),
            "requirement_conflict",
        );
    }
    Ok(())
}

#[test]
fn level_order_defaults_adaptive_and_literal_max() -> Result<(), Error> {
    let mut info = profile().with_adaptive_thinking(true);
    info.controls.thinking_on = ThinkingActivation::DefaultEffort;
    let plain = InferenceOptions::default();
    let omitted = plain.resolve_for(&info, false)?;
    assert_eq!(omitted, plain.clone().with_max_tokens(n(4096)));
    let on = plain.clone().with_thinking(ThinkingRequest::Enabled);
    let selected = on.resolve_for(&info, false)?;
    assert_eq!(selected.thinking, Some(ThinkingRequest::Adaptive));
    assert_eq!(selected.effort, Some(ThinkingEffort::from("high")));
    for (choice, expected) in [("lowest", "minimal"), ("highest", "max"), ("max", "max")] {
        let options = plain
            .clone()
            .with_effort(choice)
            .resolve_for(&info, false)?;
        assert_eq!(options.effort, Some(ThinkingEffort::from(expected)));
        assert_eq!(options.thinking, Some(ThinkingRequest::Adaptive));
    }
    info.effort_levels.pop();
    let missing = plain
        .clone()
        .with_effort("max")
        .resolve_for(&info, false)
        .unwrap_err();
    assert!(missing.is_unsupported_effort());
    assert_eq!(missing.facts[&ErrorFact::Reason], "unsupported_setting");
    assert_eq!(missing.facts[&ErrorFact::Name], "effort");
    assert!(
        missing
            .prose
            .contains("local/review: effort max unavailable")
    );
    for value in ["", "a b", "none", "off", "bad\n"] {
        refused(
            plain.clone().with_effort(value).resolve_for(&info, false),
            "invalid_value",
        );
    }
    info.default_effort = Some("max".into());
    refused(on.resolve_for(&info, false), "unsupported_setting");
    info.default_effort = None;
    refused(on.resolve_for(&info, false), "unknown_capability");
    info.controls.thinking_on = ThinkingActivation::Budget(n(1024));
    let manual = on.resolve_for(&info, false)?;
    assert_eq!(manual.thinking, Some(ThinkingRequest::Enabled));
    assert_eq!(manual.thinking_budget, Some(n(1024)));
    refused(
        manual
            .with_thinking(ThinkingRequest::Adaptive)
            .resolve_for(&info, false),
        "conflicting_settings",
    );
    Ok(())
}

#[test]
fn a_missing_control_cannot_be_fixed_by_substituting_an_effort_level() -> Result<(), Error> {
    let plain = InferenceOptions::default();
    for mode in [ThinkingSupport::Never, ThinkingSupport::Switchable] {
        let info = ModelDescriptor::new(profile().id, "", None, mode);
        for choice in ["xhigh", "highest", "lowest"] {
            refused(
                plain.clone().with_effort(choice).resolve_for(&info, false),
                "unsupported_setting",
            );
        }
    }
    let mut info = profile();
    info.controls.temperature = ModelControlSupport::Unsupported;
    let sampled = plain
        .with_effort("high")
        .with_temperature(SamplingTemperature::new(0.5)?);
    refused(sampled.resolve_for(&info, false), "unsupported_setting");
    Ok(())
}

#[test]
fn budgets_have_inclusive_native_bounds_and_strict_output_when_required() -> Result<(), Error> {
    let mut info = profile();
    let budget = |tokens| InferenceOptions::default().with_thinking_budget(n(tokens));
    for value in [1023, 8193] {
        refused(budget(value).resolve_for(&info, false), "invalid_value");
    }
    for value in [1024, 8192] {
        let exact = budget(value).with_max_tokens(n(value + 1));
        assert_eq!(
            exact.resolve_for(&info, false)?.thinking_budget,
            Some(n(value))
        );
    }
    refused(
        budget(4096).resolve_for(&info, false),
        "conflicting_settings",
    );
    info.controls.default_max_tokens = None;
    refused(
        budget(1024).resolve_for(&info, false),
        "conflicting_settings",
    );
    info.controls.budget_below_max_tokens = false;
    budget(8192)
        .with_max_tokens(n(256))
        .resolve_for(&info, false)?;
    info.controls.budget_range = None;
    refused(
        budget(1024).resolve_for(&info, false),
        "unsupported_setting",
    );
    Ok(())
}

#[test]
fn off_plus_effort_and_budget_plus_effort_are_independent() {
    let effort = InferenceOptions::default().with_effort("high");
    let off = effort.clone().with_thinking(ThinkingRequest::Disabled);
    let both = effort.with_thinking_budget(n(1024));
    for when_off in [false, true] {
        for with_budget in [false, true] {
            let mut info = profile();
            info.controls.effort_when_off = when_off;
            info.controls.effort_with_budget = with_budget;
            assert_eq!(off.resolve_for(&info, false).is_ok(), when_off);
            assert_eq!(both.resolve_for(&info, false).is_ok(), with_budget);
            refused(
                both.clone()
                    .with_thinking(ThinkingRequest::Disabled)
                    .resolve_for(&info, false),
                "conflicting_settings",
            );
        }
    }
}

#[test]
fn immutable_handles_merge_replace_and_reset_without_weakening_roles() -> Result<(), Error> {
    let info = profile();
    let initial = role(&info, Some(true));
    let review = initial.configure(
        ModelBindingOptions::new()
            .with_effort("highest")
            .with_temperature(Some(SamplingTemperature::new(0.25)?))
            .with_max_tokens(Some(n(12_288))),
        false,
    )?;
    assert_eq!(initial.invocation().effort, None);
    let edit = review.configure(
        ModelBindingOptions::new().with_thinking_budget(n(4096)),
        false,
    )?;
    assert_eq!(edit.invocation().effort, None);
    let reset = edit.configure(ModelBindingOptions::new(), true)?;
    assert_eq!(reset.required_thinking(), Some(true));
    let options = reset.effective_options(false)?;
    assert_eq!(options.thinking, Some(ThinkingRequest::Enabled));
    assert_eq!(options.max_tokens, Some(n(12_288)));
    assert_eq!(options.temperature, review.invocation().temperature);
    assert_eq!(options.thinking_budget, None);
    let disable = ModelBindingOptions::new().with_thinking(Some(false));
    refused(
        reset.configure(disable.clone(), false),
        "requirement_conflict",
    );
    refused(
        reset.with_invocation(disable).effective_options(false),
        "requirement_conflict",
    );
    let forbidden = role(&info, Some(false)).configure(ModelBindingOptions::new(), true)?;
    refused(
        forbidden.configure(ModelBindingOptions::new().with_effort("high"), false),
        "requirement_conflict",
    );
    refused(
        forbidden.configure(
            ModelBindingOptions::new().with_thinking_budget(n(1024)),
            false,
        ),
        "requirement_conflict",
    );
    refused(
        review.configure(ModelBindingOptions::new().with_effort("lowest"), true),
        "conflicting_settings",
    );
    Ok(())
}

#[test]
fn input_caps_apply_after_reserve_and_generation_limits_are_independent() -> Result<(), Error> {
    let mut info = profile();
    assert_eq!(info.input_limit(None), Some(28_672));
    info.controls.max_input = Some(n(16_384));
    assert_eq!(info.input_limit(None), Some(16_384));
    assert_eq!(info.input_limit(Some(n(24_576))), Some(8192));
    let plain = InferenceOptions::default();
    refused(
        plain
            .clone()
            .with_max_tokens(n(24_577))
            .resolve_for(&info, false),
        "invalid_value",
    );
    info.max_output = None;
    let large = plain.with_max_tokens(n(32_768));
    refused(large.resolve_for(&info, false), "invalid_value");
    info.controls.context_kind = ContextWindowLayout::Independent;
    large.resolve_for(&info, false)?;
    assert_eq!(info.input_limit(large.max_tokens), Some(16_384));
    assert_eq!(info.output_reserve(large.max_tokens), 0);
    info.controls.max_input = None;
    assert_eq!(info.input_limit(large.max_tokens), Some(32_768));
    info.controls = ModelControls::default();
    assert_eq!(info.output_reserve(None), 4096);
    info.max_output = Some(n(10_000));
    assert_eq!(info.output_reserve(None), 8192);
    info.context = None;
    assert_eq!(info.input_limit(None), None);
    info.controls.max_input = Some(n(9999));
    assert_eq!(info.input_limit(Some(n(8192))), Some(9999));
    Ok(())
}

#[test]
fn sampling_and_tool_rules_consider_implicit_thinking_and_tool_history() -> Result<(), Error> {
    let mut info = profile();
    info.controls.default_thinking = Some(true);
    info.controls.temperature = ModelControlSupport::WithoutThinking;
    info.controls.tools = ModelControlSupport::WithoutThinking;
    info.controls.max_temperature = Some(SamplingTemperature::new(1.0)?);
    let sampled = InferenceOptions::default().with_temperature(SamplingTemperature::new(1.0)?);
    refused(sampled.resolve_for(&info, false), "conflicting_settings");
    let off = sampled.with_thinking(ThinkingRequest::Disabled);
    off.resolve_for(&info, true)?;
    refused(
        off.with_temperature(SamplingTemperature::new(1.01)?)
            .resolve_for(&info, true),
        "invalid_value",
    );
    let tool = ToolOffer {
        name: "check".into(),
        description: String::new(),
        input_schema: json!({}),
    };
    let request = InferenceRequest::new(
        info.id.clone(),
        vec![Message::user("hi")],
        vec![tool],
        InferenceOptions::default(),
    )?;
    refused(request.resolve_for(&info), "conflicting_settings");
    info.controls.tools = ModelControlSupport::Unsupported;
    refused(
        role(&info, None).effective_options(true),
        "unsupported_setting",
    );
    let request = InferenceRequest::prompt(info.id.clone(), "hi").resolve_for(&info)?;
    let call = ToolCall::from_parts("a", "check", json!({}))?;
    let history = vec![
        Message::new(MessageRole::Assistant, vec![MessageBlock::tool_call(call)]),
        Message::tool("a", "done"),
    ];
    refused(request.with_messages(history), "unsupported_setting");
    Ok(())
}

#[test]
fn standalone_and_binding_freeze_the_same_options_and_detect_live_drift() -> Result<(), Error> {
    let info = profile();
    let handle =
        role(&info, None).configure(ModelBindingOptions::new().with_effort("highest"), false)?;
    let bound = InferenceRequest::from_binding(&handle, vec![Message::user("hi")], &[])?;
    let request = InferenceRequest::prompt(info.id.clone(), "hi")
        .with_options(InferenceOptions::default().with_effort(ThinkingEffort::Highest))
        .resolve_for(&info)?;
    assert_eq!(request, bound);
    assert_eq!(
        json!(request.options()),
        json!({"thinking":{"type":"enabled"},"effort":"max","max_tokens":4096})
    );
    let controls: ModelControls =
        serde_json::from_value(json!(info.controls)).expect("catalog round trip");
    assert_eq!(controls, info.controls);
    let mut live = info.clone();
    live.description.push_str(" updated");
    let continued = request
        .with_messages(vec![Message::user("again")])?
        .resolve_for(&live)?;
    assert_eq!(continued.requested_options(), bound.requested_options());
    assert_eq!(continued.options(), bound.options());
    live.effort_levels.push("new".into());
    refused(continued.resolve_for(&live), "requirement_conflict");
    live = info.clone();
    live.context = Some(n(16_384));
    refused(bound.clone().resolve_for(&live), "requirement_conflict");
    live = info;
    live.id = ModelId::new("different", "review")?;
    refused(bound.resolve_for(&live), "requirement_conflict");
    Ok(())
}

#[test]
fn with_temperature_rejects_non_finite_and_out_of_range() {
    for (bad, reason) in [
        (f64::NAN, "not_finite"),
        (f64::INFINITY, "not_finite"),
        (f64::NEG_INFINITY, "not_finite"),
        (-0.1, "out_of_range"),
        (2.5, "out_of_range"),
    ] {
        let error = SamplingTemperature::new(bad).expect_err("the temperature must be rejected");
        assert_eq!(error.code, ErrorCode::InvalidValue);
        assert_eq!(
            error.facts.get(&ErrorFact::Name),
            Some(&Value::from("temperature"))
        );
        assert_eq!(
            error.facts.get(&ErrorFact::Reason),
            Some(&Value::from(reason))
        );
        assert!(!error.prose.contains(&error.message), "{error:?}");
    }
    assert_eq!(
        SamplingTemperature::new(2.5)
            .expect_err("2.5 is out of range")
            .message,
        "temperature 2.5 is outside the supported range [0.0, 2.0]"
    );
    for valid in [0.0, 0.7, TEMPERATURE_MAX] {
        assert_eq!(
            SamplingTemperature::new(valid).map(SamplingTemperature::get),
            Ok(valid)
        );
    }
}
