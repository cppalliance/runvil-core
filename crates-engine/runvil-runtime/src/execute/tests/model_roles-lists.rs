//! Ordered role lookups through the production scheduler.

use super::test_id;
use crate::execute::{Effect, EffectAnswer, LiveWork, Step};
use crate::test_support::scenario::{Scenario, chat_answer, role, test_model, test_model_with};
use crate::test_support::scripted_chat::{ScriptedChat, text};
use runvil_prompt::test_support::PromptSource;
use runvil_types::{
    ErrorCode, ErrorFact, ModelBinding, ModelBindingOptions, ModelCatalog, ModelRoleMember,
    ModelSelection, ModelTarget, RoleAssignment, ThinkingEffort, ThinkingSupport,
};

fn member(id: &str, effort: &str) -> ModelRoleMember {
    ModelRoleMember {
        id: test_id(id),
        options: ModelBindingOptions::new().with_effort(effort),
    }
}

fn panel(members: Vec<ModelRoleMember>) -> ModelSelection {
    let mut selection = ModelSelection::default();
    selection
        .roles
        .insert(role("clerks"), RoleAssignment::List(members));
    selection
}

fn catalog(ids: &[&str]) -> ModelCatalog {
    ModelCatalog::new(
        ids.iter()
            .map(|id| test_model(id).with_effort_levels(vec!["low".into(), "high".into()])),
    )
    .unwrap()
}

fn scenario(source: String, selection: ModelSelection) -> Scenario {
    Scenario::new(source).params(move |params| params.with_models(catalog(&["a", "b"]), selection))
}

#[test]
fn a_replacement_before_the_first_step_preserves_the_missing_first_member_refusal() {
    let source = PromptSource::new()
        .front("models: { clerks: { multiple: true } }")
        .section("Only", "return models.get('clerks').model_id")
        .build();
    let missing = panel(vec![member("missing", "low"), member("b", "high")]);
    let mut run = scenario(source, missing).into_run();
    let saved = ModelBinding::catalog(test_model("b"));
    let refusal = run.scheduler_for_test().models().unwrap_err();
    assert_eq!(refusal.facts[&ErrorFact::Reason], "model_absent");
    assert_eq!(refusal.facts[&ErrorFact::Name], "test/missing");
    assert!(refusal.message.contains("clerks[1]"), "{refusal}");
    let at = refusal.at.as_ref().unwrap();
    assert_eq!((at.file.as_str(), at.start_line.get()), ("prompt", 5));

    let _ = run.deliver("early".to_owned());
    run.set_models(catalog(&["b"]), panel(vec![member("b", "high")]))
        .unwrap();
    let models = run.scheduler_for_test().models().unwrap();
    assert_eq!(models.rebind(&saved).unwrap().id(), saved.id());
    let Step::Done {
        result,
        events,
        unread,
    } = run.step()
    else {
        panic!("startup must fail before Lua runs")
    };
    assert_eq!(result.unwrap_err(), refusal);
    assert!(events.is_empty());
    assert_eq!(unread, ["early"]);
}

#[test]
fn rejected_members_and_counts_leave_the_list_and_selection_intact() {
    let header = "models: { clerks: { multiple: true, min: 2, requires: [vision] } }";
    let source = PromptSource::new()
        .front(header)
        .section(
            "Only",
            r#"
            models.use(models.get_all("clerks")[2])
            for i = 1, 3 do
                models.infer("pause")
                assert(models.current().effort == "high" and models.current().model_id == "a")
                local clerks = models.get_all("clerks")
                assert(#clerks == 2 and clerks[1].effort == "low" and clerks[2].model_id == "a")
            end
            return models.current().model_id
        "#,
        )
        .build();
    let mut bad = catalog(&["b"]).models()[0].clone();
    bad.input.image = Some(false);
    let models = ModelCatalog::new([catalog(&["a"]).models()[0].clone(), bad]).unwrap();
    let selection = panel(vec![member("a", "low"), member("b", "high")]);
    let startup = PromptSource::new()
        .front(header)
        .section(
            "Only",
            r"
        store.write('started.txt', 'lua-ran')
        return models.infer(models.get_all('clerks')[2], 'go')
    ",
        )
        .build();
    let trace = Scenario::new(startup)
        .params({
            let models = models.clone();
            let selection = selection.clone();
            move |p| p.with_models(models, selection)
        })
        .run();
    assert!(trace.read("started.txt").is_err());
    assert!(trace.effects().is_empty());
    let mut run = scenario(source, panel(vec![member("a", "low"), member("a", "high")])).into_rig();
    for (invalid, detail) in [
        (
            panel(vec![member("missing", "low"), member("b", "high")]),
            "clerks[1]",
        ),
        (panel(vec![member("a", "low")]), "at least 2 members, got 1"),
    ] {
        let (effects, _, _) = run.pending();
        let failure = run.set_models(models.clone(), invalid).unwrap_err();
        assert!(failure.message.contains(detail), "{failure}");
        run.resume(effects[0].id, chat_answer(&text("ok")));
    }
    let (effects, _, _) = run.pending();
    let failure = run.set_models(models, selection).unwrap_err();
    for error in [trace.error(), &failure] {
        assert_eq!(error.code, ErrorCode::RequirementsUnmet);
        assert!(error.at.is_some());
        for detail in ["clerks[2]", "test/b", "cannot read images", "prompt:5"] {
            assert!(error.message.contains(detail), "{error}");
        }
    }
    run.resume(effects[0].id, chat_answer(&text("ok")));
    assert_eq!(run.finished().unwrap(), "a");
}

#[test]
fn scalar_replacement_waits_for_use_and_saved_members_keep_their_requirements() {
    let source = PromptSource::new()
        .front("models: { writer: {}, clerks: { multiple: true } }")
        .section("Only", r#"
            local saved = models.get("clerks")
            local writer = models.use("writer")
            models.infer(saved, "pause")
            assert(saved.model_id == 'a' and saved.effort == 'high')
            local ok, err = pcall(models.current)
            assert(not ok and err.reason == 'model_requirements', tostring(err))
            local fresh = models.use("clerks")
            for _, h in ipairs({writer, saved}) do
                for _, f in ipairs({models.use, models.get, function(x) models.infer(x, 'stop') end}) do
                    local ok, err = pcall(f, h)
                    assert(not ok and err.reason == 'model_requirements', tostring(err))
                    assert(models.current().model_id == fresh.model_id)
                end
            end
            return models.current().model_id
        "#).build();
    let choices = |clerk| {
        let mut selection = panel(vec![member(clerk, "high")]);
        selection
            .roles
            .insert(role("writer"), RoleAssignment::Scalar(member("a", "low")));
        selection
    };
    let mut run = scenario(source, choices("a")).into_rig();
    let (effects, _, _) = run.pending();
    let mut bad = catalog(&["a"]).models()[0].clone();
    bad.controls.tools = runvil_types::ModelControlSupport::Unsupported;
    let models = ModelCatalog::new([bad, catalog(&["b"]).models()[0].clone()]).unwrap();
    run.set_models(models, choices("b")).unwrap();
    run.resume(effects[0].id, chat_answer(&text("ok")));
    assert_eq!(run.finished().unwrap(), "b");
}

#[test]
fn optional_and_large_lists_are_local_fresh_arrays() {
    let source = PromptSource::new()
        .front("models: { clerks: { multiple: true, min: 0 } }")
        .section(
            "Only",
            r#"
            local all = models.get_all
            local list = all("clerks")
            assert(#all("default") == 0 and #models.available() == 2)
            assert(not pcall(models.current))
            for _, call in ipairs({
                function() all() end, function() all(nil) end,
                function() all("clerks", nil) end, function() all("clerks", {}) end,
                function() all({}) end, function() all(1) end,
                function() all(models.available()[1]) end, function() all("\255") end,
                function() all("ghost") end, function() all("clerks[2]") end
            }) do
                local ok, err = pcall(call)
                assert(not ok and err.code == "invalid_value", tostring(err))
            end
            if #list == 0 then
                local ok, err = pcall(models.get, "clerks")
                assert(not ok and err.code == "model_required")
            else
                assert(list[100].name == "clerks[100]" and list[0] == nil)
            end
            list[1] = "changed"
            return tostring(#all("clerks"))
        "#,
        )
        .build();
    for (selection, count) in [
        (ModelSelection::default(), "0"),
        (panel(vec![]), "0"),
        (panel(vec![member("a", "low"); 100]), "100"),
    ] {
        let trace = scenario(source.clone(), selection).run();
        assert_eq!(trace.text(), count);
        assert!(trace.effects().is_empty());
    }
}

#[test]
fn duplicate_deployments_keep_member_settings_across_effects() {
    let source = PromptSource::new()
        .front("uses: [tools]\nmodels: { clerks: { multiple: true, thinking: true } }")
        .section("Main", r#"
            local clerks = models.get_all("clerks")
            assert(#clerks == 2 and clerks[1].effort == "low" and clerks[2].effort == "high")
            local chosen = models.use(clerks[2])
            tools.call("tools/echo", {value="x"})
            for _, f in ipairs({models.get, models.use}) do
                local ok, e = pcall(f, "clerks")
                assert(not ok and e.code == "invalid_value" and e.message:find("clerks") and e.message:find("2") and e.message:find("models.get_all"))
            end
            for _, call in ipairs({
                function() models.get(clerks) end, function() models.use(clerks) end,
                function() models.infer(clerks, "x") end, function() models.loop(clerks) end,
                function() tasks.fanout(clerks, "Worker", {"x"}) end
            }) do
                local ok, e = pcall(call)
                assert(not ok and tostring(e):find("clerks[1]", 1, true), tostring(e))
            end
            assert(not pcall(models.use, chosen, {thinking=false}))
            assert(models.current().name == "clerks[2]" and sys.model == "a")
            local derived = models.get(clerks[1], {effort="high"})
            assert(models.get(derived, {thinking="default"}).effort == "low")
            local direct = models.infer(derived, "first")
            context:user("second")
            local reply = models.loop(clerks[1])
            local grades = {}
            for i, clerk in ipairs(models.get_all("clerks")) do
                grades[i] = tasks.fanout(clerk, "Worker", {"third"})
            end
            return direct .. reply .. grades[1][1].text .. grades[2][1].text
        "#)
        .section("### Worker", "return models.current().name .. models.infer(item)").build();
    let chat = ScriptedChat::new(vec![text("1"), text("2"), text("3"), text("4")]);
    let trace = scenario(source, panel(vec![member("a", "low"), member("a", "high")]))
        .offer("echo", super::super::fixtures::echo_tool())
        .chat(&chat)
        .run();
    assert_eq!(trace.text(), "12clerks[1]3clerks[2]4");
    assert_eq!(
        chat.requests()
            .iter()
            .map(|call| call.options.effort.clone())
            .collect::<Vec<_>>(),
        ["high", "low", "low", "high"].map(|level| Some(ThinkingEffort::from(level)))
    );
}

#[test]
fn declaration_not_accessor_determines_pinning_and_replacement_is_atomic() {
    let source = PromptSource::new()
        .front("models: { clerks: { multiple: true }, writer: {}, judge: { fallback: writer } }")
        .section("Only", r#"
            local saved = models.get("clerks", {max_tokens=42})
            local scalar = models.get_all("judge")[1]
            assert(models.use("clerks").name == "clerks[1]")
            models.infer("pause")
            assert(models.current().effort == "high" and models.get("clerks").model_id == "a")
            models.infer("switch")
            local fresh = models.get_all("clerks")[1]
            local pinned = models.get(saved)
            assert(fresh.model_id == "b" and fresh.effort == "low")
            assert(pinned.name == "clerks[1]" and pinned.model_id == "a" and pinned.effort == "high" and pinned.max_tokens == 42)
            assert(models.get(scalar).model_id == "b" and models.get(scalar).effort == "low")
            return models.infer(saved, "saved")
        "#).build();
    let selection = |name, effort| {
        let mut selection = panel(vec![member(name, effort)]);
        selection
            .roles
            .insert(role("writer"), RoleAssignment::Scalar(member(name, effort)));
        selection
    };
    let mut run = scenario(source, selection("a", "high")).into_rig();
    let (effects, _, _) = run.pending();
    let missing = run
        .set_models(catalog(&["b"]), ModelSelection::default())
        .unwrap_err();
    assert!(
        missing.message.contains("omitted") && missing.at.is_some(),
        "{missing}"
    );
    let absent = run
        .set_models(catalog(&["b"]), selection("b", "low"))
        .unwrap_err();
    assert_eq!(absent.facts[&ErrorFact::Reason], "model_absent");
    run.resume(effects[0].id, chat_answer(&text("ok")));
    let (effects, _, _) = run.pending();
    run.set_models(catalog(&["b", "a"]), selection("b", "low"))
        .unwrap();
    run.resume(effects[0].id, chat_answer(&text("ok")));
    let (effects, _, _) = run.pending();
    assert!(
        matches!(&effects[0].effect, Effect::Chat{binding,..} if binding.alias()=="clerks[1]" && binding.id().name()=="a")
    );
    run.resume(effects[0].id, chat_answer(&text("pinned")));
    assert_eq!(run.finished().unwrap(), "pinned");
}

#[test]
fn resets_resolve_the_target_before_checking_conflicts_and_only_use_installs() {
    let source = PromptSource::new()
        .front("models: { clerks: { multiple: true } }")
        .section("Only", r#"
            local chosen = models.use("clerks", {effort = "low", max_tokens = 512})
            local conflict = {thinking = "default", effort = "high"}
            for _, f in ipairs({models.get, models.use}) do
                local ok, err = pcall(f, 5, {max_tokens = 0})
                assert(not ok and err.message:find("role name or a model handle", 1, true), tostring(err))
                ok, err = pcall(f, "ghost", {max_tokens = 0})
                assert(not ok and err.message:find("option max_tokens", 1, true), tostring(err))
                ok, err = pcall(f, "ghost", conflict)
                assert(not ok and err.message:find("unknown model role", 1, true), tostring(err))
                for _, target in ipairs({"clerks", chosen}) do
                    for _, opts in ipairs({conflict, {thinking = "default", thinking_budget = 1024}}) do
                        ok, err = pcall(f, target, opts)
                        assert(not ok and err.code == "invalid_value" and err.reason == "conflicting_settings", tostring(err))
                        assert(err.message:find("test/b", 1, true), tostring(err))
                    end
                end
            end
            local restored = models.get(chosen, {thinking = "default"})
            assert(restored.effort == "high" and restored.max_tokens == 512)
            assert(models.current().effort == "low" and models.current().max_tokens == 512)
            models.use(chosen, {thinking = "default", max_tokens = 256})
            assert(models.current().effort == "high" and models.current().max_tokens == 256)
            return chosen.effort
        "#).build();
    let trace = scenario(source, panel(vec![member("b", "high")])).run();
    assert_eq!(trace.text(), "low");
    assert!(trace.effects().is_empty());
}

#[test]
fn last_active_pin_keeps_its_original_index_after_reordering_and_shrinking() {
    let source = PromptSource::new()
        .front("models: { clerks: { multiple: true }, writer: {} }")
        .section("Main", r#"
            models.use("writer")
            local result = call("Review")
            return models.current().model_id .. ":" .. result
        "#)
        .section("### Review", r#"
            local saved = models.use(models.get_all("clerks")[2])
            models.infer("reorder")
            local fresh = models.get_all("clerks")
            assert(fresh[1].model_id == "b" and fresh[1].effort == "low" and fresh[2].model_id == "a")
            assert(models.current().effort == "high")
            models.infer("shrink")
            assert(models.get("clerks").model_id == "a")
            assert(models.current().name == "clerks[2]" and models.current().effort == "high")
            return models.infer(models.get(saved), "saved")
        "#)
        .build();
    let choices = |writer, clerks| {
        let mut selection = panel(clerks);
        selection.roles.insert(
            role("writer"),
            RoleAssignment::Scalar(member(writer, "low")),
        );
        selection
    };
    let mut run = scenario(
        source,
        choices("a", vec![member("a", "low"), member("b", "high")]),
    )
    .into_rig();
    for members in [
        vec![member("b", "low"), member("a", "low")],
        vec![member("a", "low")],
    ] {
        let [issued]: [_; 1] = run.pending().0.try_into().unwrap();
        let Effect::Chat { binding, .. } = issued.effect() else {
            panic!("expected the pinned member's chat");
        };
        let pinned = binding.clone();
        run.set_models(catalog(&["a", "b"]), choices("b", members))
            .unwrap();
        let (id, _, work) = run.prepare_live(issued).unwrap().into_parts();
        let LiveWork::Chat { binding, .. } = work else {
            panic!("expected the pinned member to remain dispatchable");
        };
        assert_eq!(binding, pinned);
        run.resume(id, chat_answer(&text("ok")));
    }
    let (effects, _, _) = run.pending();
    let Effect::Chat { binding: saved, .. } = effects[0].effect() else {
        panic!("expected the saved member's chat");
    };
    assert!(matches!(saved.target(), ModelTarget::RoleMember { index, .. } if index.get() == 2));
    assert_eq!(saved.id().name(), "b");
    assert_eq!(
        saved.binding_options().effort,
        Some(ThinkingEffort::from("high"))
    );
    let error = run
        .set_models(catalog(&["a"]), choices("a", vec![member("a", "low")]))
        .unwrap_err();
    assert_eq!(error.facts[&ErrorFact::Reason], "model_absent");
    assert!(error.message.contains("clerks[2]"), "{error}");
    assert_eq!(error.facts[&ErrorFact::Name], "test/b");
    let site = error.at.unwrap();
    assert_eq!((site.file.as_str(), site.start_line.get()), ("prompt", 5));
    run.resume(effects[0].id(), chat_answer(&text("ok")));
    assert_eq!(run.finished().unwrap(), "b:ok");
}

#[test]
fn a_removed_saved_member_fails_before_another_dispatch() {
    let source = PromptSource::new()
        .front("models: { clerks: { multiple: true } }")
        .section(
            "Only",
            r#"
            local saved = models.get_all("clerks")[2]
            local ok, err = pcall(models.infer, saved, "pause")
            assert(not ok and err.reason == "model_absent", tostring(err))
            assert(models.get("clerks").model_id == "b")
            ok, err = pcall(models.infer, saved, "must not dispatch")
            assert(not ok and err.code == "requirements_unmet", tostring(err))
            return err.reason
        "#,
        )
        .build();
    let mut run = scenario(source, panel(vec![member("b", "low"), member("a", "high")])).into_rig();
    let [issued]: [_; 1] = run.pending().0.try_into().unwrap();
    run.set_models(catalog(&["b"]), panel(vec![member("b", "low")]))
        .unwrap();
    let (id, _, work) = run.prepare_live(issued).unwrap().into_parts();
    let LiveWork::Answer(answer) = work else {
        panic!("the removed member must be refused before dispatch");
    };
    let EffectAnswer::Chat(Err(error)) = &answer else {
        panic!("expected a chat refusal");
    };
    assert_eq!(error.facts[&ErrorFact::Reason], "model_absent");
    assert!(error.message.contains("clerks[2]"), "{error}");
    assert_eq!(error.facts[&ErrorFact::Name], "test/a");
    let site = error.at.as_ref().unwrap();
    assert_eq!((site.file.as_str(), site.start_line.get()), ("prompt", 5));
    run.resume(id, answer);
    assert_eq!(run.finished().unwrap(), "model_absent");
}

#[test]
fn invalid_second_member_fails_before_lua() {
    let source = PromptSource::new()
        .front("models: { clerks: { multiple: true, min_context: 65536, thinking: true } }")
        .section("Only", "error('unexpected')")
        .build();
    let trace = scenario(
        source.clone(),
        panel(vec![member("a", "low"), member("b", "bad")]),
    )
    .run();
    assert!(
        trace.error().at.is_some() && trace.error().message.contains("clerks[2].effort"),
        "{}",
        trace.error()
    );
    assert!(trace.effects().is_empty());
    let mut second = member("b", "low");
    second.options = ModelBindingOptions::new();
    let models = ModelCatalog::new([
        catalog(&["a"]).models()[0].clone(),
        test_model_with("b", 4096, ThinkingSupport::Never),
    ])
    .unwrap();
    let trace = Scenario::new(source)
        .params(move |p| p.with_models(models, panel(vec![member("a", "low"), second])))
        .run();
    let error = trace.error();
    assert_eq!(error.code, ErrorCode::RequirementsUnmet);
    assert!(
        error.at.is_some() && error.message.matches("clerks[2]").count() == 2,
        "{error}"
    );
    assert!(trace.effects().is_empty());
}
