//! Catalog reads are local and handles are immutable.
use super::*;
use crate::test_support::scenario::{chat_answer, only_effect, test_model, test_model_with};
use runvil_context::{Compaction, TokenBudget};
use runvil_prompt::test_support::{PromptSource, one_section};
use runvil_types::{
    ErrorCode, ErrorFact, InferenceRoundOrigin, ModelCatalog, ModelDescriptor, ModelSelection,
    ThinkingSupport, ToolOutput, make_context_overflow_error,
};

#[test]
fn a_recorded_change_before_the_first_step_seeds_the_root_and_its_fallback() {
    let mut run = Scenario::declaring(
        "models: { judge: { fallback: default } }",
        "assert(tasks.receive() == 'early')
         assert(models.current().model_id == 'first')
         return models.infer(models.get('judge'), 'review')",
    )
    .current_model(test_model("original"))
    .into_rig();
    let _ = run.deliver("early".to_owned());
    replace_default(&mut run, test_model("first"));
    let (id, effect) = only_effect(run.step());
    let Effect::Chat { binding, .. } = effect else {
        panic!("expected the judge's chat");
    };
    assert_eq!(binding.id().name(), "first");
    assert_eq!(run.rebind_model(&binding).unwrap(), binding);
    replace_default(&mut run, test_model("live"));
    let rebound = run.rebind_model(&binding).unwrap();
    assert_eq!(rebound.alias(), "judge");
    assert_eq!(rebound.id().name(), "live");
    run.resume(id, chat_answer(&text("reviewed")));
    assert_eq!(run.finished().unwrap(), "reviewed");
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
        models.infer('pause')
        assert(not pcall(models.use, saved))
        assert(models.current().effort == nil)
        assert(models.current().model_id == 'same')
        return models.use(saved, {thinking='default'}).model_id
    ",
    )
    .current_model(test_model("same").with_effort_levels(vec!["high".into()]))
    .into_rig();
    let (effects, _, _) = run.pending();
    let next = test_model("same").with_effort_levels(vec!["low".into()]);
    let selection = ModelSelection {
        selected_model: Some(next.id().clone()),
        ..Default::default()
    };
    run.set_models(ModelCatalog::new([next]).unwrap(), selection)
        .unwrap();
    run.resume(effects[0].id, chat_answer(&text("done")));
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

fn replace_default(run: &mut Run, model: ModelDescriptor) {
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

    let (id, effect) = only_effect(run.step());
    let Effect::Chat {
        binding,
        messages: sent,
        round,
        ..
    } = effect
    else {
        panic!("expected the original chat");
    };
    assert_eq!(round.origin, InferenceRoundOrigin::Chat);
    assert_eq!(binding.render_info(), issued);
    let redirected = test_model("redirected");
    replace_default(&mut run, redirected.clone());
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
    // The issued window reserves generation once. Neither the saved handle
    // nor the redirected deployment uses this smaller summary budget.
    let Compaction::Summarize(plan) = sent.compact(TokenBudget::from_input_limit(Some(1024)))
    else {
        panic!("expected a summarizable conversation");
    };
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
