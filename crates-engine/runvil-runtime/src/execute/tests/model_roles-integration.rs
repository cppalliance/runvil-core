//! Lua-driven selections over role bindings and deployment controls.

use std::collections::BTreeMap;

use runvil_prompt::test_support::PromptSource;
use runvil_types::{
    ErrorCode, ErrorFact, ModelCatalog, ModelControlSupport, ModelControls, ModelRoleMember,
    ModelSelection, RoleAssignment, ThinkingActivation, ThinkingEffort, ThinkingSupport,
};

use super::*;
use crate::test_support::scenario::{Scenario, role, test_model, test_model_with};
use crate::test_support::scripted_chat::{ScriptedChat, text};

const MARK_AND_CALL: &str = "store.write('started.txt', 'lua-ran')\nreturn models.infer('go')";

fn refused_before_lua(scenario: Scenario, details: &[&str]) {
    let chat = ScriptedChat::new(vec![]);
    let trace = scenario.chat(&chat).run();
    let error = trace.error();
    assert_eq!(error.code, ErrorCode::RequirementsUnmet, "{error}");
    assert!(error.at.is_some(), "{error}");
    for detail in details {
        assert!(error.message.contains(detail), "missing {detail}: {error}");
    }
    assert!(trace.read("started.txt").is_err());
    assert!(trace.effects().is_empty());
    assert!(trace.events().is_empty());
    assert!(chat.requests().is_empty());
}

#[test]
fn only_declared_roles_impose_tool_support_even_through_fallback() {
    let model = test_model("plain").with_controls(ModelControls {
        tools: ModelControlSupport::Unsupported,
        ..ModelControls::default()
    });
    for (front, role) in [
        ("models: { default: {} }", "default"),
        (
            "models: { writer: { requires: [no-tools], fallback: default }, judge: { fallback: writer } }",
            "judge",
        ),
    ] {
        let source = PromptSource::new()
            .front(front)
            .section("Start", MARK_AND_CALL)
            .build();
        refused_before_lua(
            Scenario::new(source).current_model(model.clone()),
            &[
                &format!("role '{role}'"),
                "prompt:5",
                "test/plain",
                "tools unavailable",
            ],
        );
    }
    let chat = ScriptedChat::new(vec![text("plain")]);
    let trace = Scenario::one(MARK_AND_CALL)
        .current_model(model)
        .chat(&chat)
        .run();
    assert_eq!(trace.read("started.txt").unwrap(), "lua-ran");
    assert_eq!(trace.text(), "plain");
}

#[test]
fn linked_roles_require_tools_and_images_together_at_both_sites() {
    let parent = PromptSource::new()
        .front("prompts: [pictures.md]\nmodels: { reviewer: {} }")
        .section("Start", MARK_AND_CALL)
        .build();
    let child = PromptSource::new()
        .name("pictures")
        .front("models: { reviewer: { requires: [vision, no-tools] } }")
        .section("Not taken", "return 'unused'")
        .build();
    let mut model = test_model("reviewer");
    model.input.image = Some(true);
    model.controls.tools = ModelControlSupport::Supported;
    let scenario = |model| {
        Scenario::new(&parent)
            .prompt("pictures.md", &child)
            .role_model(role("reviewer"), model)
            .current_model(test_model("plain"))
    };
    let chat = ScriptedChat::new(vec![text("allowed")]);
    assert_eq!(scenario(model.clone()).chat(&chat).run().text(), "allowed");
    model.controls.tools_with_image_input = Some(false);
    refused_before_lua(
        scenario(model.clone()),
        &[
            "prompt:6",
            "pictures.md:5",
            "test/reviewer",
            "call tools while reading images",
        ],
    );
    model.input.image = Some(false);
    refused_before_lua(scenario(model), &["pictures.md:5", "cannot read images"]);
}

#[test]
fn image_output_refusal_precedes_image_input_despite_inspection_order() {
    let mut model = test_model("artist");
    model.input.image = Some(false);
    model.output.image = Some(false);
    let trace = Scenario::declaring(
        "models: { artist: { requires: [vision, images, no-text] } }",
        MARK_AND_CALL,
    )
    .role_model(role("artist"), model)
    .run();
    let error = trace.error();
    assert_eq!(error.code, ErrorCode::RequirementsUnmet);
    assert!(error.message.contains("cannot produce images"), "{error}");
    assert!(!error.message.contains("cannot read images"), "{error}");
}

#[test]
fn an_artist_requires_output_and_an_image_model_cannot_answer_chat() {
    let header = "models: { artist: { requires: [images, no-text] } }";
    let mut model = test_model("artist");
    model.input.image = Some(true);
    model.output.image = Some(false);
    let startup = PromptSource::new()
        .front(header)
        .section("Start", MARK_AND_CALL)
        .build();
    refused_before_lua(
        Scenario::new(startup).role_model(role("artist"), model.clone()),
        &["role 'artist'", "test/artist", "cannot produce images"],
    );
    model.output.image = Some(true);
    model.output.text = Some(false);
    model.controls.tools = ModelControlSupport::Unsupported;
    let source = PromptSource::new()
        .front(header)
        .section(
            "Start",
            r"
        local h = models.get('artist')
        local ok, err = pcall(models.infer, h, 'go')
        assert(not ok)
        return err.reason
    ",
        )
        .build();
    for (kind, reason) in [
        (runvil_types::ModelWorkload::Chat, "unsupported_setting"),
        (runvil_types::ModelWorkload::Image, "unsupported_workload"),
    ] {
        let mut artist = model.clone();
        artist.kind = Some(kind);
        let trace = Scenario::new(&source)
            .role_model(role("artist"), artist)
            .run();
        assert_eq!(trace.text(), reason);
        assert!(trace.effects().is_empty());
    }
    let source = PromptSource::new()
        .front("models: { default: { requires: [no-tools] } }")
        .section("Start", MARK_AND_CALL)
        .build();
    refused_before_lua(
        Scenario::new(source).current_model(model),
        &["test/artist", "cannot produce text"],
    );
}

#[test]
fn redirection_refuses_the_requested_model_without_selecting_the_replacement() {
    for name in ["gemini-2.5-pro", "gemini-2.5-flash"] {
        let model = ModelDescriptor::new(ModelId::new("gemini", name).unwrap(), "", None, None)
            .with_deprecation(runvil_types::ModelDeprecation {
                status: "rerouted".into(),
                date: None,
                replacement: Some("other".into()),
            });
        let source = PromptSource::new()
            .front("models: { default: { requires: [no-text] } }")
            .section("Start", MARK_AND_CALL)
            .build();
        refused_before_lua(
            Scenario::new(source).current_model(model),
            &[&format!("gemini/{name}"), "rerouted", "other"],
        );
    }
}

#[test]
fn only_switchable_thinking_can_be_overridden_to_meet_tool_requirements() {
    let model = |mode| {
        test_model_with("review", 8192, mode).with_controls(ModelControls {
            tools: ModelControlSupport::WithoutThinking,
            default_thinking: Some(true),
            ..ModelControls::default()
        })
    };
    for (front, mode) in [
        (
            "models: { default: { thinking: true } }",
            ThinkingSupport::Switchable,
        ),
        ("models: { default: {} }", ThinkingSupport::Always),
    ] {
        let source = PromptSource::new()
            .front(front)
            .section("Start", MARK_AND_CALL)
            .build();
        refused_before_lua(
            Scenario::new(source).current_model(model(mode)),
            &["test/review", "thinking to false"],
        );
    }
    let source = PromptSource::new()
        .front("models: { default: {} }")
        .section(
            "Start",
            r"
        tools.offer(tools.adhoc({name='check', description='Check'}, function() end))
        context:user('go')
        local ok, err = pcall(models.loop)
        assert(not ok and err.reason == 'conflicting_settings')
        return models.loop(models.get('default', {thinking=false}))
    ",
        )
        .build();
    let chat = ScriptedChat::new(vec![text("off")]);
    let trace = Scenario::new(source)
        .current_model(model(ThinkingSupport::Switchable))
        .chat(&chat)
        .run();
    assert_eq!(trace.text(), "off");
    assert_eq!(chat.call_count(), 1);
    assert_eq!(
        chat.requests()[0].options.thinking,
        Some(runvil_types::ThinkingRequest::Disabled)
    );
}

#[test]
fn a_possible_thinking_override_never_hides_invalid_caller_settings() {
    let source = PromptSource::new()
        .front("models: { default: {} }")
        .section("Start", MARK_AND_CALL)
        .build();
    let mut info = test_model("review");
    info.controls.tools = ModelControlSupport::WithoutThinking;
    info.effort_levels = vec!["low".into()];
    let member = ModelRoleMember {
        id: info.id.clone(),
        options: ModelBindingOptions::new().with_effort("bad"),
    };
    let selection = ModelSelection {
        roles: BTreeMap::from([(ModelRole::default_role(), RoleAssignment::Scalar(member))]),
        ..ModelSelection::default()
    };
    let scenario = Scenario::new(source)
        .params(move |params| params.with_models(ModelCatalog::new([info]).unwrap(), selection));
    refused_before_lua(scenario, &["test/review", "effort bad unavailable"]);
}

#[test]
fn models_use_selects_a_role_by_label() {
    let models = role_bindings(vec![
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
    run_model_chunk(&vm, &models, r#"models.use("strong")"#).expect("a role label selects");
    let model = resolve_section_model(&vm).expect("the resolution reads the selection");
    let model = model.expect("a selection resolves");
    assert_eq!(model.alias(), "strong");
    assert_eq!(model.invocation().thinking, Some(true));
    vm.teardown(&null_emitter(), "Section");
}

#[test]
fn a_section_with_no_models_has_no_current_model() {
    let models = ModelBindings::default();
    let vm =
        section_vm_with_models(&models, &null_emitter(), "Section").expect("the section VM builds");
    let model = resolve_section_model(&vm).expect("the VM reports the selection");
    assert!(model.is_none());
    vm.teardown(&null_emitter(), "Section");
}

#[test]
fn models_use_rejects_an_undeclared_role_listing_valid_roles() {
    let source = PromptSource::new()
        .front("models: { writer: { fallback: default } }")
        .section("Only", r#"models.use("reviewer")"#)
        .build();
    let trace = Scenario::new(source).current_model(test_model("m")).run();
    let rendered = trace.error().to_string();
    assert!(
        rendered.contains(
            "unknown model role `reviewer` (valid roles for this prompt: default, writer)"
        ),
        "the error must name the unknown label and valid roles: {rendered}"
    );
}

#[test]
fn models_use_with_no_model_for_the_role_says_the_caller_supplied_none() {
    let models = ModelBindings::default();
    let vm =
        section_vm_with_models(&models, &null_emitter(), "Section").expect("the section VM builds");
    let error = run_model_chunk(&vm, &models, r#"models.use("default")"#)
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
        .front("models: { strong: { thinking: true, fallback: default } }")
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
        .front("models: { strong: { thinking: true, fallback: default } }")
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
    let source = PromptSource::new()
        .front("models: { strong: { fallback: default } }")
        .section(
            "Review",
            r#"
        local review = models.get("strong", {thinking = true})
        tools.offer(tools.adhoc({name = "check", description = "Check"}, function() return "ok" end))
        context:user("Review")
        local ok, err = pcall(models.loop, review)
        assert(not ok and err.code == "invalid_value", tostring(err))
        return err.reason
    "#,
        )
        .build();
    let model = test_model("review").with_controls(ModelControls {
        tools: ModelControlSupport::WithoutThinking,
        ..ModelControls::default()
    });
    let chat = ScriptedChat::new(vec![]);
    let trace = Scenario::new(source).current_model(model).chat(&chat).run();
    assert_eq!(trace.text(), "conflicting_settings");
    assert!(chat.requests().is_empty());
}

#[test]
fn dynamic_role_lookup_succeeds_for_declared_name_and_lists_valid_roles_on_typo() {
    let source = PromptSource::new()
        .front(
            "args: { type: object, properties: { reviewer: { type: string } }, required: [reviewer] }\n\
             models: { writer: {}, judge: {} }",
        )
        .section(
            "Only",
            "local h = models.get(args.reviewer)\nreturn h.name .. ':' .. h.model_id",
        )
        .build();

    let ok = Scenario::new(&source)
        .args(r#"{"reviewer":"judge"}"#)
        .role_model(role("writer"), test_model("writer-model"))
        .role_model(role("judge"), test_model("judge-model"))
        .run();
    assert_eq!(ok.text(), "judge:judge-model");

    let typo = Scenario::new(&source)
        .args(r#"{"reviewer":"judeg"}"#)
        .role_model(role("writer"), test_model("writer-model"))
        .role_model(role("judge"), test_model("judge-model"))
        .run();
    let err = typo.error();
    assert_eq!(err.code, ErrorCode::InvalidValue);
    assert!(err.message.contains("unknown model role `judeg`"), "{err}");
    assert!(
        err.message
            .contains("valid roles for this prompt: default, judge, writer"),
        "{err}"
    );
}

#[test]
fn declared_fallback_substitutes_only_when_unbound_and_never_bypasses_invalid_assignment() {
    let source = PromptSource::new()
        .front("models: { writer: {}, judge: { min_context: 65536, fallback: writer } }")
        .section(
            "Only",
            "local j = models.get('judge')\nreturn j.name .. ':' .. j.model_id .. ':' .. models.infer(j, 'review')",
        )
        .build();

    // Unbound `judge` falls back to `writer` when `writer` satisfies 65536.
    let chat = ScriptedChat::new(vec![text("approved")]);
    let ok = Scenario::new(&source)
        .role_model(
            role("writer"),
            test_model_with("writer-64k", 65_536, ThinkingSupport::Switchable),
        )
        .chat(&chat)
        .run();
    assert_eq!(ok.text(), "judge:writer-64k:approved");
    assert_eq!(chat.requested_models(), ["writer-64k"]);

    // Unbound `judge` fails startup when `writer` is too small for `judge`'s min_context.
    let too_small_fallback = Scenario::new(&source)
        .role_model(
            role("writer"),
            test_model_with("writer-32k", 32_768, ThinkingSupport::Switchable),
        )
        .run();
    let err = too_small_fallback.error();
    assert_eq!(err.code, ErrorCode::RequirementsUnmet, "{err}");
    assert_eq!(err.facts[&ErrorFact::Reason], "model_requirements");
    assert!(
        err.message.contains(
            "role 'judge': requires a context of at least 65536 tokens; the model filling it provides 32768"
        ),
        "{err}"
    );
    assert!(too_small_fallback.events().is_empty());

    // Explicit `judge` assignment that is too small fails startup even when `writer` is valid.
    let invalid_explicit_window = Scenario::new(&source)
        .role_model(
            role("writer"),
            test_model_with("writer-128k", 131_072, ThinkingSupport::Switchable),
        )
        .role_model(
            role("judge"),
            test_model_with("judge-32k", 32_768, ThinkingSupport::Switchable),
        )
        .run();
    let err = invalid_explicit_window.error();
    assert_eq!(err.code, ErrorCode::RequirementsUnmet, "{err}");
    assert_eq!(err.facts[&ErrorFact::Reason], "model_requirements");
    assert!(
        err.message.contains(
            "role 'judge': requires a context of at least 65536 tokens; the model filling it provides 32768"
        ),
        "{err}"
    );
    assert!(invalid_explicit_window.events().is_empty());

    // Explicit `judge` assignment naming a missing catalog model fails startup even when `writer` is valid.
    let writer_info = test_model_with("writer-128k", 131_072, ThinkingSupport::Switchable);
    let catalog = ModelCatalog::new([writer_info.clone()]).expect("valid catalog");
    let selection = ModelSelection {
        selected_model: None,
        roles: BTreeMap::from([
            (
                role("writer"),
                RoleAssignment::Scalar(ModelRoleMember {
                    id: writer_info.id().clone(),
                    options: runvil_types::ModelBindingOptions::new(),
                }),
            ),
            (
                role("judge"),
                RoleAssignment::Scalar(ModelRoleMember {
                    id: test_id("missing-judge"),
                    options: runvil_types::ModelBindingOptions::new(),
                }),
            ),
        ]),
    };
    let invalid_explicit_id = Scenario::new(&source)
        .params(move |params| params.with_models(catalog, selection))
        .run();
    let err = invalid_explicit_id.error();
    assert_eq!(err.code, ErrorCode::RequirementsUnmet, "{err}");
    assert!(invalid_explicit_id.events().is_empty());
}

#[test]
fn linked_child_resolves_parent_declared_role_in_graph_and_fails_when_run_alone() {
    let parent = PromptSource::new()
        .name("parent")
        .front("prompts: [child.md]\nmodels: { judge: {} }")
        .section("Main", "return execute('child.md')")
        .build();
    let child = PromptSource::new()
        .name("child")
        .section("Only", "return models.get('judge').model_id")
        .build();

    let in_graph = Scenario::new(parent)
        .prompt("child.md", &child)
        .role_model(role("judge"), test_model("judge-model"))
        .run();
    assert_eq!(in_graph.text(), "judge-model");

    let standalone = Scenario::new(child)
        .role_model(role("judge"), test_model("judge-model"))
        .run();
    let err = standalone.error();
    assert_eq!(err.code, ErrorCode::InvalidValue, "{err}");
    assert!(
        err.message
            .contains("unknown model role `judge` (valid roles for this prompt: default)"),
        "{err}"
    );
}

#[test]
fn failed_models_use_leaves_current_selection_intact() {
    let source = PromptSource::new()
        .front("models: { writer: {} }")
        .section(
            "Only",
            r#"
            models.use("writer")
            assert(models.current().name == "writer")
            local ok_unknown, err_unknown = pcall(models.use, "ghost")
            assert(not ok_unknown and tostring(err_unknown):find("unknown model role `ghost`", 1, true))
            assert(models.current().name == "writer" and models.current().model_id == "writer-model")
            local ok_setting, err_setting = pcall(models.use, "default", { thinking = true })
            assert(not ok_setting and err_setting.reason == "unsupported_setting")
            assert(models.current().name == "writer" and models.current().model_id == "writer-model")
            return models.current().name .. ":" .. models.infer("still writer")
            "#,
        )
        .build();

    let chat = ScriptedChat::new(vec![text("ok")]);
    let trace = Scenario::new(source)
        .current_model(test_model_with(
            "base-model",
            32_768,
            ThinkingSupport::Never,
        ))
        .role_model(role("writer"), test_model("writer-model"))
        .chat(&chat)
        .run();
    assert_eq!(trace.text(), "writer:ok");
    assert_eq!(chat.requested_models(), ["writer-model"]);
}

#[test]
fn declared_default_requires_launch_binding_while_omitted_default_fails_at_runtime() {
    let declared_default = PromptSource::new()
        .front("models: { default: {} }")
        .section("Only", "return 'should not start'")
        .build();
    let refused = Scenario::new(declared_default).run();
    let err = refused.error();
    assert_eq!(err.code, ErrorCode::RequirementsUnmet, "{err}");
    assert_eq!(err.facts[&ErrorFact::Reason], "model_requirements");
    assert!(
        err.message.contains("role 'default': no model assigned"),
        "{err}"
    );
    assert!(refused.events().is_empty());
    assert!(refused.effects().is_empty());

    // Omitting `default: {}` lets a tools-only / Lua-only run launch with zero roles bound.
    let zero_role_ok = Scenario::one("return 'tools only'").run();
    assert_eq!(zero_role_ok.text(), "tools only");

    // Calling `models.get("default")` with zero roles bound fails at runtime with ModelRequired.
    let get_default = Scenario::one("return models.get('default').model_id").run();
    assert_eq!(get_default.error().code, ErrorCode::ModelRequired);

    // Calling implicit `models.infer(...)` with zero roles bound fails at runtime with ModelRequired.
    let implicit_infer = Scenario::one("return models.infer('hello')").run();
    assert_eq!(implicit_infer.error().code, ErrorCode::ModelRequired);
}

#[test]
fn three_layer_caller_options_apply_reset_update_across_set_models_and_validate_at_launch() {
    use std::sync::Arc;

    use crate::execute::{Run, RunParams, Step};
    use crate::test_support::scenario::{TEST_SEED, chat_answer};
    use runvil_prompt::Prompt;
    use runvil_types::{ModelBindingOptions, SamplingTemperature, Timestamp};

    let reviewer_info = test_model_with("reviewer", 65_536, ThinkingSupport::Switchable)
        .with_effort_levels(vec!["low".into(), "high".into()])
        .with_controls(ModelControls {
            temperature: ModelControlSupport::Supported,
            ..ModelControls::default()
        });
    let catalog = ModelCatalog::new([reviewer_info.clone()]).expect("valid catalog");
    let writer_role = role("writer");

    // 1. Pre-flight rejects unsupported caller `effort` before section 1 executes.
    let preflight_src = PromptSource::new()
        .front("models: { writer: {} }")
        .section("Only", "error('must never execute')")
        .build();
    let preflight_prompt = Arc::new(
        Prompt::parse(&|_: &str| Ok(preflight_src.clone()), "preflight.md").expect("valid prompt"),
    );
    let bad_selection = ModelSelection {
        selected_model: None,
        roles: BTreeMap::from([(
            writer_role.clone(),
            RoleAssignment::Scalar(ModelRoleMember {
                id: reviewer_info.id().clone(),
                options: ModelBindingOptions::new().with_effort("xhigh"),
            }),
        )]),
    };
    let mut bad_run = Run::new(
        preflight_prompt,
        "{}",
        RunParams::new(TEST_SEED, Timestamp::UNIX_EPOCH)
            .with_models(catalog.clone(), bad_selection),
    );
    match bad_run.step() {
        Step::Done {
            result: Err(err), ..
        } => {
            assert_eq!(err.code, ErrorCode::RequirementsUnmet, "{err}");
            assert!(err.message.contains("role 'writer'"), "{err}");
            assert!(err.message.contains("effort xhigh unavailable"), "{err}");
        }
        other => panic!("expected pre-flight RequirementsUnmet, got {other:?}"),
    }

    // 2. Three-layer execution: caller `{ effort = "high", max_tokens = 8192 }` is visible on
    //    `models.get("writer")`, Lua overrides `{ effort = "low", temperature = 0.25 }`,
    //    `{ thinking = "default" }` restores caller `effort = "high"` while keeping `temperature`,
    //    and `Run::set_models` updates `role_options` for subsequent `models.get` calls.
    let multi_src = PromptSource::new()
        .front("models: { writer: {} }")
        .section(
            "First",
            r#"
            local base = models.get("writer")
            assert(base.effort == "high")
            assert(base.max_tokens == 8192)
            assert(base.temperature == nil)

            local outline = models.get(base, { effort = "low", temperature = 0.25 })
            assert(outline.effort == "low")
            assert(outline.max_tokens == 8192)
            assert(outline.temperature == 0.25)

            local restored = models.get(outline, { thinking = "default" })
            assert(restored.effort == "high")
            assert(restored.max_tokens == 8192)
            assert(restored.temperature == 0.25)

            var.first = models.infer(restored, "draft")
            "#,
        )
        .section(
            "Second",
            r#"
            local updated = models.get("writer")
            assert(updated.effort == "low")
            assert(updated.max_tokens == 4096)
            return var.first .. ":" .. updated.effort .. ":" .. tostring(updated.max_tokens)
            "#,
        )
        .build();
    let multi_prompt = Arc::new(
        Prompt::parse(&|_: &str| Ok(multi_src.clone()), "multi.md").expect("valid prompt"),
    );
    let initial_selection = ModelSelection {
        selected_model: None,
        roles: BTreeMap::from([(
            writer_role.clone(),
            RoleAssignment::Scalar(ModelRoleMember {
                id: reviewer_info.id().clone(),
                options: ModelBindingOptions::new()
                    .with_effort("high")
                    .with_max_tokens(std::num::NonZeroU32::new(8192)),
            }),
        )]),
    };
    let mut run = Run::new(
        multi_prompt,
        "{}",
        RunParams::new(TEST_SEED, Timestamp::UNIX_EPOCH)
            .with_models(catalog.clone(), initial_selection),
    );
    let Step::Pending { effects, .. } = run.step() else {
        panic!("expected First chat effect");
    };
    assert_eq!(effects.len(), 1);
    let first_id = effects[0].id;
    let crate::execute::Effect::Chat { binding, .. } = &effects[0].effect else {
        panic!("expected Chat effect");
    };
    // Lua `invocation` has only `temperature = 0.25` (no reasoning keys after reset),
    // while `effective_options` combines caller `effort = "high", max_tokens = 8192` + `0.25`.
    assert_eq!(binding.invocation().effort, None);
    assert_eq!(
        binding.invocation().temperature,
        Some(SamplingTemperature::new(0.25).expect("valid"))
    );
    let eff = binding.effective_options(false).expect("effective options");
    assert_eq!(eff.effort, Some(ThinkingEffort::from("high")));
    assert_eq!(eff.max_tokens, std::num::NonZeroU32::new(8192));

    // Swap `writer`'s `role_options` via `set_models` before Section 2 runs!
    let next_selection = ModelSelection {
        selected_model: None,
        roles: BTreeMap::from([(
            writer_role.clone(),
            RoleAssignment::Scalar(ModelRoleMember {
                id: reviewer_info.id().clone(),
                options: ModelBindingOptions::new()
                    .with_effort("low")
                    .with_max_tokens(std::num::NonZeroU32::new(4096)),
            }),
        )]),
    };
    run.set_models(catalog, next_selection)
        .expect("set_models accepts updated role_options");
    run.resume(first_id, chat_answer(&text("drafted")));
    match run.step() {
        Step::Done {
            result: Ok(output), ..
        } => assert_eq!(output, "drafted:low:4096"),
        other => panic!("expected run completion, got {other:?}"),
    }
}
