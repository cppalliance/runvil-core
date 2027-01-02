//! Settings checks against synthetic deployment profiles.

use std::num::NonZeroU32;

use serde_json::json;

use super::*;
use crate::{ModelBinding, ModelCatalog, ModelControls, ModelDeprecation, ModelRole, ModelTarget};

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
        ModelTarget::role(ModelRole::new("reviewer").expect("valid role")),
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
fn catalog_checks_distinguish_reading_writing_and_combining_images() -> Result<(), Error> {
    let mut info = profile();
    let options = &InferenceOptions::default();
    info.validate_chat()?;
    info.validate_image_input()?;
    info.validate_image_output()?;
    info.validate_tools_with_image_input()?;

    info.input.image = Some(true);
    info.output.image = Some(false);
    info.controls.tools = ModelControlSupport::Supported;
    info.controls.tools_with_image_input = Some(false);
    info.validate_tools(options)?;
    info.validate_image_input()?;
    refused(info.validate_image_output(), "unsupported_setting");
    refused(
        info.validate_tools_with_image_input(),
        "unsupported_setting",
    );
    info.controls.tools_with_image_input = Some(true);
    info.validate_tools_with_image_input()?;

    info.kind = Some(ModelWorkload::Chat);
    info.output.text = None;
    info.validate_chat()?;
    info.output.text = Some(false);
    refused(info.validate_chat(), "unsupported_setting");

    info.kind = Some(ModelWorkload::Image);
    info.input.image = Some(false);
    info.output.image = Some(true);
    info.validate_available()?;
    info.validate_image_output()?;
    refused(info.validate_chat(), "unsupported_workload");
    refused(info.validate_image_input(), "unsupported_setting");
    let retired = info.with_deprecation(ModelDeprecation {
        status: "retired".into(),
        date: None,
        replacement: None,
    });
    refused(retired.validate_chat(), "model_unavailable");
    Ok(())
}

#[test]
fn lifecycle_only_blocks_explicit_status_and_keeps_catalog_inspectable() -> Result<(), Error> {
    for status in ["deprecated", "legacy", "planned", "retired", "rerouted"] {
        let info = profile().with_deprecation(ModelDeprecation {
            status: status.into(),
            date: Some("2000-01-01".into()),
            replacement: (status != "retired").then(|| "review-v2".into()),
        });
        let catalog = ModelCatalog::new([info.clone()])?;
        let saved = catalog.get(info.id()).expect("catalog entry");
        if matches!(status, "retired" | "rerouted") {
            refused(saved.validate_available(), "model_unavailable");
            let error = saved.validate_chat().expect_err("blocked model");
            assert!(error.prose.contains(status));
            assert_eq!(error.prose.contains("review-v2"), status == "rerouted");
        } else {
            saved.validate_chat()?;
        }
        assert_eq!(catalog.models(), &[info]);
    }
    Ok(())
}

#[test]
fn image_tool_flag_preserves_unknown_and_explicit_values_on_the_wire() {
    for value in [None, Some(true), Some(false)] {
        let controls: ModelControls = serde_json::from_value(json!({
            "tools_with_image_input": value
        }))
        .unwrap();
        assert_eq!(controls.tools_with_image_input, value);
        let wire = serde_json::to_value(&controls).unwrap();
        assert_eq!(
            wire.get("tools_with_image_input"),
            value.map(Value::Bool).as_ref()
        );
        assert_eq!(
            serde_json::from_value::<ModelControls>(wire).unwrap(),
            controls
        );
    }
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
fn generation_limits_respect_the_window_layout() -> Result<(), Error> {
    let mut info = profile();
    info.controls.max_input = Some(n(16_384));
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
    Ok(())
}

#[test]
fn sampling_and_tool_rules_consider_implicit_thinking() -> Result<(), Error> {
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
    refused(
        InferenceOptions::default().resolve_for(&info, true),
        "conflicting_settings",
    );
    info.controls.tools = ModelControlSupport::Unsupported;
    refused(
        role(&info, None).effective_options(true),
        "unsupported_setting",
    );
    Ok(())
}

#[test]
fn controls_survive_the_catalog_round_trip() {
    let info = profile();
    let controls: ModelControls =
        serde_json::from_value(json!(info.controls)).expect("catalog round trip");
    assert_eq!(controls, info.controls);
}

#[test]
fn invalid_settings_are_rejected_on_decode() {
    for invalid in [
        json!({"temperature":2.01}),
        json!({"temperature":-1}),
        json!({"temperature":3}),
        json!({"temperature":"0.5"}),
        json!({"max_tokens":0}),
        json!({"thinking_budget":0}),
        json!({"thinking_budget":-1}),
        json!({"effort":42}),
        json!({"effort":""}),
        json!({"effort":"off"}),
        json!({"effort":"none"}),
        json!({"effort":"high "}),
        json!({"model":"override"}),
    ] {
        assert!(
            serde_json::from_value::<InferenceOptions>(invalid.clone()).is_err(),
            "expected {invalid} to fail"
        );
    }
    for valid_int in [0, 1, 2] {
        let decoded: InferenceOptions =
            serde_json::from_value(json!({"temperature": valid_int})).expect("valid int temp");
        assert_eq!(
            decoded.temperature.map(SamplingTemperature::get),
            Some(f64::from(valid_int))
        );
    }
}

#[test]
fn three_layer_binding_options_allow_lua_override_and_reset_to_caller_baseline() -> Result<(), Error>
{
    let info = profile();
    // 1. Caller binding `{ thinking = false, max_tokens = 8192 }` does not lock `required_thinking`,
    //    so Lua can override with `{ effort = "high", temperature = 0.2 }` and later reset back to
    //    the caller's `thinking = false` via `thinking = "default"`.
    let base = ModelBinding::new(
        ModelTarget::role(ModelRole::new("writer")?),
        info.description(),
        info.id().clone(),
        ModelBindingOptions::new(),
        info.context(),
    )
    .with_catalog_info(info.clone())
    .with_binding_options(
        ModelBindingOptions::new()
            .with_thinking(Some(false))
            .with_max_tokens(Some(n(8192))),
    );
    assert_eq!(base.required_thinking(), None);
    let base_eff = base.effective_options(false)?;
    assert_eq!(base_eff.thinking, Some(ThinkingRequest::Disabled));
    assert_eq!(base_eff.max_tokens, Some(n(8192)));

    let lua_override = base.configure(
        ModelBindingOptions::new()
            .with_effort("high")
            .with_temperature(Some(SamplingTemperature::new(0.2)?)),
        false,
    )?;
    let override_eff = lua_override.effective_options(false)?;
    assert_eq!(override_eff.thinking, Some(ThinkingRequest::Enabled));
    assert_eq!(override_eff.effort, Some(ThinkingEffort::from("high")));
    assert_eq!(override_eff.max_tokens, Some(n(8192)));
    assert_eq!(
        override_eff.temperature,
        Some(SamplingTemperature::new(0.2)?)
    );
    assert_eq!(lua_override.invocation().max_tokens, None);
    assert_eq!(lua_override.merged_options().max_tokens, Some(n(8192)));

    let reset = lua_override.configure(ModelBindingOptions::new(), true)?;
    let reset_eff = reset.effective_options(false)?;
    assert_eq!(reset_eff.thinking, Some(ThinkingRequest::Disabled));
    assert_eq!(reset_eff.effort, None);
    assert_eq!(reset_eff.max_tokens, Some(n(8192)));
    assert_eq!(reset_eff.temperature, Some(SamplingTemperature::new(0.2)?));

    // 2. When prompt declares `thinking: true`, caller binding `{ thinking = false }` is rejected.
    let conflicted = base
        .with_required_thinking(Some(true))
        .effective_options(false);
    refused(conflicted, "requirement_conflict");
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
