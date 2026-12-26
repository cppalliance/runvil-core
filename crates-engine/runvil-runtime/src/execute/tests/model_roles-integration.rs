//! Lua-driven selections over role bindings and deployment controls.

use runvil_prompt::test_support::PromptSource;
use runvil_types::{
    ErrorCode, ModelControlSupport, ModelControls, ThinkingActivation, ThinkingEffort,
};

use super::*;
use crate::test_support::scenario::{Scenario, sections_prompt, test_model};
use crate::test_support::scripted_chat::{ScriptedChat, text};

#[test]
fn models_use_selects_a_role_by_label() {
    let models = shared_models(vec![
        bound_role("default", "A tiny model", "small", 8_192, None),
        bound_role(
            "strong",
            "A careful analysis model",
            "analyst",
            131_072,
            Some(true),
        ),
    ]);
    let vm =
        section_vm_with_models(&models, &null_emitter(), "Section").expect("the section VM builds");
    vm.run_chunk(
        &chunk(r#"models.use("strong")"#),
        &null_emitter(),
        "Section",
    )
    .expect("a role label selects");
    let model = resolve_section_model(&vm).expect("the resolution reads the selection");
    let model = model.expect("a selection resolves");
    assert_eq!(model.alias(), "strong");
    assert_eq!(model.invocation().thinking, Some(true));
    vm.teardown(&null_emitter(), "Section");
}

#[test]
fn a_section_with_no_models_has_no_current_model() {
    let models = shared_models(Vec::new());
    let vm =
        section_vm_with_models(&models, &null_emitter(), "Section").expect("the section VM builds");
    let model = resolve_section_model(&vm).expect("the resolution reads the shared set");
    assert!(model.is_none());
    vm.teardown(&null_emitter(), "Section");
}

#[test]
fn models_use_rejects_a_label_outside_the_five_roles() {
    let models = shared_models(vec![bound_role(
        "default",
        "A tiny model",
        "small",
        8_192,
        None,
    )]);
    let vm =
        section_vm_with_models(&models, &null_emitter(), "Section").expect("the section VM builds");
    let error = vm
        .run_chunk(
            &chunk(r#"models.use("reviewer")"#),
            &null_emitter(),
            "Section",
        )
        .expect_err("a label outside the five roles must fail");
    let rendered = error.to_string();
    assert!(
        rendered.contains(
            "models.use label \"reviewer\" is not a model role: expected default, strong, small, fast or creative"
        ),
        "the error must name the label and the five roles: {rendered}"
    );
    vm.teardown(&null_emitter(), "Section");
}

#[test]
fn models_use_with_no_model_for_the_role_says_the_caller_supplied_none() {
    let models = shared_models(Vec::new());
    let vm =
        section_vm_with_models(&models, &null_emitter(), "Section").expect("the section VM builds");
    let error = vm
        .run_chunk(
            &chunk(r#"models.use("default")"#),
            &null_emitter(),
            "Section",
        )
        .expect_err("a role with no model must fail");
    let rendered = error.to_string();
    assert!(
        rendered.contains("the caller supplied no model"),
        "the error must say the caller supplied no model: {rendered}"
    );
    vm.teardown(&null_emitter(), "Section");
}

#[test]
fn a_role_that_requires_thinking_must_have_a_usable_on_mode_at_startup() {
    let source = PromptSource::new()
        .front("models: { strong: { thinking: true } }")
        .section("Review", "return 'unexpected'")
        .build();
    let model = test_model("review").with_controls(ModelControls {
        thinking_on: ThinkingActivation::DefaultEffort,
        ..ModelControls::default()
    });
    let trace = Scenario::new(source).current_model(model).run();
    assert_eq!(trace.error().code, ErrorCode::RequirementsUnmet);
    assert!(
        trace
            .error()
            .message
            .contains("role 'strong': requires 'thinking: true'")
    );
    assert!(
        trace
            .error()
            .message
            .contains("known active default effort")
    );
    assert!(trace.events().is_empty());
}

#[test]
fn tasks_inherit_the_configured_handle_and_cannot_override_its_role_requirement() {
    let source = PromptSource::new()
        .front("models: { strong: { thinking: true } }")
        .section(
            "Main",
            r#"
            local review = models.get("strong", {effort = "highest", max_tokens = 1024})
            local results = tasks.fanout(review, "Review", {"a", "b"})
            assert(models.current().name == "default" and models.current().effort == nil)
            return table.concat(results, ",")
        "#,
        )
        .section(
            "### Review",
            r#"
            local h = models.current()
            assert(h.name == "strong" and h.max_tokens == 1024 and h.thinking)
            local reply = models.infer(item)
            local reset = models.use(h, {thinking = "default"})
            assert(reset.thinking and reset.effort == nil)
            local ok, err = pcall(models.use, reset, {thinking = false})
            assert(not ok and err.reason == "requirement_conflict")
            assert(models.current().thinking)
            return h.effort .. ":" .. reply
        "#,
        )
        .build();
    let model = test_model("review").with_effort_levels(vec!["low".into(), "high".into()]);
    let chat = ScriptedChat::new(vec![text("ok"), text("ok")]);
    let trace = Scenario::new(source).current_model(model).chat(&chat).run();
    assert_eq!(trace.text(), "high:ok,high:ok");
    for call in chat.requests() {
        assert_eq!(call.requested.effort, Some(ThinkingEffort::Highest));
        assert_eq!(
            call.options.effort,
            Some(ThinkingEffort::Exact("high".into()))
        );
        assert_eq!(call.options.max_tokens, NonZeroU32::new(1024));
    }
}

#[test]
fn a_tool_conflict_surfaces_through_pcall_before_the_first_model_round() {
    let source = sections_prompt(&[(
        "Review",
        r#"
        local review = models.get("strong", {thinking = true})
        tools.offer(tools.adhoc({name = "check", description = "Check"}, function() return "ok" end))
        messages:user("Review")
        local ok, err = pcall(models.loop, review)
        assert(not ok and err.code == "invalid_value", tostring(err))
        return err.reason
    "#,
    )]);
    let model = test_model("review").with_controls(ModelControls {
        tools: ModelControlSupport::WithoutThinking,
        ..ModelControls::default()
    });
    let chat = ScriptedChat::new(vec![]);
    let trace = Scenario::new(source).current_model(model).chat(&chat).run();
    assert_eq!(trace.text(), "conflicting_settings");
    assert!(chat.requests().is_empty());
}
