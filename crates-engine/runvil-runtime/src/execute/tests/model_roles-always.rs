//! The `default` role as the baseline a section starts on.

use runvil_types::{InferenceOptions, ThinkingRequest};

use super::*;

#[test]
fn a_section_starts_on_the_default_role_without_use() {
    let models = shared_models(vec![bound_role(
        "default",
        "A tiny model",
        "small",
        8_192,
        Some(false),
    )]);
    let vm =
        section_vm_with_models(&models, &null_emitter(), "Section").expect("the section VM builds");
    let model = resolve_section_model(&vm).expect("the resolution reads the shared set");
    assert_eq!(model.as_ref().map(ModelBinding::alias), Some("default"));
    assert_eq!(model.as_ref().map(|m| m.id().name()), Some("small"));
    let opts = model
        .as_ref()
        .map(|m| InferenceOptions::from(m.invocation()));
    let expected = InferenceOptions {
        thinking: Some(ThinkingRequest::Disabled),
        ..InferenceOptions::default()
    };
    assert_eq!(opts, Some(expected));
    vm.teardown(&null_emitter(), "Section");
}

#[test]
fn models_get_returns_an_inspectable_handle_without_selecting() {
    let models = shared_models(vec![
        bound_role("default", "A tiny model", "small", 8_192, Some(false)),
        bound_role(
            "strong",
            "A careful analysis model",
            "analyst",
            131_072,
            None,
        ),
    ]);
    let vm =
        section_vm_with_models(&models, &null_emitter(), "Section").expect("the section VM builds");
    vm.run_chunk(
        &chunk(
            r#"local model = models.get("default")
               assert(model.label == "default")
               assert(model.name == "default")
               assert(model.model_id == "small")
               assert(model.description == "A tiny model")
               assert(model.context == 8192)
               assert(model.thinking == false)
               models.get("strong")"#,
        ),
        &null_emitter(),
        "Section",
    )
    .expect("the handle exposes the role label and its fields");
    let current = resolve_section_model(&vm)
        .expect("the resolution reads the shared set")
        .expect("the section has a current model");
    assert_eq!(
        current.alias(),
        "default",
        "models.get inspects a role without selecting it"
    );
    vm.teardown(&null_emitter(), "Section");
}
