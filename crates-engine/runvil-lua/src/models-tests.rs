//! Tests for the `models` namespace: `use`, `get`, and the section's current model.

use runvil_types::{ModelBinding, ModelId, ModelInvocation, ModelSet, Temperature};

use crate::test_vm::{BuiltVm, TestVm};

/// The role-name list every label rejection ends with.
const ROLE_LIST: &str = "expected default, strong, small, fast or creative";

/// A bound role for the shared set, under `label`, on the model `model`.
fn bound_role(label: &str, model: &str) -> ModelBinding {
    ModelBinding::new(
        label,
        "A general model for tests",
        ModelId::gateway(model).expect("a static model id is valid"),
        ModelInvocation::new(),
        std::num::NonZeroU32::new(8192).expect("8192 is non-zero"),
    )
}

/// A fresh VM with the `models` table installed over a shared set holding
/// the `default` and `strong` roles.
#[track_caller]
fn models_vm() -> BuiltVm {
    let mut models = ModelSet::default();
    models.push(bound_role("default", "m1"));
    models.push(bound_role("strong", "m2"));
    TestVm::new().models(models).build()
}

/// The label of the section's current model, if it has one.
#[track_caller]
fn current_label(vm: &BuiltVm) -> Option<String> {
    vm.current_model()
        .expect("the current model is readable")
        .map(|binding| binding.alias().to_owned())
}

#[test]
fn the_models_namespace_and_handles_expose_documented_fields_and_no_methods() {
    let mut models = ModelSet::default();
    models.push(
        bound_role("default", "m1")
            .with_invocation(ModelInvocation::new().with_thinking(Some(true)))
            .with_max_output(std::num::NonZeroU32::new(4096).expect("4096 is non-zero"))
            .with_provider("acme"),
    );
    let vm = TestVm::new().models(models).build();
    vm.assert_values(&[
        ("type(models.use)", r#""function""#),
        ("type(models.get)", r#""function""#),
        ("models.stop", "nil"),
        ("models.infer", "nil"),
        ("models.get('default').name", r#""default""#),
        (
            "local h = models.get('default'); \
             return h.label .. '|' .. h.model_id .. '|' .. h.description .. '|' .. h.context \
             .. '|' .. h.max_output .. '|' .. tostring(h.thinking) .. '|' .. h.provider",
            r#""default|m1|A general model for tests|8192|4096|true|acme""#,
        ),
    ]);
    for method in ["infer", "loop", "stop"] {
        let error = vm.eval_err(&format!("return models.get('default').{method}"));
        assert!(
            error.to_string().contains(method),
            "a handle has no `{method}`: {error}"
        );
    }
}

#[test]
fn models_use_unseals_view_options() {
    let mut models = ModelSet::default();
    models.push(bound_role("default", "m1"));
    models.push(bound_role("strong", "m2"));
    let args = serde_json::json!({
        "opts": { "temperature": 0.5, "max_tokens": 64 },
        "bad": { "temperature": 3.0 },
    });
    let vm = TestVm::new().models(models).args(&args).build();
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
    let use_bad_role = format!("models.use label \"reviewer\" is not a model role: {ROLE_LIST}");
    let get_bad_role = format!("models.get label \"reviewer\" is not a model role: {ROLE_LIST}");
    vm.assert_raises(&[
        ("models.use('reviewer')", &use_bad_role),
        ("models.get('reviewer')", &get_bad_role),
        (
            "models.use('fast')",
            "the caller supplied no model for the fast role",
        ),
        (
            "models.use(5)",
            "models.use takes a model role name or a model handle, got number",
        ),
        (
            "models.use(messages)",
            "models.use takes a model role name or a model handle, got userdata",
        ),
    ]);
    assert_eq!(
        current_label(&vm).as_deref(),
        Some("default"),
        "a rejected call must not select"
    );

    let empty = TestVm::new().build();
    let ghost_role = format!("models.get label \"ghost\" is not a model role: {ROLE_LIST}");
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
        ("models.get('ghost')", &ghost_role),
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
            "models.use option \"top_p\" is unknown: expected temperature or max_tokens",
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
        invocation.temperature.map(Temperature::get),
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
        error.code == runvil_engine_types::error::ErrorCode::Internal
            && error.message == "internal invariant violated: model selection lock was poisoned",
        "the lock failure is Engine misuse, neither an authoring nor a model failure: {error:?}"
    );
}

#[test]
fn a_poisoned_selection_raises_the_internal_failure_inside_lua() {
    let mut models = ModelSet::default();
    models.push(bound_role("default", "m1"));
    let vm = TestVm::new().models(models).shims().build();
    let poisoner = std::sync::Arc::clone(&vm.selection);
    let _ = std::thread::spawn(move || {
        let _guard = poisoner.lock().expect("unpoisoned");
        panic!("poison the model selection");
    })
    .join();

    let kinds: (String, String) = vm.eval(
        "local _, current = pcall(models.current)\n\
         local _, chosen = pcall(models.use, 'default')\n\
         return tostring(current.kind), tostring(chosen.kind)",
    );
    assert_eq!(kinds, ("internal".to_owned(), "internal".to_owned()));
}

#[test]
fn models_available_filters_by_kind_exposes_metadata_and_produces_selectable_handles() {
    use runvil_engine_types::models::{ModelCatalog, ModelId, ModelInfo, ModelKind, ThinkingMode};
    use std::num::NonZeroU32;

    let chat_info = ModelInfo::new(
        ModelId::new("anthropic", "claude-sonnet-4-6").expect("id"),
        "Claude Sonnet 4.6",
        NonZeroU32::new(200_000),
        Some(ThinkingMode::Switchable),
    )
    .with_kind(Some(ModelKind::Chat))
    .with_provider("anthropic")
    .with_images(true);

    let tts_info = ModelInfo::new(
        ModelId::new("elevenlabs", "eleven-v3").expect("id"),
        "Eleven v3",
        None,
        Some(ThinkingMode::Never),
    )
    .with_kind(Some(ModelKind::Speech))
    .with_provider("elevenlabs")
    .with_voices(vec!["aria".to_owned(), "river".to_owned()]);

    let catalog = ModelCatalog::new([chat_info, tts_info]).expect("catalog");
    let vm = TestVm::new().catalog(catalog).build();

    vm.assert_values(&[
        ("return #models.available()", "2"),
        ("return #models.available('chat')", "1"),
        ("return #models.available('speech')", "1"),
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
