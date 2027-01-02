//! Tests for the `models` namespace: `use`, `get`, and the section's current model.

use std::num::NonZeroU32;

use runvil_types::{
    ContextWindowLayout, ErrorCode, ErrorFact, ModelBinding, ModelBindingOptions, ModelBindings,
    ModelControls, ModelDescriptor, ModelId, ModelRole, ModelTarget, SamplingTemperature,
    ThinkingSupport,
};

use crate::test_vm::{BuiltVm, TestVm};

/// A bound role for the shared set, under `label`, on the model `model`.
fn bound_role(label: &str, model: &str) -> ModelBinding {
    ModelBinding::new(
        ModelTarget::role(ModelRole::new(label).expect("test role is valid")),
        "A general model for tests",
        ModelId::new("test", model).expect("a static model id is valid"),
        ModelBindingOptions::new(),
        std::num::NonZeroU32::new(8192).expect("8192 is non-zero"),
    )
}

/// A fresh VM with the `models` table installed over a shared set holding
/// the `default` and `strong` roles.
#[track_caller]
fn models_vm() -> BuiltVm {
    let mut models = ModelBindings::default();
    models.push(bound_role("default", "m1"));
    models.push(bound_role("strong", "m2"));
    TestVm::new().models(models).shims().build()
}

/// The label of the section's current model, if it has one.
#[track_caller]
fn current_label(vm: &BuiltVm) -> Option<String> {
    vm.current_model()
        .expect("the current model is readable")
        .map(|binding| binding.alias().to_owned())
}

#[test]
fn changing_a_model_only_forks_a_shared_sys_when_the_slot_changes() {
    use std::sync::Arc;

    use serde_json::json;

    for (seed, name) in [
        (json!({}), Some("absent")),
        (json!({"model": "same"}), Some("same")),
        (json!({"model": null}), None),
    ] {
        let snapshot = Arc::new(seed);
        let mut live = Arc::clone(&snapshot);
        super::set_live_model(&mut live, name);
        assert!(Arc::ptr_eq(&live, &snapshot));
    }
    let snapshot = Arc::new(json!({"model": "old"}));
    let mut live = Arc::clone(&snapshot);
    super::set_live_model(&mut live, None);
    assert_eq!(snapshot["model"], "old");
    assert_eq!(live["model"], json!(null));
    super::set_live_model(&mut live, Some("new"));
    assert_eq!(live["model"], "new");
}

#[test]
fn staging_a_model_keeps_the_selection_and_visible_sys_together() {
    let vm = models_vm();
    vm.stage_current_model(bound_role("default", "m1")).unwrap()();
    assert!(vm.eval::<bool>("return not pcall(function() return sys.model end)"));
    vm.install_sys_model(Some("m1"))
        .expect("the seed model is visible");
    vm.install_lazy_prose(|state| {
        assert_eq!(state.sys["model"], "m1");
        Ok(state.sys["model"].as_str().unwrap().to_owned())
    })
    .expect("install a lazy render");
    let before: String = vm.eval("return prose");
    drop(vm.stage_current_model(bound_role("strong", "m2")).unwrap());
    assert_eq!(current_label(&vm).as_deref(), Some("default"));
    assert_eq!(vm.eval::<String>("return sys.model"), "m1");

    vm.stage_current_model(bound_role("strong", "m2")).unwrap()();
    assert_eq!(current_label(&vm).as_deref(), Some("strong"));
    let values: (String, String) = vm.eval("return prose, sys.model");
    assert_eq!(before, "m1");
    assert_eq!(values, ("m1".into(), "m2".into()));

    vm.set_current_model(ModelBinding::anonymous(ModelRole::default_role(), None))
        .unwrap();
    assert!(vm.eval::<bool>("return sys.model == nil and prose == 'm1'"));
}

#[test]
fn the_models_namespace_and_handles_expose_documented_fields_and_no_methods() {
    let mut models = ModelBindings::default();
    let info = ModelDescriptor::new(
        ModelId::new("test", "m1").expect("id"),
        "",
        NonZeroU32::new(8192),
        ThinkingSupport::Switchable,
    );
    models.push(
        bound_role("default", "m1")
            .with_catalog_info(info)
            .with_invocation(ModelBindingOptions::new().with_thinking(Some(true)))
            .with_max_output(std::num::NonZeroU32::new(4096).expect("4096 is non-zero"))
            .with_provider("acme"),
    );
    let vm = TestVm::new().models(models).shims().build();
    vm.assert_values(&[
        ("type(models.use)", r#""function""#),
        ("type(models.get)", r#""function""#),
        ("models.stop", "nil"),
        ("type(models.infer)", r#""function""#),
        ("models.get('default').name", r#""default""#),
        (
            "local h = models.get('default'); \
             return h.label .. '|' .. h.model_id .. '|' .. h.description .. '|' .. h.context \
             .. '|' .. h.max_output .. '|' .. tostring(h.thinking) .. '|' .. h.provider",
            r#""default|m1|A general model for tests|8192|4096|true|acme""#,
        ),
    ]);
    for method in ["infer", "loop", "stop"] {
        let error = vm.refusal(&format!("return models.get('default').{method}"));
        assert!(
            error.contains(method),
            "a handle has no `{method}`: {error}"
        );
    }
}

#[test]
fn models_use_unseals_view_options() {
    let mut models = ModelBindings::default();
    models.push(bound_role("default", "m1"));
    models.push(bound_role("strong", "m2"));
    let args = serde_json::json!({
        "opts": { "temperature": 0.5, "max_tokens": 64 },
        "bad": { "temperature": 3.0 },
    });
    let vm = TestVm::new().models(models).args(&args).shims().build();
    vm.exec("var.opts = { temperature = 0.25, max_tokens = 128 }");
    vm.exec("models.use('strong', var.opts)");
    assert_eq!(current_label(&vm).as_deref(), Some("strong"));
    assert_eq!(effective_sampling(&vm), (Some(0.25), Some(128)));
    vm.exec("models.use('default', args.opts)");
    assert_eq!(current_label(&vm).as_deref(), Some("default"));
    assert_eq!(effective_sampling(&vm), (Some(0.5), Some(64)));
    vm.assert_raises(&[(
        "models.use('strong', args.bad)",
        "models.use option temperature 3 is outside the supported range [0.0, 2.0]",
    )]);
    assert_eq!(current_label(&vm).as_deref(), Some("default"));
    vm.teardown();
}

#[test]
fn models_use_and_current_track_roles_and_handles() {
    assert_eq!(current_label(&TestVm::new().build()), None);
    let vm = models_vm();
    assert_eq!(current_label(&vm).as_deref(), Some("default"));
    vm.assert_values(&[
        (
            "local h = models.current(); return h.label .. '|' .. h.model_id",
            r#""default|m1""#,
        ),
        (
            "local h = models.use('strong'); return h.label .. '|' .. h.name",
            r#""strong|strong""#,
        ),
        (
            "local h = models.current(); return h.label .. '|' .. h.model_id",
            r#""strong|m2""#,
        ),
        (
            "local prev = models.get('default'); \
             local h = models.use(prev); \
             return h.label .. '|' .. h.model_id",
            r#""default|m1""#,
        ),
    ]);
    assert_eq!(current_label(&vm).as_deref(), Some("default"));
    vm.exec("local prev = models.current(); models.use('strong'); models.use(prev, { temperature = 0.2 })");
    assert_eq!(current_label(&vm).as_deref(), Some("default"));
    assert_eq!(effective_sampling(&vm), (Some(0.2), None));
}

#[test]
fn models_use_get_and_current_reject_unknown_roles_missing_bindings_and_bad_targets() {
    let vm = models_vm();
    vm.assert_raises(&[
        (
            "models.use('reviewer')",
            "the caller supplied no model for the reviewer role",
        ),
        (
            "models.get('reviewer')",
            "the caller supplied no model for the reviewer role",
        ),
        (
            "models.use('fast')",
            "the caller supplied no model for the fast role",
        ),
        (
            "models.use(5)",
            "models.use takes a model role name or a model handle, got number",
        ),
        (
            "models.use(context)",
            "models.use takes a model role name or a model handle, got userdata",
        ),
    ]);
    assert_eq!(
        current_label(&vm).as_deref(),
        Some("default"),
        "a rejected call must not select"
    );

    let empty = TestVm::new().shims().build();
    empty.assert_raises(&[
        (
            "models.use('default')",
            "the caller supplied no model for the default role",
        ),
        (
            "models.get('default')",
            "the caller supplied no model for the default role",
        ),
        ("models.current()", "the caller supplied no model"),
        (
            "models.get('ghost')",
            "the caller supplied no model for the ghost role",
        ),
    ]);
}

#[test]
fn models_use_options_reach_the_handle_and_selection_without_mutating_role_defaults() {
    let vm = models_vm();
    vm.assert_values(&[
        (
            "local h = models.use('default', { temperature = 0.3, max_tokens = 256 }); \
             return { h.temperature, h.max_tokens }",
            "[0.3,256]",
        ),
        (
            "models.use('default', { max_tokens = 512.0 }).max_tokens",
            "512",
        ),
        (
            "local h = models.use('default', { temperature = 0 }); \
             return { h.temperature, h.max_tokens == nil }",
            "[0,true]",
        ),
        (
            "local h = models.use('default', { temperature = -0.0 }); \
             return { h.temperature, h.max_tokens == nil }",
            "[0,true]",
        ),
        (
            "models.use('default', { temperature = 0.5, max_tokens = 64 }); \
             local h = models.get('default'); \
             return { h.temperature == nil, h.max_tokens == nil }",
            "[true,true]",
        ),
    ]);
    assert_eq!(effective_sampling(&vm), (Some(0.5), Some(64)));
    vm.assert_values(&[(
        "local h = models.use('default'); return { h.temperature == nil, h.max_tokens == nil }",
        "[true,true]",
    )]);
    assert_eq!(
        effective_sampling(&vm),
        (None, None),
        "a plain models.use clears the earlier options"
    );
}

#[test]
fn models_use_rejects_invalid_options_without_selecting() {
    let vm = models_vm();
    vm.assert_raises(&[
        (
            "models.use('strong', { temperature = 2.5 })",
            "models.use option temperature 2.5 is outside the supported range [0.0, 2.0]",
        ),
        (
            "models.use('strong', { temperature = -0.1 })",
            "models.use option temperature -0.1 is outside the supported range [0.0, 2.0]",
        ),
        (
            "models.use('strong', { temperature = 0/0 })",
            "models.use option temperature must be finite, got NaN",
        ),
        (
            "models.use('strong', { temperature = math.huge })",
            "models.use option temperature must be finite, got inf",
        ),
        (
            "models.use('strong', { temperature = 'hot' })",
            "models.use option temperature must be a number, got string",
        ),
        (
            "models.use('strong', { max_tokens = 0 })",
            "models.use option max_tokens must be an integer in [1, 4294967295], got 0",
        ),
        (
            "models.use('strong', { max_tokens = -1 })",
            "models.use option max_tokens must be an integer in [1, 4294967295], got -1",
        ),
        (
            "models.use('strong', { max_tokens = 1.5 })",
            "models.use option max_tokens must be an integer in [1, 4294967295], got 1.5",
        ),
        (
            "models.use('strong', { max_tokens = math.huge })",
            "models.use option max_tokens must be an integer in [1, 4294967295], got inf",
        ),
        (
            "models.use('strong', { max_tokens = 'many' })",
            "models.use option max_tokens must be an integer in [1, 4294967295], got string",
        ),
        (
            "models.use('strong', { top_p = 0.9 })",
            "models.use option \"top_p\" is unknown: expected temperature, max_tokens, thinking, effort or thinking_budget",
        ),
        (
            "models.use('strong', { 0.5 })",
            "models.use option names must be strings, got integer",
        ),
        (
            "models.use('strong', 'fast')",
            "models.use options must be a table, got string",
        ),
        (
            "models.use('strong', {}, 1)",
            "models.use takes at most 2 arguments, got 3",
        ),
    ]);
    assert_eq!(
        current_label(&vm).as_deref(),
        Some("default"),
        "a rejected call must not select"
    );
}

#[test]
fn models_use_reports_the_first_bad_option_in_key_order_on_every_state() {
    // Each fresh state walks `pairs` under its own hash seed; the rejection
    // must not follow that walk. Every option in a case is bad, so the
    // rejection names the first of its keys in the shared order: booleans,
    // then numbers, then names bytewise.
    for (options, expected) in [
        (
            "{ top_p = 1, max_tokens = 0, temperature = 3 }",
            "models.use option max_tokens must be an integer in [1, 4294967295], got 0",
        ),
        (
            "{ temperature = 3, top_p = 1 }",
            "models.use option temperature 3 is outside the supported range [0.0, 2.0]",
        ),
        (
            "{ 'x', [true] = 1, temperature = 3 }",
            "models.use option names must be strings, got boolean",
        ),
    ] {
        let chunk = format!("models.use('strong', {options})");
        for _ in 0..32 {
            models_vm().assert_raises(&[(&chunk, expected)]);
        }
    }
}

#[test]
fn models_use_reads_an_options_table_too_large_to_hold_a_reference_to_each_entry() {
    // `mlua` panics when Rust holds about a million Lua references, and each
    // entry here is one.
    models_vm().assert_raises(&[(
        "local options = {} for i = 1, 1200000 do options[i] = 'x' end \
         models.use('strong', options)",
        "models.use option names must be strings, got integer",
    )]);
}

/// The section's current model's `(temperature, max_tokens)`, read the way
/// the Engine's Chat-effect sites read it.
#[track_caller]
fn effective_sampling(vm: &BuiltVm) -> (Option<f64>, Option<u32>) {
    let binding = vm
        .current_model()
        .expect("the model state is readable")
        .expect("a selection resolves");
    let invocation = binding.invocation();
    (
        invocation.temperature.map(SamplingTemperature::get),
        invocation.max_tokens.map(std::num::NonZeroU32::get),
    )
}

#[test]
fn a_poisoned_selection_reaches_the_caller_as_an_internal_error() {
    let vm = models_vm();
    let poisoner = std::sync::Arc::clone(&vm.selection);
    let _ = std::thread::spawn(move || {
        let _guard = poisoner.lock().expect("unpoisoned");
        panic!("poison the model selection");
    })
    .join();

    let error = vm
        .current_model()
        .expect_err("a poisoned selection cannot be read");
    assert!(
        error.code == runvil_types::ErrorCode::Internal
            && error.message == "internal invariant violated: model selection lock was poisoned",
        "the lock failure is Engine misuse, neither an authoring nor a model failure: {error:?}"
    );
}

#[test]
fn a_poisoned_selection_raises_the_internal_failure_inside_lua() {
    let mut models = ModelBindings::default();
    models.push(bound_role("default", "m1"));
    let vm = TestVm::new().models(models).shims().build();
    let poisoner = std::sync::Arc::clone(&vm.selection);
    let _ = std::thread::spawn(move || {
        let _guard = poisoner.lock().expect("unpoisoned");
        panic!("poison the model selection");
    })
    .join();

    vm.assert_values(&[(
        "local _, current = pcall(models.current)\n\
         local _, chosen = pcall(models.use, 'default')\n\
         return tostring(current.kind) .. ':' .. tostring(chosen.kind)",
        r#""internal:internal""#,
    )]);
}

#[test]
fn models_available_filters_by_kind_exposes_metadata_and_produces_selectable_handles() {
    use runvil_types::{ModelCatalog, ModelWorkload};

    let chat_info = ModelDescriptor::new(
        ModelId::new("anthropic", "claude-sonnet-4-6").expect("id"),
        "Claude Sonnet 4.6",
        NonZeroU32::new(200_000),
        Some(ThinkingSupport::Switchable),
    )
    .with_kind(Some(ModelWorkload::Chat))
    .with_provider("anthropic")
    .with_images(true);

    let tts_info = ModelDescriptor::new(
        ModelId::new("elevenlabs", "eleven-v3").expect("id"),
        "Eleven v3",
        None,
        Some(ThinkingSupport::Never),
    )
    .with_kind(Some(ModelWorkload::Speech))
    .with_provider("elevenlabs")
    .with_images(false)
    .with_voices(vec!["aria".to_owned(), "river".to_owned()]);

    let unknown_info = ModelDescriptor::new(
        ModelId::new("local", "unannotated").expect("id"),
        "Unannotated",
        None,
        None,
    )
    .with_kind(Some(ModelWorkload::Embedding));

    let catalog = ModelCatalog::new([chat_info, tts_info, unknown_info]).expect("catalog");
    let vm = TestVm::new().catalog(catalog).shims().build();

    vm.assert_values(&[
        ("return #models.available()", "3"),
        ("return #models.available('chat')", "1"),
        ("return #models.available('speech')", "1"),
        ("return #models.available('embedding')", "1"),
        ("return #models.available('image')", "0"),
        (
            "local c = models.available('chat')[1]; \
             return { c.name, c.model_id, c.provider, c.kind, c.images, #c.voices }",
            r#"["anthropic/claude-sonnet-4-6","claude-sonnet-4-6","anthropic","chat",true,0]"#,
        ),
        (
            "local s = models.available('speech')[1]; \
             return { s.name, s.kind, s.images, s.voices[1], s.voices[2] }",
            r#"["elevenlabs/eleven-v3","speech",false,"aria","river"]"#,
        ),
        (
            "local u = models.available('embedding')[1]; return u.images == nil",
            "true",
        ),
        (
            "local chosen = models.use(models.available('chat')[1], { temperature = 0.2 }); \
             return { models.current().model_id, chosen.temperature }",
            r#"["claude-sonnet-4-6",0.2]"#,
        ),
    ]);

    vm.assert_raises(&[
        (
            "models.available('bogus')",
            "models.available kind \"bogus\" is unknown: expected chat, embedding, classifier, speech, transcription, image or video",
        ),
        (
            "models.available('chat', 'extra')",
            "models.available takes at most 1 argument, got 2",
        ),
    ]);
}

fn reasoning_vm() -> BuiltVm {
    let info = ModelDescriptor::new(
        ModelId::new("test", "review").expect("id"),
        "",
        NonZeroU32::new(8192),
        ThinkingSupport::Switchable,
    )
    .with_effort_levels(vec!["minimal".into(), "medium".into(), "high".into()])
    .with_default_effort("medium")
    .with_max_output(NonZeroU32::new(4096))
    .with_controls(ModelControls {
        budget_range: Some(
            NonZeroU32::new(1024).expect("positive")..=NonZeroU32::new(3072).expect("positive"),
        ),
        budget_below_max_tokens: true,
        ..ModelControls::default()
    });
    let mut models = ModelBindings::default();
    models.push(bound_role("default", "unverified"));
    models.push(bound_role("strong", "review").with_catalog_info(info.clone()));
    models.push(
        ModelBinding::new(
            ModelTarget::role(ModelRole::new("small").expect("valid role")),
            "",
            info.id().clone(),
            ModelBindingOptions::new().with_thinking(Some(false)),
            info.context(),
        )
        .with_catalog_info(info),
    );
    let independent = ModelDescriptor::new(
        ModelId::new("test", "independent").expect("id"),
        "",
        NonZeroU32::new(8192),
        ThinkingSupport::Always,
    )
    .with_controls(ModelControls {
        context_kind: ContextWindowLayout::Independent,
        ..ModelControls::default()
    });
    models.push(bound_role("fast", "independent").with_catalog_info(independent));
    TestVm::new().models(models).shims().build()
}

#[test]
fn model_capabilities_are_read_only_and_distinct_from_selections() {
    reasoning_vm().exec(
        r#"
        local base = models.get("strong")
        assert(base.context_kind == "shared" and base.max_output == 4096)
        assert(base.thinking_mode == "switchable" and base.thinking == nil)
        assert(base.default_effort == "medium" and base.effort == nil)
        assert(table.concat(base.effort_levels, ",") == "minimal,medium,high")
        assert(base.budget_range.min == 1024 and base.budget_range.max == 3072)
        assert(base.thinking_budget == nil)
        assert(not pcall(function() base.effort = "medium" end))
        assert(not pcall(function() base.effort_levels[1] = "max" end))
        assert(not pcall(function() base.budget_range.min = 0 end))
        local other = models.current()
        assert(other.thinking_mode == nil and other.effort_levels == nil)
        assert(other.budget_range == nil and other.default_effort == nil)
        local fast = models.get("fast", {max_tokens = 8192})
        assert(fast.thinking_mode == "always" and fast.context_kind == "independent")
        assert(fast.max_tokens == fast.context)
    "#,
    );
}

#[track_caller]
fn assert_changed(vm: &BuiltVm, live: &ModelBinding, detail: &str) {
    let error = vm.check_model_reads(live).expect_err("capability changed");
    assert_eq!(error.code, ErrorCode::RequirementsUnmet);
    assert_eq!(error.facts[&ErrorFact::Reason], "capability_changed");
    for text in [&error.message, &error.prose] {
        assert!(
            text.contains(live.alias()) && text.contains(detail),
            "{text}"
        );
    }
}

#[test]
fn each_capability_check_compares_what_its_lua_getter_returned() {
    use runvil_types::ModelWorkload;

    let info = ModelDescriptor::new(
        ModelId::new("test", "review").unwrap(),
        "",
        NonZeroU32::new(8192),
        ThinkingSupport::Switchable,
    )
    .with_max_output(NonZeroU32::new(4096))
    .with_kind(ModelWorkload::Chat)
    .with_images(false)
    .with_voices(vec!["alto".into(), "bass".into()])
    .with_effort_levels(vec!["low".into(), "high".into()])
    .with_default_effort("low")
    .with_controls(ModelControls {
        budget_range: Some(NonZeroU32::MIN..=NonZeroU32::new(512).unwrap()),
        ..ModelControls::default()
    });
    let frozen = ModelBinding::catalog(info);
    let mut next = frozen.render_info();
    next.context = NonZeroU32::new(16384);
    next.controls.context_kind = ContextWindowLayout::Independent;
    next.max_output = NonZeroU32::new(2048);
    next.kind = Some(ModelWorkload::Speech);
    next.input.image = Some(true);
    next.voices.reverse();
    next.thinking = Some(ThinkingSupport::Always);
    next.effort_levels.reverse();
    next.default_effort = Some("high".into());
    next.controls.budget_range = Some(NonZeroU32::new(2).unwrap()..=NonZeroU32::new(256).unwrap());
    let live = ModelBinding::catalog(next);

    for (field, assertion, values) in [
        ("context", "v == 8192", "8192, live 16384"),
        (
            "context_kind",
            "v == 'shared'",
            r#""shared", live "independent""#,
        ),
        ("max_output", "v == 4096", "4096, live 2048"),
        ("kind", "v == 'chat'", r#""chat", live "speech""#),
        ("images", "v == false", "false, live true"),
        (
            "voices",
            "table.concat(v, ',') == 'alto,bass'",
            r#"["alto", "bass"], live ["bass", "alto"]"#,
        ),
        (
            "thinking_mode",
            "v == 'switchable'",
            r#""switchable", live "always""#,
        ),
        (
            "effort_levels",
            "table.concat(v, ',') == 'low,high'",
            r#"["low", "high"], live ["high", "low"]"#,
        ),
        ("default_effort", "v == 'low'", r#""low", live "high""#),
        (
            "budget_range",
            "v.min == 1 and v.max == 512",
            "{min=1, max=512}, live {min=2, max=256}",
        ),
    ] {
        let vm = TestVm::new().shims().build();
        vm.set_current_model(frozen.clone()).unwrap();
        vm.exec(&format!(
            "local v = models.current().{field}; assert({assertion})"
        ));
        vm.check_model_reads(&frozen).unwrap();
        assert_changed(&vm, &live, &format!("'{field}' changed: observed {values}"));
    }
}

#[test]
fn identity_options_and_unread_capabilities_do_not_constrain_a_rebind() {
    let vm = models_vm();
    vm.exec(
        r#"
        local h = models.use("default", {temperature = 0.25, max_tokens = 32})
        assert(h.label == h.name and h.model_id == "m1")
        assert(h.description ~= nil and h.provider == nil)
        assert(h.temperature == 0.25 and h.max_tokens == 32)
        assert(h.thinking == nil and h.effort == nil and h.thinking_budget == nil)
    "#,
    );
    let unresolved = ModelBinding::anonymous(ModelRole::default_role(), None);
    vm.check_model_reads(&unresolved).unwrap();
    vm.exec("assert(models.current().context == 8192); models.use('strong')");
    let replacement = bound_role("default", "new")
        .with_provider("other")
        .with_max_output(NonZeroU32::new(512));
    vm.check_model_reads(&replacement).unwrap();
    assert_changed(
        &vm,
        &unresolved,
        "'context' changed: observed 8192, live nil",
    );
}

#[test]
fn nil_differs_from_empty_and_false_in_fixed_field_order() {
    let vm = models_vm();
    let base = bound_role("default", "m1");
    let mut info = base.render_info().with_images(false);
    info.thinking = Some(ThinkingSupport::Never);
    let live = base.with_catalog_info(info);
    vm.exec("local h = models.current(); assert(h.effort_levels == nil and #h.voices == 0)");
    assert_changed(&vm, &live, "'effort_levels' changed: observed nil, live []");
    vm.exec("assert(models.current().images == nil)");
    assert_changed(&vm, &live, "'images' changed: observed nil, live false");
}

#[test]
fn a_join_switch_and_rereads_keep_the_first_conflict_only_in_this_section() {
    use crate::CoroStep;
    use crate::test_vm::block;

    let vm = models_vm();
    vm.exec("assert(models.current().max_output == nil)");
    let join = block("assert(tasks.join({'0.1'})[1].ok)");
    let CoroStep::Yielded(thread, _) = vm.start_block_coro(&join).unwrap() else {
        panic!("join should suspend")
    };
    let switched = bound_role("default", "m2").with_max_output(NonZeroU32::new(1024));
    vm.set_current_model(switched.clone()).unwrap();
    let step = vm
        .resume_block_coro(&join, &thread, (true, "0.1", true, "done"))
        .unwrap();
    assert!(matches!(step, CoroStep::Done(_)));
    assert_changed(
        &vm,
        &switched,
        "'max_output' changed: observed nil, live 1024",
    );
    vm.exec("assert(models.current().max_output == 1024)");
    vm.set_current_model(switched.clone().with_max_output(NonZeroU32::new(2048)))
        .unwrap();
    vm.exec("assert(models.current().max_output == 2048); assert(models.use('default').max_output == nil)");
    let original = bound_role("default", "m1");
    assert_changed(&vm, &original, "observed nil and 1024, live nil");
    assert_changed(&vm, &switched, "observed nil and 1024, live 1024");

    let fresh = models_vm();
    fresh.check_model_reads(&switched).unwrap();
    fresh.exec("assert(models.current().max_output == nil)");
    fresh.check_model_reads(&original).unwrap();
    assert_changed(&vm, &original, "observed nil and 1024, live nil");
}

#[test]
fn a_member_read_distinguishes_same_label_and_same_deployment_targets() {
    let member = |index, name| {
        let id = ModelId::new("test", name).unwrap();
        ModelBinding::new(
            ModelTarget::RoleMember {
                role: ModelRole::new("reviewers").unwrap(),
                index: NonZeroU32::new(index).unwrap(),
                id: id.clone(),
            },
            "",
            id,
            ModelBindingOptions::new(),
            None,
        )
    };
    let vm = models_vm();
    let selected = member(1, "a");
    vm.set_current_model(selected.clone()).unwrap();
    vm.exec("assert(models.current().max_output == nil)");
    for other in [
        member(1, "b"),
        member(2, "a"),
        bound_role("reviewers", "a"),
        ModelBinding::catalog(selected.render_info()),
    ] {
        vm.check_model_reads(&other.with_max_output(NonZeroU32::new(512)))
            .unwrap();
    }
    let live = selected.with_max_output(NonZeroU32::new(512));
    assert_changed(&vm, &live, "reviewers[1] (test/a)");
}

#[test]
fn detached_handles_work_and_borrow_failures_do_not_record_reads() {
    let binding = bound_role("default", "m1");
    let handle = super::LuaModelHandle::from_binding(binding.clone());
    let getter = "local h = ...; return h.context";
    let lua = mlua::Lua::new();
    assert_eq!(lua.load(getter).call::<u32>(handle.clone()).unwrap(), 8192);

    let vm = models_vm();
    let held = vm.lua().app_data_mut::<super::ModelReads>().unwrap();
    assert_eq!(
        vm.check_model_reads(&binding).unwrap_err().code,
        ErrorCode::Internal
    );
    vm.lua().load(getter).call::<u32>(handle).unwrap_err();
    drop(held);
    vm.check_model_reads(&ModelBinding::anonymous(ModelRole::default_role(), None))
        .unwrap();
}

#[test]
fn configured_handles_inherit_sampling_and_replace_reasoning_as_a_group() {
    let vm = reasoning_vm();
    vm.exec(
        r#"
        var.opts = {effort = "highest", max_tokens = 4096, temperature = 0.25}
        local review = models.get("strong", var.opts)
        assert(review.effort == "high" and review.thinking == true)
        local inherited = models.get(review, {effort = nil, temperature = 0.5})
        assert(inherited.effort == "high" and inherited.temperature == 0.5)
        assert(review.temperature == 0.25 and models.current().name == "default")
        local draft = models.use(review, {thinking_budget = 1024.0})
        assert(draft.thinking and draft.thinking_budget == 1024 and draft.effort == nil)
        assert(models.current().thinking_budget == 1024 and review.effort == "high")
        local edit = models.get(draft, {thinking = "default"})
        assert(edit.thinking == nil and edit.thinking_budget == nil and edit.effort == nil)
        assert(edit.max_tokens == 4096 and edit.temperature == 0.25)
        local off = models.use(draft, {thinking = false})
        assert(off.thinking == false and off.thinking_budget == nil)
        assert(models.get("small", {thinking = "default"}).thinking == false)
        local quick = models.use(off, {effort = "lowest"})
        assert(quick.thinking and quick.effort == "minimal")
        assert(models.current().effort == "minimal" and models.get("strong").effort == nil)
    "#,
    );
    let selected = vm.current_model().expect("selection").expect("handle");
    assert_eq!(
        selected
            .invocation()
            .effort
            .as_ref()
            .map(runvil_types::ThinkingEffort::as_str),
        Some("lowest")
    );
}

#[test]
fn get_and_use_return_the_same_structured_refusals_before_selection() {
    reasoning_vm().exec(
        r#"
        local function refused(role, options, reason, name)
            for _, f in ipairs({models.get, models.use}) do
                local ok, err = pcall(f, role, options)
                assert(not ok and type(err) == "table", tostring(err))
                assert(err.kind == "lua" and err.code == "invalid_value", tostring(err))
                assert(err.reason == reason and err.message == tostring(err), tostring(err))
                assert(err.name == name, tostring(err))
                assert(models.current().name == "default")
            end
        end
        refused("strong", {effort = "xhigh"}, "unsupported_setting", "effort")
        refused("strong", {effort = "max"}, "unsupported_setting", "effort")
        refused("fast", {effort = "xhigh"}, "unsupported_setting")
        refused("fast", {effort = "highest"}, "unsupported_setting")
        refused("fast", {thinking = false}, "unsupported_setting")
        refused("default", {effort = "highest"}, "unknown_capability")
        refused("default", {thinking = false}, "unknown_capability")
        refused("small", {effort = "minimal"}, "requirement_conflict")
        refused("small", {thinking = true}, "requirement_conflict")
        refused("strong", {thinking = false, effort = "minimal"}, "conflicting_settings")
        refused("strong", {thinking = "default", effort = "high"}, "conflicting_settings")
        refused("strong", {effort = "high", thinking_budget = 1024}, "conflicting_settings")
        refused("strong", {thinking_budget = 1024, max_tokens = 1024}, "conflicting_settings")
        for _, opts in ipairs({
            {effort = 1}, {effort = ""}, {effort = "high\xff"}, {thinking = "true"},
            {thinking_budget = 0}, {thinking_budget = 1.5}, {thinking_budget = 4294967296},
            {thinking_budget = 1023}, {thinking_budget = 3073}, {max_tokens = 4097},
            {temperature = math.huge}, {typo = 1}
        }) do refused("strong", opts, "invalid_value") end
        refused("default", {max_tokens = 8192}, "invalid_value")
        local ok, err = pcall(models.get, "strong", {effort = 1, thinking = 1, max_tokens = 0})
        assert(not ok and string.find(err.message, "option effort", 1, true))
    "#,
    );
}
