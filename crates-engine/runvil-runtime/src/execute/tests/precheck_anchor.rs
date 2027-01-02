//! Context checks at issuance and live preparation. Scripted runs exercise
//! issuance; a StepRig can replay a reply or prepare the pending request.

use runvil_prompt::test_support::{one_section, prompt};
use runvil_types::{
    ContextWindowLayout, ErrorFact, InferenceMetrics, InferenceRoundOrigin, ModelBinding,
    ModelBindingOptions, ModelCatalog, ModelControlSupport, ModelControls, ModelDescriptor,
    ModelId, ModelRole, ModelSelection, ModelTarget, ThinkingEffort, ThinkingRequest,
    ThinkingSupport, TokenUsage,
};

use super::model_decisions::{next_issued, replace_default};
use super::models_loop::{loop_models, loop_scenario};
use super::*;
use crate::execute::scheduler::chat::LIVE_PRECHECKS;
use crate::test_support::scenario::{StepRig, chat_answer, only_effect};

#[path = "precheck_anchor-resend.rs"]
mod resend;

/// A text reply with the usage a provider would report for the round.
fn reply_with_usage(
    content: &str,
    prompt: u32,
    completion: u32,
    reasoning: Option<u32>,
) -> ScriptedReply {
    ScriptedReply::Text {
        model: MOCK_MODEL.to_owned(),
        content: content.to_owned(),
        finish_reason: None,
        reasoning: None,
        metrics: Some(Box::new(
            InferenceMetrics::new().with_usage(Some(
                TokenUsage::new(prompt, completion, prompt + completion)
                    .with_reasoning_tokens(reasoning),
            )),
        )),
    }
}

/// Runs `lua` as the one section of a loop run over `models` against
/// `replies`, and returns what it returned, beside the scripted model that served
/// its rounds.
#[track_caller]
fn run_over(
    models: ModelBindings,
    lua: &str,
    replies: Vec<ScriptedReply>,
) -> (String, ScriptedChat) {
    run_over_front("", models, lua, replies)
}

#[track_caller]
fn run_over_front(
    front: &str,
    models: ModelBindings,
    lua: &str,
    replies: Vec<ScriptedReply>,
) -> (String, ScriptedChat) {
    let scripted = ScriptedChat::new(replies);
    let trace = loop_scenario(prompt(front, &[("Only", lua)]))
        .models(models)
        .chat(&scripted)
        .run();
    (trace.text().to_owned(), scripted)
}

/// Runs `lua` as the section of a loop prompt on the 4096-token window and
/// returns what it returned, beside the scripted model that served its rounds.
#[track_caller]
fn run_rounds(lua: &str, replies: Vec<ScriptedReply>) -> (String, ScriptedChat) {
    run_over(loop_models(), lua, replies)
}

/// The section: a first round over `first` characters of user text, then a
/// second user message of `second` characters, and the second round's
/// outcome as `sent` or the exhaustion `kind:reason`.
fn two_rounds(first: usize, second: usize) -> String {
    format!(
        "context:user(string.rep('x', {first}))\n\
         models.loop()\n\
         context:user(string.rep('y', {second}))\n\
         local ok, err = pcall(models.loop)\n\
         if ok then return 'sent' end\n\
         return err.kind .. ':' .. err.reason"
    )
}

#[test]
fn an_anchored_count_refuses_a_second_round_the_estimate_would_pass() {
    // The first message is tiny, but the provider counted 3500 tokens for
    // the round and its reply (the system template and tool schemas weigh
    // in). The 100 tokens of new text bring the count to 3604, and the
    // 512-token reserve (an eighth of the window) tips it over 4096. The
    // plain estimate of the second request is about 113 tokens.
    let (out, scripted) = run_rounds(
        &two_rounds(5, 400),
        vec![reply_with_usage("ok", 3400, 100, None)],
    );
    assert_eq!(out, "context_exhausted:precheck");
    assert_eq!(
        scripted.call_count(),
        1,
        "the second request never leaves; only the first round ran"
    );
}

#[test]
fn a_replayed_tool_call_keeps_its_dispatch_server_but_only_matching_usage_applies() {
    let issued = deployment(Some(4096), ModelControls::default());
    let mut other = issued.clone();
    other.id = ModelId::new("other", issued.id().name()).unwrap();
    for dispatch in [other, issued.clone()] {
        let mut run = Scenario::declaring(
            "uses: [tools]",
            "tools.offer('tools/echo')
             context:user(string.rep('x', 11000))
             local ok, result = pcall(models.loop)
             if ok then return result end
             return result.kind .. ':' .. result.reason",
        )
        .current_model(issued.clone())
        .offer("echo", super::fixtures::echo_tool())
        .into_rig();
        let first = run.step_past_renders();
        let (id, Effect::Chat { binding, .. }) = first.only_round() else {
            panic!("expected the recorded chat");
        };
        assert_eq!(binding.id(), issued.id());
        // Replay supplies the descriptor directly, without a catalog install.
        let reply = calls(&[("call_1", "echo", r#"{"value":"hi"}"#)])
            .answer()
            .unwrap()
            .with_metrics(InferenceMetrics::new().with_usage(Some(TokenUsage::new(100, 5, 105))));
        run.resume(
            id,
            EffectAnswer::Chat(Ok((Box::new(reply), Box::new(dispatch.clone())))),
        );
        let tool = next_issued(&mut run);
        let Effect::ToolCall(call) = tool.effect() else {
            panic!("expected the answered model's tool call");
        };
        assert_eq!(call.model.as_ref(), Some(&dispatch));
        run.resume(
            tool.id(),
            EffectAnswer::ToolCall(Ok(ToolOutput::trusted("y".repeat(4000)))),
        );

        if dispatch.id() == issued.id() {
            let next = next_issued(&mut run);
            let (id, work) = prepare_with_checks(&run, next, 0);
            let LiveWork::Chat { request, .. } = work else {
                panic!("the matching measurement fits");
            };
            assert_eq!(request.model(), issued.id());
            assert!(request.projection().estimate_tokens() > 3584);
            run.resume(id, chat_answer(&text("done")));
            assert_eq!(run.finished().unwrap(), "done");
        } else {
            assert_eq!(run.finished().unwrap(), "context_exhausted:precheck");
        }
    }
}

#[track_caller]
fn prepare_with_checks(run: &Run, issued: IssuedEffect, expected: usize) -> (EffectId, LiveWork) {
    LIVE_PRECHECKS.set(0);
    let (id, _, work) = run.prepare_live(issued).unwrap().into_parts();
    assert_eq!(LIVE_PRECHECKS.get(), expected, "live context checks");
    (id, work)
}

#[track_caller]
fn assert_live_precheck(run: &mut StepRig, issued: IssuedEffect) {
    let (id, work) = prepare_with_checks(run, issued, 1);
    let LiveWork::Answer(EffectAnswer::Chat(Err(error))) = work else {
        panic!("expected a local refusal, got {work:?}");
    };
    assert_eq!(error.code, ErrorCode::ContextExhausted);
    assert_eq!(error.facts[&ErrorFact::Reason], "precheck");
    run.resume(id, EffectAnswer::Chat(Err(error)));
    assert_eq!(run.finished().unwrap(), "context_exhausted:precheck");
}

#[test]
fn only_successful_installs_invalidate_a_pending_rounds_admission() {
    enum Install {
        Unchanged,
        Rejected,
        Identical,
        Shrunk,
    }

    // About 3762 tokens by estimate, 1109 with the first round's measurement.
    let model = deployment(Some(4096), ModelControls::default());
    let catalog = ModelCatalog::new([model.clone()]).unwrap();
    let selection = ModelSelection {
        selected_model: Some(model.id().clone()),
        ..Default::default()
    };
    let reject_install = |run: &mut Run| {
        let missing = ModelSelection {
            selected_model: Some(ModelId::new("test", "missing").unwrap()),
            ..Default::default()
        };
        let error = run.set_models(catalog.clone(), missing).unwrap_err();
        assert_eq!(error.code, ErrorCode::RequirementsUnmet);
    };
    for install in [
        Install::Unchanged,
        Install::Rejected,
        Install::Identical,
        Install::Shrunk,
    ] {
        let initial = (catalog.clone(), selection.clone());
        let mut run = Scenario::one(&two_rounds(11_000, 4000))
            .params(move |params| params.with_models(initial.0, initial.1))
            .into_rig();
        let first = next_issued(&mut run);
        if matches!(install, Install::Rejected) {
            reject_install(&mut run);
        }
        let (id, work) = prepare_with_checks(&run, first, 0);
        let LiveWork::Chat { binding, .. } = work else {
            panic!("expected the first round to fit");
        };
        let reply = reply_with_usage("ok", 100, 5, None).answer().unwrap();
        run.resume(
            id,
            EffectAnswer::Chat(Ok((Box::new(reply), Box::new(binding.render_info())))),
        );
        let next = next_issued(&mut run);
        match install {
            Install::Unchanged => {}
            Install::Rejected => reject_install(&mut run),
            Install::Identical => run.set_models(catalog.clone(), selection.clone()).unwrap(),
            Install::Shrunk => {
                replace_default(&mut run, deployment(Some(3584), ModelControls::default()));
            }
        }
        if matches!(install, Install::Identical | Install::Shrunk) {
            assert_live_precheck(&mut run, next);
            continue;
        }
        let (id, work) = prepare_with_checks(&run, next, 0);
        assert!(matches!(work, LiveWork::Chat { .. }));
        run.resume(id, chat_answer(&text("done")));
        assert_eq!(run.finished().unwrap(), "sent");
    }
}

#[test]
fn a_round_with_no_reported_usage_leaves_the_second_round_on_the_estimate() {
    // The same conversation as the admitted case, but the first reply
    // reports no usage, so nothing anchors the second request and its full
    // estimate refuses it.
    let (out, scripted) = run_rounds(&two_rounds(11_000, 4000), vec![text("ok")]);
    assert_eq!(out, "context_exhausted:precheck");
    assert_eq!(scripted.call_count(), 1, "only the first round ran");
}

#[test]
fn reported_reasoning_tokens_come_off_the_anchor() {
    // 3000 prompt and 1200 completion tokens, 800 of them reasoning, anchor
    // at 3400. With the 104 tokens of new text and the 512 reserve the
    // count is 4016, which fits. Counting the reasoning would give 4816.
    let (out, scripted) = run_rounds(
        &two_rounds(5, 400),
        vec![reply_with_usage("ok", 3000, 1200, Some(800)), text("done")],
    );
    assert_eq!(out, "sent");
    assert_eq!(scripted.call_count(), 2);

    let (out, scripted) = run_rounds(
        &two_rounds(5, 400),
        vec![reply_with_usage("ok", 3000, 1200, None)],
    );
    assert_eq!(
        out, "context_exhausted:precheck",
        "without the reasoning detail the same totals anchor at 4200"
    );
    assert_eq!(scripted.call_count(), 1);
}

#[test]
fn a_rewritten_history_falls_back_to_the_estimate() {
    // After a round with tiny usage, the next section sends a rewritten
    // history: the same shape, but its first message differs from the one
    // that was sent. The anchor lives on the chain, so the second section
    // meets it, but it does not apply, and the full estimate refuses it.
    let first = "context:user(string.rep('x', 11000))\n\
         models.loop()";
    let rewritten = "context:user(string.rep('w', 11000))
         context:assistant('ok')
         context:user(string.rep('y', 4000))
         local ok, err = pcall(models.loop)\n\
         if ok then return 'sent' end\n\
         return err.kind .. ':' .. err.reason";
    let scripted = ScriptedChat::new(vec![reply_with_usage("ok", 100, 5, None)]);
    let trace = loop_scenario(prompt("", &[("First", first), ("Rewritten", rewritten)]))
        .chat(&scripted)
        .run();
    assert_eq!(trace.text(), "context_exhausted:precheck");
    assert_eq!(scripted.call_count(), 1, "only the first round ran");
}

#[test]
fn a_model_switch_leaves_the_second_round_on_the_estimate() {
    // The first round on `default` anchors at 3500 tokens, which would
    // refuse the second request (3604 plus the 512 reserve). The second
    // request goes to `strong`, a different model, so another tokenizer's
    // count does not apply and the estimate of about 113 tokens admits it.
    let section = "context:user('xxxxx')\n\
         models.loop()\n\
         context:user(string.rep('y', 400))\n\
         models.use('strong')\n\
         local ok, err = pcall(models.loop)\n\
         if ok then return 'sent' end\n\
         return err.kind .. ':' .. err.reason";
    let (out, scripted) = run_over_front(
        "models: { strong: {} }",
        loop_models(),
        section,
        vec![reply_with_usage("ok", 3400, 100, None), text("done")],
    );
    assert_eq!(out, "sent");
    assert_eq!(scripted.call_count(), 2, "both rounds left");
    assert_eq!(scripted.requested_models(), ["test-model", "other-model"]);
}

#[test]
fn another_alias_of_the_same_model_keeps_the_anchor() {
    // `small` is a different alias with different settings, but it names the
    // model that `default` named, so the 3500-token anchor still refuses the
    // second request.
    let section = "context:user('xxxxx')\n\
         models.loop()\n\
         context:user(string.rep('y', 400))\n\
         models.use('small', { max_tokens = 512 })\n\
         local ok, err = pcall(models.loop)\n\
         if ok then return 'sent' end\n\
         return err.kind .. ':' .. err.reason";
    let (out, scripted) = run_over_front(
        "models: { small: { fallback: default } }",
        loop_models(),
        section,
        vec![reply_with_usage("ok", 3400, 100, None)],
    );
    assert_eq!(out, "context_exhausted:precheck");
    assert_eq!(scripted.call_count(), 1, "only the first round ran");
}

#[test]
fn a_return_to_the_first_model_uses_the_estimate() {
    // The second round on `strong` replaced the measurement, so the third
    // request back on `default` meets another model's anchor and counts by
    // the estimate.
    let section = "context:user('xxxxx')\n\
         models.loop()\n\
         context:user('yyyy')\n\
         models.use('strong')\n\
         models.loop()\n\
         context:user(string.rep('z', 400))\n\
         models.use('default')\n\
         local ok, err = pcall(models.loop)\n\
         if ok then return 'sent' end\n\
         return err.kind .. ':' .. err.reason";
    let (out, scripted) = run_over_front(
        "models: { strong: {} }",
        loop_models(),
        section,
        vec![
            reply_with_usage("ok", 3400, 100, None),
            reply_with_usage("again", 3400, 100, None),
            text("done"),
        ],
    );
    assert_eq!(out, "sent");
    assert_eq!(scripted.call_count(), 3);
    assert_eq!(
        scripted.requested_models(),
        ["test-model", "other-model", "test-model"]
    );
}

#[test]
fn an_author_assistant_message_after_the_measured_reply_counts_in_full() {
    // Round 1 reports a tiny anchor (15 tokens) on a short reply. The
    // additional assistant record is a 5000-token suffix of that reply.
    let section = "context:user('hi')\n\
         models.loop()\n\
         context:assistant(string.rep('x', 20000))\n\
         context:user('next')\n\
         local ok, err = pcall(models.loop)\n\
         if ok then return 'sent' end\n\
         return err.kind .. ':' .. err.reason";
    let (out, scripted) = run_rounds(section, vec![reply_with_usage("ok", 10, 5, None)]);
    assert_eq!(out, "context_exhausted:precheck");
    assert_eq!(scripted.call_count(), 1, "precheck stops before round 2");
}

/// Selects a cap in Lua before running `lua` on the 4096-token window.
#[track_caller]
fn run_with_max_tokens(
    lua: &str,
    max_tokens: u32,
    replies: Vec<ScriptedReply>,
) -> (String, ScriptedChat) {
    let lua = format!("models.use('default', {{ max_tokens = {max_tokens} }})\n{lua}");
    run_rounds(&lua, replies)
}

/// A one-round section over `size` characters of user text, returning
/// `sent` or the exhaustion `kind:reason`.
fn one_round(size: usize) -> String {
    format!(
        "context:user(string.rep('x', {size}))\n\
         local ok, err = pcall(models.loop)\n\
         if ok then return 'sent' end\n\
         return err.kind .. ':' .. err.reason"
    )
}

#[test]
fn a_bindings_max_tokens_is_the_room_kept_for_the_reply() {
    // A `max_tokens` of 1000 reserves 1000 tokens of the 4096 window. A
    // 12,000-character request estimates to 3004 tokens and fits; 12,400
    // characters estimate to 3104 and do not. The default reserve of 512
    // would admit both.
    let (out, scripted) = run_with_max_tokens(&one_round(12_000), 1000, vec![text("ok")]);
    assert_eq!(out, "sent");
    assert_eq!(scripted.call_count(), 1);

    let (out, scripted) = run_with_max_tokens(&one_round(12_400), 1000, vec![]);
    assert_eq!(out, "context_exhausted:precheck");
    assert_eq!(
        scripted.call_count(),
        0,
        "the precheck refuses before dispatch"
    );

    let (out, _model) = run_rounds(&one_round(12_400), vec![text("ok")]);
    assert_eq!(out, "sent", "the default reserve admits the longer request");
}

#[test]
fn explicit_caps_above_half_the_shared_window_are_reserved_in_full() {
    // 4096 - 3072 leaves 1024 input tokens, including four for framing.
    let (out, scripted) = run_with_max_tokens(&one_round(4080), 3072, vec![text("ok")]);
    assert_eq!(out, "sent");
    assert_eq!(scripted.call_count(), 1);

    let (out, scripted) = run_with_max_tokens(&one_round(4084), 3072, vec![]);
    assert_eq!(out, "context_exhausted:precheck");
    assert_eq!(scripted.call_count(), 0);
}

#[test]
fn invalid_caps_are_refused_before_loop_or_infer_dispatch() {
    for call in ["models.loop", "models.infer, 'hi'"] {
        let lua = format!(
            "models.use('default', {{ max_tokens = 4096 }})
             assert(models.current().max_tokens == 4096)
             tools.call('tools/echo', {{ value = 'pause' }})
             context:user('hi')
             local ok, err = pcall({call})
             assert(not ok)
             return err.kind .. ':' .. err.reason"
        );
        let model = |window| deployment(Some(window), ModelControls::default());
        let mut run = Scenario::declaring("uses: [tools]", &lua)
            .tool(super::fixtures::echo_tool())
            .current_model(model(8192))
            .into_run();
        let (id, effect) = only_effect(run.step());
        assert!(matches!(effect, Effect::ToolCall(_)));
        let shrunk = model(4096);
        let selection = ModelSelection {
            selected_model: Some(shrunk.id().clone()),
            ..Default::default()
        };
        run.set_models(ModelCatalog::new([shrunk]).unwrap(), selection)
            .unwrap();
        run.resume(id, EffectAnswer::ToolCall(Ok(ToolOutput::trusted("ok"))));

        // A scripted provider can reject an issued chat before counting it.
        let step = run.step();
        let Step::Done { result, .. } = step else {
            panic!("{call} must finish without issuing Effect::Chat, got {step:?}");
        };
        assert_eq!(result.unwrap(), "lua:invalid_value", "{call}");
    }
}

fn deployment(context: Option<u32>, controls: ModelControls) -> ModelDescriptor {
    ModelDescriptor::new(
        ModelId::new("test", "test-model").expect("valid id"),
        "Test deployment",
        context.and_then(NonZeroU32::new),
        ThinkingSupport::Switchable,
    )
    .with_controls(controls)
    .with_effort_levels(vec!["low".into(), "high".into()])
}

#[test]
fn live_preparation_applies_only_the_hard_limit_with_the_rebound_reply_reserve() {
    // Five messages total 1024 tokens. Even though the first exchange can
    // be summarized, preparation must neither compact nor ask Lua to retry.
    let lua = "context:user(string.rep('x', 4000))
               context:assistant('aaaa')
               context:user('bbbb')
               context:assistant('cccc')
               context:user('dddd')
               local ok, result = pcall(models.loop)
               if ok then return result end
               return result.kind .. ':' .. result.reason";
    for window in [Some(4095), Some(4096), None] {
        let mut run = Scenario::one(lua)
            .current_model(deployment(Some(8192), ModelControls::default()))
            .into_rig();
        let issued = next_issued(&mut run);
        let reserve = NonZeroU32::new(3072);
        let live = deployment(
            window,
            ModelControls {
                default_max_tokens: reserve,
                ..ModelControls::default()
            },
        );
        replace_default(&mut run, live);
        if window == Some(4095) {
            assert_live_precheck(&mut run, issued);
            continue;
        }
        let (id, work) = prepare_with_checks(&run, issued, 1);
        let LiveWork::Chat { request, round, .. } = work else {
            panic!("an exact fit or unknown limit permits dispatch");
        };
        assert_eq!(round.origin, InferenceRoundOrigin::Chat);
        assert_eq!(request.projection().estimate_tokens(), 1024);
        assert_eq!(request.options().max_tokens, reserve);
        run.resume(id, chat_answer(&text("done")));
        assert_eq!(run.finished().unwrap(), "done");
    }
}

#[test]
fn live_standalone_inference_leaves_oversized_input_to_the_provider() {
    let mut run = Scenario::one("return models.infer(string.rep('x', 20000))")
        .current_model(deployment(Some(4096), ModelControls::default()))
        .into_rig();
    let issued = next_issued(&mut run);
    let (id, work) = prepare_with_checks(&run, issued, 0);
    let LiveWork::Chat { request, round, .. } = work else {
        panic!("standalone inference skips the loop limit");
    };
    assert_eq!(round.origin, InferenceRoundOrigin::Infer);
    assert_eq!(request.messages()[0].content().len(), 20_000);
    run.resume(id, chat_answer(&text("done")));
    assert_eq!(run.finished().unwrap(), "done");
}

#[test]
fn precheck_applies_the_input_cap_once_even_without_a_context_window() {
    for (kind, context, max_input, limit) in [
        (ContextWindowLayout::Independent, Some(4096), None, 4096),
        (
            ContextWindowLayout::Independent,
            Some(4096),
            Some(2000),
            2000,
        ),
        (ContextWindowLayout::Shared, Some(4096), Some(2000), 1024),
        (ContextWindowLayout::Shared, Some(4096), Some(900), 900),
        (ContextWindowLayout::Shared, None, Some(900), 900),
    ] {
        for explicit in [false, true] {
            let info = deployment(
                context,
                ModelControls {
                    context_kind: kind,
                    max_input: max_input.and_then(NonZeroU32::new),
                    default_max_tokens: NonZeroU32::new(if explicit { 512 } else { 3072 }),
                    ..ModelControls::default()
                },
            );
            let run = |tokens: usize, scripted: &ScriptedChat| {
                let mut lua = String::new();
                if explicit {
                    lua.push_str("models.use('default', { max_tokens = 3072 })\n");
                }
                lua.push_str(&one_round((tokens - 4) * 4));
                Scenario::one(&lua)
                    .current_model(info.clone())
                    .chat(scripted)
                    .run()
            };
            let scripted = ScriptedChat::new(vec![text("ok")]);
            assert_eq!(run(limit, &scripted).text(), "sent");
            let request = scripted.last_request().expect("the exact fit left");
            let cap = NonZeroU32::new(3072);
            assert_eq!(
                request.requested.max_tokens,
                if explicit { cap } else { None }
            );
            assert_eq!(request.options.max_tokens, cap);
            assert_eq!(
                run(limit + 1, &scripted).text(),
                "context_exhausted:precheck"
            );
            assert_eq!(scripted.call_count(), 1);
        }
    }
}

#[test]
fn automatic_summaries_use_the_selected_handles_budget() {
    let info = deployment(
        Some(131_072),
        ModelControls {
            context_kind: ContextWindowLayout::Independent,
            max_input: NonZeroU32::new(1024),
            ..ModelControls::default()
        },
    );
    let lua = "local review = models.get('default', { max_tokens = 8192, effort = 'highest' })
             context:user(string.rep('x', 6000))
             context:assistant('first')
             context:user('second')
             context:assistant('reply')
             context:user('third')
             return models.loop(review)";
    let scripted = ScriptedChat::new(vec![text("short"), text("done")]);
    let trace = Scenario::one(lua).current_model(info).chat(&scripted).run();
    assert_eq!(trace.text(), "done");
    let requests = scripted.requests();
    let prompt = requests[0].messages[0].content().to_owned();
    assert!(prompt.contains("- Open items"));
    assert!(prompt.len() <= 2048);
    assert_eq!(requests.len(), 2);
    for request in requests {
        assert_eq!(request.requested.effort, Some(ThinkingEffort::Highest));
        assert_eq!(request.options.effort, Some(ThinkingEffort::from("high")));
        assert_eq!(request.options.max_tokens, NonZeroU32::new(8192));
    }
}

#[test]
fn a_loop_freezes_its_implicit_selection_across_tool_calls() {
    let scripted = ScriptedChat::new(vec![
        calls(&[("call_1", "change", "{}")]),
        text("done"),
        text("next"),
    ]);
    let trace = Scenario::one(
        "models.use('default', { effort = 'highest' })
         tools.offer(tools.adhoc({ name = 'change', description = 'Change the next call' }, function()
           models.use('default', { thinking = false })
           return 'changed'
         end))
         context:user('change')
         models.loop()
         return models.infer('next')",
    ).current_model(deployment(Some(4096), ModelControls::default())).chat(&scripted).run();
    assert_eq!(trace.text(), "next");
    let requests = scripted.requests();
    assert_eq!(
        requests[0].options.effort,
        Some(ThinkingEffort::from("high"))
    );
    assert_eq!(requests[0].options, requests[1].options);
    assert_eq!(
        requests[2].options.thinking,
        Some(ThinkingRequest::Disabled)
    );
    assert_eq!(requests[2].options.effort, None);
}

#[test]
fn no_tools_and_catalog_handles_cannot_bypass_turn_checks() {
    let source = runvil_prompt::test_support::PromptSource::new()
        .front("models: { default: { requires: [no-tools] } }")
        .section(
            "Review",
            r#"
            local catalog = models.available()[1]
            assert(catalog.model_id == "test-model")
            tools.offer(tools.adhoc({name='check', description='Check the image'}, function() end))
            context:user({{type='image_url', image_url={url='data:image/png;base64,AA=='}}})
            for _, h in ipairs({models.get('default'), catalog}) do
                local ok, err = pcall(models.loop, h)
                assert(not ok and err.reason == 'unsupported_setting', tostring(err))
            end
            return models.infer(catalog, 'plain')
        "#,
        )
        .build();
    for (tools, images) in [
        (ModelControlSupport::Unsupported, true),
        (ModelControlSupport::Supported, false),
        (ModelControlSupport::Supported, true),
    ] {
        let mut info = deployment(
            Some(4096),
            ModelControls {
                tools,
                tools_with_image_input: Some(false),
                ..ModelControls::default()
            },
        );
        info.input.image = Some(images);
        let chat = ScriptedChat::new(vec![text("ok")]);
        let trace = Scenario::new(&source).current_model(info).chat(&chat).run();
        assert_eq!(trace.text(), "ok");
        assert_eq!(trace.effects().len(), 1);
        assert_eq!(chat.call_count(), 1);
        assert!(chat.requests()[0].tools.is_empty());
    }
}

#[test]
fn catalog_inspection_is_local_and_retired_models_cannot_be_selected_or_sent() {
    let info = deployment(None, ModelControls::default()).with_deprecation(
        runvil_types::ModelDeprecation {
            status: "retired".into(),
            date: None,
            replacement: Some("other".into()),
        },
    );
    let trace = Scenario::one(
        r#"
        local pinned = models.available()[1]
        assert(pinned.model_id == "test-model")
        local ok, err = pcall(models.use, pinned)
        assert(not ok and err.reason == "model_unavailable")
        ok, err = pcall(models.infer, pinned, "hello")
        assert(not ok)
        return err.reason
    "#,
    )
    .params(move |p| {
        p.with_models(
            ModelCatalog::new([info]).unwrap(),
            ModelSelection::default(),
        )
    })
    .run();
    assert_eq!(trace.text(), "model_unavailable");
    assert!(trace.effects().is_empty());
}

#[test]
fn unsupported_tools_fail_before_compaction_or_chat_but_infer_stays_tool_free() {
    let info = deployment(
        Some(4096),
        ModelControls {
            tools: ModelControlSupport::WithoutThinking,
            ..ModelControls::default()
        },
    );
    let scripted = ScriptedChat::new(vec![text("plain")]);
    let trace = Scenario::one(
        "models.use('default', { effort = 'highest' })
         tools.offer(tools.adhoc({ name = 'noop', description = 'Do nothing' }, function() end))
         context:user(string.rep('x', 20000))
         context:assistant('one')
         context:user('two')
         context:assistant('two')
         context:user('three')
         local ok, err = pcall(models.loop)
         assert(not ok)
         return err.reason .. ':' .. models.infer(string.rep('x', 20000))",
    )
    .current_model(info)
    .chat(&scripted)
    .run();
    assert_eq!(trace.text(), "conflicting_settings:plain");
    assert_eq!(scripted.call_count(), 1);
    assert!(scripted.requests()[0].tools.is_empty());
}

#[test]
fn a_binding_with_no_context_window_skips_the_client_side_precheck() {
    let mut set = ModelBindings::default();
    set.push(ModelBinding::new(
        ModelTarget::role(ModelRole::default_role()),
        "An unannotated model",
        runvil_types::ModelId::new("test", "test-model").expect("valid model id"),
        ModelBindingOptions::new(),
        None,
    ));
    let (out, scripted) = run_over(set, &one_round(20_000), vec![text("ok")]);
    assert_eq!(out, "sent");
    assert_eq!(scripted.call_count(), 1);
}
