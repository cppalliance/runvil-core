//! Catalog reads are local and handles are immutable.
use super::*;
use crate::test_support::scenario::{
    StepRig, chat_answer, only_effect, test_model, test_model_with,
};
use runvil_context::{Compaction, TokenBudget};
use runvil_prompt::test_support::{PromptSource, one_section};
use runvil_types::{
    ErrorCode, ErrorFact, InferenceRoundOrigin, ModelCatalog, ModelDescriptor, ModelSelection,
    ThinkingSupport, ToolOutput, make_context_overflow_error,
};

#[track_caller]
pub(super) fn next_issued(run: &mut StepRig) -> IssuedEffect {
    let (effects, _, withdrawn) = run.stepped();
    assert!(
        withdrawn.is_empty(),
        "unexpected withdrawals: {withdrawn:?}"
    );
    let [issued]: [_; 1] = effects.try_into().unwrap();
    issued
}

#[track_caller]
fn assert_invalid_preparation(run: &Run, issued: IssuedEffect) {
    let Err(error) = run.prepare_live(issued) else {
        panic!("only work still awaited by its issuing run can be prepared");
    };
    assert_eq!(error.code, ErrorCode::InvalidValue, "{error}");
}

#[test]
fn matching_ids_and_provenance_do_not_authorize_another_runs_work() {
    let start = || {
        Scenario::one("return models.infer('ask')")
            .bound()
            .into_rig()
    };
    let mut first = start();
    let mut second = start();
    let foreign = next_issued(&mut first);
    let local = next_issued(&mut second);
    let foreign_id = foreign.id();
    assert_eq!(foreign_id, local.id());
    assert_eq!(foreign.provenance(), local.provenance());
    assert_eq!(foreign.effect().record(), local.effect().record());

    assert_invalid_preparation(&second, foreign);
    second.assert_still_waiting();
    let (id, _, work) = second.prepare_live(local).unwrap().into_parts();
    assert!(matches!(work, LiveWork::Chat { .. }));
    first.resume(foreign_id, chat_answer(&text("first")));
    second.resume(id, chat_answer(&text("second")));
    assert_eq!(first.finished().unwrap(), "first");
    assert_eq!(second.finished().unwrap(), "second");
}

#[test]
fn preparing_settled_work_preserves_the_recorded_answer() {
    let mut run = Scenario::one("return models.infer('ask')")
        .bound()
        .into_rig();
    let issued = next_issued(&mut run);
    run.resume(issued.id(), chat_answer(&text("recorded")));
    assert_invalid_preparation(&run, issued);
    assert_eq!(run.finished().unwrap(), "recorded");
}

#[test]
fn preparing_withdrawn_work_leaves_the_drop_and_reissued_chat_outstanding() {
    let mut run = Scenario::one("context:user('ask'); return models.loop()")
        .bound()
        .into_rig();
    let original = next_issued(&mut run);
    let old_id = original.id();
    let _ = run.deliver("redirect".to_owned());
    let (effects, _, withdrawn) = run.stepped();
    assert_eq!(withdrawn, [old_id]);
    let [retry]: [_; 1] = effects.try_into().unwrap();

    assert_invalid_preparation(&run, original);
    run.assert_still_waiting();
    run.resume(old_id, EffectAnswer::Dropped);
    let (id, _, work) = run.prepare_live(retry).unwrap().into_parts();
    let LiveWork::Chat { request, .. } = work else {
        panic!("expected the reissued chat");
    };
    assert!(
        request
            .messages()
            .last()
            .unwrap()
            .content()
            .ends_with("redirect")
    );
    run.resume(id, chat_answer(&text("done")));
    assert_eq!(run.finished().unwrap(), "done");
}

#[test]
fn a_recorded_change_before_the_first_step_seeds_the_root_and_its_fallback() {
    let mut run = Scenario::declaring(
        "models: { judge: { fallback: default } }",
        "assert(tasks.receive() == 'early')
         assert(models.current().model_id == 'first')
         local judge = models.get('judge')
         assert(judge.model_id == 'first')
         return models.infer(judge, 'review')",
    )
    .current_model(test_model("original"))
    .into_rig();
    let _ = run.deliver("early".to_owned());
    replace_default(&mut run, test_model("first"));
    let issued = next_issued(&mut run);
    let Effect::Chat { binding, round, .. } = issued.effect() else {
        panic!("expected the judge's chat");
    };
    assert_eq!(binding.id().name(), "first");
    let models = run.scheduler_for_test().models().unwrap();
    assert_eq!(&models.rebind(binding).unwrap(), binding);
    let identity = (issued.id(), issued.provenance().clone(), *round);
    replace_default(
        &mut run,
        test_model_with("live", 8192, ThinkingSupport::Never),
    );
    let (id, provenance, work) = run.prepare_live(issued).unwrap().into_parts();
    let LiveWork::Chat {
        binding,
        request,
        round,
    } = work
    else {
        panic!("reading a model id must not pin its deployment");
    };
    assert_eq!((id, provenance, round), identity);
    assert_eq!(binding.alias(), "judge");
    assert_eq!(binding.id().name(), "live");
    assert_eq!(request.model(), binding.id());
    assert_eq!(request.messages()[0].content(), "review");
    run.resume(id, chat_answer(&text("reviewed")));
    assert_eq!(run.finished().unwrap(), "reviewed");
}

#[test]
fn a_saved_handle_keeps_its_window_while_lookups_and_dispatch_refresh() {
    let model = |window| test_model_with("same", window, ThinkingSupport::Never);
    let mut run = Scenario::one(
        "local saved = models.current()
         assert(models.infer('pause') == 'recorded')
         assert(saved.context == 8192)
         assert(models.current().context == 4096)
         assert(models.get(saved).context == 4096)
         return models.infer(saved, 'live')",
    )
    .current_model(model(8192))
    .into_rig();
    let pause = next_issued(&mut run);
    replace_default(&mut run, model(4096));
    run.resume(pause.id(), chat_answer(&text("recorded")));

    let issued = next_issued(&mut run);
    let (id, _, work) = run.prepare_live(issued).unwrap().into_parts();
    let LiveWork::Chat { binding, .. } = work else {
        panic!("reading the old window must leave the request eligible");
    };
    assert_eq!(binding.render_info(), model(4096));
    run.resume(id, chat_answer(&text("done")));
    assert_eq!(run.finished().unwrap(), "done");
}

#[test]
fn a_declared_minimum_refuses_the_pending_chat_inside_pcall() {
    let mut run = Scenario::declaring(
        "models: { writer: { fallback: default, min_context: 32768 } }",
        "local writer = models.get('writer')
         local ok, err = pcall(models.infer, writer, 'Write one sentence.')
         assert(not ok and err.code == 'requirements_unmet', tostring(err))
         return err.reason",
    )
    .current_model(test_model("same"))
    .into_rig();
    let issued = next_issued(&mut run);
    replace_default(
        &mut run,
        test_model_with("same", 8192, ThinkingSupport::Switchable),
    );
    let (id, _, work) = run.prepare_live(issued).unwrap().into_parts();
    let LiveWork::Answer(EffectAnswer::Chat(Err(error))) = work else {
        panic!("the writer requires a larger context");
    };
    assert_eq!(error.code, ErrorCode::RequirementsUnmet);
    run.resume(id, EffectAnswer::Chat(Err(error)));
    assert_eq!(run.finished().unwrap(), "model_requirements");
}

#[test]
fn reading_effort_order_allows_render_and_chat_when_the_requested_level_still_exists() {
    let mut run = Scenario::declaring(
        "uses: [tools]",
        "local saved = models.get('default', {effort='high'})
         assert(saved.effort_levels[1] == 'low')
         tools.offer('tools/echo')
         context:user('go')
         local reply = models.loop(saved)
         assert(saved.effort_levels[1] == 'low')
         assert(models.get(saved).effort_levels[1] == 'high')
         return reply",
    )
    .current_model(test_model("same").with_effort_levels(vec!["low".into(), "high".into()]))
    .offer("echo", super::fixtures::echo_tool())
    .into_rig();
    let issued = next_issued(&mut run);
    let live = test_model("same").with_effort_levels(vec!["high".into(), "low".into()]);
    replace_default(&mut run, live.clone());
    let (id, _, work) = run.prepare_live(issued).unwrap().into_parts();
    let LiveWork::Render { model, offered, .. } = work else {
        panic!("expected a live render");
    };
    assert_eq!(model, live);
    run.resume(id, EffectAnswer::Render(offered));

    let chat = next_issued(&mut run);
    let (id, _, work) = run.prepare_live(chat).unwrap().into_parts();
    let LiveWork::Chat { request, .. } = work else {
        panic!("expected the rendered chat");
    };
    assert_eq!(request.options().effort, Some("high".into()));
    run.resume(id, chat_answer(&text("done")));
    assert_eq!(run.finished().unwrap(), "done");
}

#[test]
fn a_missing_catalog_pin_fails_render_outside_pcall() {
    let mut run = Scenario::declaring(
        "uses: [tools]",
        "local pinned = models.available()[1]
         tools.offer('tools/echo')
         context:user('go')
         pcall(models.loop, pinned)
         return 'caught'",
    )
    .current_model(test_model("old"))
    .offer("echo", super::fixtures::echo_tool())
    .into_rig();
    let issued = next_issued(&mut run);
    replace_default(&mut run, test_model("new"));
    let (id, _, work) = run.prepare_live(issued).unwrap().into_parts();
    let LiveWork::Answer(EffectAnswer::RenderFailed(error)) = work else {
        panic!("a pinned model must still exist at render time");
    };
    run.resume(id, EffectAnswer::RenderFailed(error));
    let error = run.finished().unwrap_err();
    assert_eq!(error.facts[&ErrorFact::Reason], "model_absent");
}

#[test]
fn replacement_reaches_call_execute_and_spawned_children() {
    let inspect = "local current = models.current()
        return current.model_id .. ':' .. models.get('judge').model_id .. ':' .. tostring(current.max_tokens)";
    let source = PromptSource::new()
        .front("prompts: [child.md]\nmodels: { judge: { fallback: default } }")
        .section(
            "Main",
            "
            models.use('judge', { max_tokens = 512 })
            models.infer('pause')
            local called = call('../Child')
            local linked = execute('child.md')
            local task = tasks.spawn('../Child')
            local _, ok, spawned = tasks.join_any({task})
            assert(ok)
            return called .. '|' .. linked .. '|' .. spawned
        ",
        )
        .section("Child", inspect)
        .build();
    let mut run = Scenario::new(source)
        .prompt(
            "child.md",
            PromptSource::new()
                .name("child")
                .section("Only", inspect)
                .build(),
        )
        .current_model(test_model("old"))
        .into_rig();
    let (effects, _, _) = run.pending();
    let next = test_model("new");
    let selection = ModelSelection {
        selected_model: Some(next.id().clone()),
        ..Default::default()
    };
    run.set_models(ModelCatalog::new([next]).unwrap(), selection)
        .unwrap();
    run.resume(effects[0].id, chat_answer(&text("done")));
    assert_eq!(
        run.finished().unwrap(),
        "new:new:512|new:new:nil|new:new:512",
        "call and spawn inherit the parent's cap; execute starts on the active default"
    );
}

#[test]
fn an_incompatible_override_can_be_cleared_before_rebinding() {
    let mut run = Scenario::one(
        "
        local saved = models.get('default', {effort='high'})
        local ok, err = pcall(models.infer, saved, 'pause')
        assert(not ok and err.reason == 'unsupported_setting', tostring(err))
        assert(not pcall(models.use, saved))
        assert(models.current().effort == nil)
        assert(models.current().model_id == 'same')
        return models.use(saved, {thinking='default'}).model_id
    ",
    )
    .current_model(test_model("same").with_effort_levels(vec!["high".into()]))
    .into_rig();
    let issued = next_issued(&mut run);
    let next = test_model("same").with_effort_levels(vec!["low".into()]);
    replace_default(&mut run, next);
    let (id, _, work) = run.prepare_live(issued).unwrap().into_parts();
    let LiveWork::Answer(answer) = work else {
        panic!("high effort is unavailable");
    };
    run.resume(id, answer);
    assert_eq!(run.finished().unwrap(), "same");
}

#[test]
fn replacement_preserves_handles_and_rejects_removed_ids() {
    let source = PromptSource::new()
        .front("models: { fast: { fallback: default } }")
        .section(
            "Only",
            r#"
local held=models.available()[1]
local role=models.use("fast",{temperature=0.25})
models.infer("pause")
assert(not pcall(function() models.use(held) end))
assert(models.current().temperature==0.25)
return held.model_id..":"..role.model_id..":"..models.current().model_id..":"..models.available()[1].model_id
"#,
        )
        .build();
    let mut run = Scenario::new(source)
        .current_model(test_model("old"))
        .into_rig();
    let (effects, _, _) = run.pending();
    assert_eq!(effects.len(), 1);
    assert!(matches!(effects[0].effect, Effect::Chat { .. }));
    let new_model = test_model("new");
    let new_selection = ModelSelection {
        selected_model: Some(new_model.id().clone()),
        ..Default::default()
    };
    let catalog = ModelCatalog::new([new_model]).unwrap();
    run.set_models(catalog.clone(), new_selection.clone())
        .unwrap();
    let invalid = ModelSelection {
        selected_model: Some(test_model("missing").id().clone()),
        ..Default::default()
    };
    assert_eq!(
        run.set_models(catalog.clone(), invalid).unwrap_err().code,
        ErrorCode::RequirementsUnmet
    );
    run.resume(effects[0].id, chat_answer(&text("ok")));
    let Step::Done { result, .. } = run.step() else {
        panic!()
    };
    assert_eq!(result.unwrap(), "old:old:new:new");
    assert_eq!(
        run.set_models(catalog, new_selection).unwrap_err().code,
        ErrorCode::InvalidValue
    );
}

#[test]
fn replacement_with_empty_selection_unbinds_default_without_hiding_catalog() {
    let source = PromptSource::new().prose(
        "Only",
        r#"
```lua
tools.call('tools/echo', { value = 'x' })
assert(sys.model == "old")
models.infer("pause")
assert(sys.model == nil)
assert(not pcall(function() models.current() end))
assert(not pcall(function() models.infer("implicit") end))
local listed = models.available()[1]
assert(listed.model_id == "new")
return models.infer(listed, "explicit")
```"#,
    );
    let mut run = Scenario::new(source.front("uses: [tools]").build())
        .current_model(test_model("old"))
        .tool(super::fixtures::echo_tool())
        .into_rig();
    let (effects, _, _) = run.pending();
    assert_eq!(effects.len(), 1);
    run.resume(
        effects[0].id,
        EffectAnswer::ToolCall(Ok(ToolOutput::trusted("x"))),
    );
    let (effects, _, _) = run.pending();
    assert_eq!(effects.len(), 1);
    run.set_models(
        ModelCatalog::new([test_model("new")]).unwrap(),
        ModelSelection::default(),
    )
    .unwrap();
    run.resume(effects[0].id, chat_answer(&text("ok")));
    let (effects, _, _) = run.pending();
    assert_eq!(effects.len(), 1);
    assert!(
        matches!(&effects[0].effect, Effect::Chat { binding, .. } if binding.id().name() == "new")
    );
    run.resume(effects[0].id, chat_answer(&text("from-new")));
    assert_eq!(run.finished().unwrap(), "from-new");
}

#[test]
fn empty_offline_inference_ends_outside_pcall() {
    let mut run = Scenario::new(one_section(
        "pcall(function() models.infer('ask') end); return 'caught'",
    ))
    .into_run();
    run.set_inference_refusal(Some(runvil_types::Error::unavailable()));
    let Step::Done { result, .. } = run.step() else {
        panic!()
    };
    assert_eq!(
        result.unwrap_err().code,
        runvil_types::Error::unavailable().code
    );
}

#[test]
fn installed_sys_changes_without_rewriting_prose() {
    let source = PromptSource::new().prose(
        "Only",
        "
        ```lua
        tools.call('tools/echo', { value = 'x' })
        ```

        {{sys.model}}

        ```lua
        local rendered = prose
        models.infer('pause')
        return rendered .. ':' .. sys.model
        ```",
    );
    let mut run = Scenario::new(source.front("uses: [tools]").build())
        .current_model(test_model("old"))
        .tool(super::fixtures::echo_tool())
        .into_rig();
    let (effects, _, _) = run.pending();
    run.resume(
        effects[0].id,
        EffectAnswer::ToolCall(Ok(ToolOutput::trusted("x"))),
    );
    let (effects, _, _) = run.pending();
    let replacement = test_model("new");
    let replacement_selection = ModelSelection {
        selected_model: Some(replacement.id().clone()),
        ..Default::default()
    };
    run.set_models(
        ModelCatalog::new([replacement]).unwrap(),
        replacement_selection,
    )
    .unwrap();
    run.resume(effects[0].id, chat_answer(&text("ok")));
    assert_eq!(run.finished().unwrap(), "old:new");
}

pub(super) fn replace_default(run: &mut Run, model: ModelDescriptor) {
    let selection = ModelSelection {
        selected_model: Some(model.id().clone()),
        ..Default::default()
    };
    run.set_models(ModelCatalog::new([model]).unwrap(), selection)
        .unwrap();
}

#[test]
fn redirected_overflow_compacts_with_the_issued_limit_and_rebinds_each_request() {
    let mut run = Scenario::one(
        "local saved = models.get('default', {max_tokens=1024})
         models.infer('pause')
         context:user(string.rep('x', 1350))
         context:assistant(string.rep('y', 1350))
         context:user('q2')
         context:assistant('a2')
         context:user('q3')
         return models.loop(saved)",
    )
    .current_model(test_model("original"))
    .into_rig();
    let (pause, _) = only_effect(run.step());
    let issued = test_model_with("issued", 2048, ThinkingSupport::Never);
    replace_default(&mut run, issued.clone());
    run.resume(pause, chat_answer(&text("ready")));

    let chat = next_issued(&mut run);
    let Effect::Chat {
        binding,
        messages: sent,
        round,
        ..
    } = chat.effect()
    else {
        panic!("expected the original chat");
    };
    assert_eq!(round.origin, InferenceRoundOrigin::Chat);
    assert_eq!(binding.render_info(), issued);
    // The issued window reserves generation once, even after redirection.
    let Compaction::Summarize(plan) = sent.compact(TokenBudget::from_input_limit(Some(1024)))
    else {
        panic!("expected a summarizable conversation");
    };
    let redirected = test_model("redirected");
    replace_default(&mut run, redirected.clone());
    let (id, _, work) = run.prepare_live(chat).unwrap().into_parts();
    let LiveWork::Chat { binding, .. } = work else {
        panic!("expected to reach the provider");
    };
    assert_eq!(binding.render_info(), redirected);
    let overflow = make_context_overflow_error(None, None, "provider overflow");
    run.resume(id, EffectAnswer::Chat(Err(overflow)));
    assert_eq!(run.turns_for_test(), 1, "only the pause was served");

    let (summary, effect) = only_effect(run.step());
    let Effect::Chat {
        binding,
        messages,
        round,
        ..
    } = effect
    else {
        panic!("expected summary inference");
    };
    assert_eq!(round.origin, InferenceRoundOrigin::Infer);
    assert_eq!(binding.render_info(), redirected);
    assert_eq!(binding.invocation().max_tokens, NonZeroU32::new(1024));
    assert_eq!(messages[0].content(), plan.prompt());
    assert!(plan.prompt().ends_with("- Open items"));

    let current = test_model("current");
    replace_default(&mut run, current.clone());
    run.resume(summary, chat_answer(&text("condensed")));
    let (retry, effect) = only_effect(run.step());
    let Effect::Chat {
        binding,
        messages,
        round,
        ..
    } = effect
    else {
        panic!("expected the compacted retry");
    };
    assert_eq!(round.origin, InferenceRoundOrigin::Chat);
    assert_eq!(binding.render_info(), current);
    assert_eq!(binding.invocation().max_tokens, NonZeroU32::new(1024));
    assert_eq!(
        messages[0].content(),
        "Summary of the earlier conversation: condensed\n\nq2"
    );
    assert_eq!(messages.last().unwrap().content(), "q3");
    run.resume(retry, chat_answer(&text("done")));
    assert_eq!(run.finished().unwrap(), "done");
    assert_eq!(run.turns_for_test(), 3);
}

#[test]
fn compaction_retry_rechecks_changed_limits_under_the_same_id() {
    let source = one_section(
        "context:user(string.rep('x', 100000))
        context:assistant('a1')
        context:user('q2')
        context:assistant('a2')
        context:user('q3')
        return models.loop()",
    );
    let model = |window| test_model_with("same", window, ThinkingSupport::Never);
    let mut run = Scenario::new(source).current_model(model(4096)).into_rig();
    let (effects, _, _) = run.pending();
    let Effect::Chat {
        binding, messages, ..
    } = &effects[0].effect
    else {
        panic!()
    };
    replace_default(&mut run, model(8));
    assert_eq!(binding.context(), NonZeroU32::new(4096));
    assert!(
        messages[0]
            .content()
            .starts_with("Summarize this conversation:")
    );
    run.resume(effects[0].id, chat_answer(&text("summary")));
    let error = run.finished().unwrap_err();
    assert_eq!(error.code, ErrorCode::ContextExhausted);
    assert_eq!(error.facts[&ErrorFact::Reason], "precheck");
}
