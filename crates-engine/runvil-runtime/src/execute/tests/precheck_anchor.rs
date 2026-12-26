//! Tests for the `chat` arm's context precheck beyond the bare estimate:
//! the room it keeps for the reply (the binding's `max_tokens`, else an
//! eighth of the window) and the anchor it takes from the provider's usage
//! after a served round, for the model that served it. Each case drives two
//! or three rounds on one chain and one 4096-token window, so the last
//! round's count decides whether the request leaves. The chat arm's overflow flag is in `chat_arm`; the
//! compactor that receives it in `models_loop_compactors`. What a refused
//! send leaves in the run log is in `resend`.

use runvil_prompt::test_support::{one_section, prompt};
use runvil_types::{
    ContextWindowLayout, InferenceMetrics, ModelBinding, ModelBindingOptions, ModelControlSupport,
    ModelControls, ModelDescriptor, ModelId, ThinkingEffort, ThinkingRequest, ThinkingSupport,
    TokenUsage,
};

use super::models_loop::{loop_models, loop_scenario};
use super::*;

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
    let scripted = ScriptedChat::new(replies);
    let trace = loop_scenario(one_section(lua))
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
        "messages:user(string.rep('x', {first}))\n\
         models.loop()\n\
         messages:user(string.rep('y', {second}))\n\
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
fn an_anchored_count_admits_a_second_round_the_estimate_would_refuse() {
    // The estimate of the second request is about 3762 tokens, over the
    // 3584 that fit beside the reserve. The provider counted 105 tokens
    // for the first round and its reply, so the anchored count is about
    // 1109 and the request leaves.
    let (out, scripted) = run_rounds(
        &two_rounds(11_000, 4000),
        vec![
            reply_with_usage("ok", 100, 5, None),
            reply_with_usage("done", 1200, 5, None),
        ],
    );
    assert_eq!(out, "sent");
    assert_eq!(scripted.call_count(), 2, "both rounds left");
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
    let first = "messages:user(string.rep('x', 11000))\n\
         models.loop()";
    let rewritten = "messages:user(string.rep('w', 11000)):assistant('ok')\
         :user(string.rep('y', 4000))\n\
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
fn a_merged_history_falls_back_to_the_estimate() {
    // The author drops the reply and adds another user message, so the
    // projection merges the two user messages into one. That is not the
    // list the anchor measured, so the full estimate applies.
    let section = "messages:user(string.rep('x', 11000))\n\
         models.loop()\n\
         messages:replace(#messages, #messages)\n\
         messages:user(string.rep('y', 4000))\n\
         local ok, err = pcall(models.loop)\n\
         if ok then return 'sent' end\n\
         return err.kind .. ':' .. err.reason";
    let (out, scripted) = run_rounds(section, vec![reply_with_usage("ok", 100, 5, None)]);
    assert_eq!(out, "context_exhausted:precheck");
    assert_eq!(scripted.call_count(), 1, "only the first round ran");
}

/// [`run_rounds`] with a third binding, `small`: the default model under
/// other invocation settings, so it shares `default`'s tokenizer. `strong`
/// names a different model.
#[track_caller]
fn run_rounds_with_small(lua: &str, replies: Vec<ScriptedReply>) -> (String, ScriptedChat) {
    let mut set = loop_models();
    let default = set.bindings()[0].clone();
    let small = ModelBinding::new(
        "small",
        "The default model with other settings",
        default.id().clone(),
        ModelBindingOptions::new().with_max_tokens(NonZeroU32::new(512)),
        default.context(),
    );
    set.push(small);
    run_over(set, lua, replies)
}

#[test]
fn a_model_switch_leaves_the_second_round_on_the_estimate() {
    // The first round on `default` anchors at 3500 tokens, which would
    // refuse the second request (3604 plus the 512 reserve). The second
    // request goes to `strong`, a different model, so another tokenizer's
    // count does not apply and the estimate of about 113 tokens admits it.
    let section = "messages:user('xxxxx')\n\
         models.loop()\n\
         messages:user(string.rep('y', 400))\n\
         models.use('strong')\n\
         local ok, err = pcall(models.loop)\n\
         if ok then return 'sent' end\n\
         return err.kind .. ':' .. err.reason";
    let (out, scripted) = run_rounds(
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
    let section = "messages:user('xxxxx')\n\
         models.loop()\n\
         messages:user(string.rep('y', 400))\n\
         models.use('small')\n\
         local ok, err = pcall(models.loop)\n\
         if ok then return 'sent' end\n\
         return err.kind .. ':' .. err.reason";
    let (out, scripted) =
        run_rounds_with_small(section, vec![reply_with_usage("ok", 3400, 100, None)]);
    assert_eq!(out, "context_exhausted:precheck");
    assert_eq!(scripted.call_count(), 1, "only the first round ran");
}

#[test]
fn the_next_served_round_anchors_on_the_new_model() {
    // The switch to `strong` runs on the estimate, because the first
    // round's 3500 tokens would refuse it. That round reports 3500 tokens
    // of its own. The third request stays on `strong` and extends the
    // second round, so the new measurement anchors it and refuses it. The
    // estimate of the third request is about 220 tokens.
    let section = "messages:user('xxxxx')\n\
         models.loop()\n\
         messages:replace(#messages, #messages, { role = 'assistant', content = 'ok', meta = { compact = 'pin' } })\n\
         messages:replace(1, 1, { role = 'user', content = 'xxxxx', meta = { compact = 'pin' } })\n\
         messages:user(string.rep('y', 400))\n\
         models.use('strong')\n\
         models.loop()\n\
         messages:user(string.rep('z', 400))\n\
         local ok, err = pcall(models.loop)\n\
         if ok then return 'sent' end\n\
         return err.kind .. ':' .. err.reason";
    let (out, scripted) = run_rounds(
        section,
        vec![
            reply_with_usage("ok", 3400, 100, None),
            reply_with_usage("again", 3400, 100, None),
        ],
    );
    assert_eq!(out, "context_exhausted:precheck");
    assert_eq!(scripted.call_count(), 2, "only the first two rounds ran");
    assert_eq!(scripted.requested_models(), ["test-model", "other-model"]);
}

#[test]
fn a_return_to_the_first_model_uses_the_estimate() {
    // The second round on `strong` replaced the measurement, so the third
    // request back on `default` meets another model's anchor and counts by
    // the estimate.
    let section = "messages:user('xxxxx')\n\
         models.loop()\n\
         messages:user('yyyy')\n\
         models.use('strong')\n\
         models.loop()\n\
         messages:user(string.rep('z', 400))\n\
         models.use('default')\n\
         local ok, err = pcall(models.loop)\n\
         if ok then return 'sent' end\n\
         return err.kind .. ':' .. err.reason";
    let (out, scripted) = run_rounds(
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
    let section = "messages:user('hi')\n\
         models.loop()\n\
         messages:assistant(string.rep('x', 20000))\n\
         messages:user('next')\n\
         local ok, err = pcall(models.loop)\n\
         if ok then return 'sent' end\n\
         return err.kind .. ':' .. err.reason";
    let (out, scripted) = run_rounds(section, vec![reply_with_usage("ok", 10, 5, None)]);
    assert_eq!(out, "context_exhausted:precheck");
    assert_eq!(scripted.call_count(), 1, "precheck stops before round 2");
}

/// Runs `lua` on a binding that sets `max_tokens`, over the 4096-token
/// window, against `replies`.
#[track_caller]
fn run_with_max_tokens(
    lua: &str,
    max_tokens: u32,
    replies: Vec<ScriptedReply>,
) -> (String, ScriptedChat) {
    let loop_set = loop_models();
    let capped = ModelBindingOptions::new().with_max_tokens(NonZeroU32::new(max_tokens));
    let mut models = ModelBindings::default();
    for binding in loop_set.bindings() {
        models.push(binding.clone().with_invocation(capped.clone()));
    }
    run_over(models, lua, replies)
}

/// A one-round section over `size` characters of user text, returning
/// `sent` or the exhaustion `kind:reason`.
fn one_round(size: usize) -> String {
    format!(
        "messages:user(string.rep('x', {size}))\n\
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
    for lua in [
        one_round(4),
        "local ok, err = pcall(models.infer, 'hi')
         return err.kind .. ':' .. err.reason"
            .to_owned(),
    ] {
        let (out, scripted) = run_with_max_tokens(&lua, 4096, vec![]);
        assert_eq!(out, "lua:invalid_value");
        assert_eq!(scripted.call_count(), 0);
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
fn manual_and_automatic_summaries_share_the_selected_handles_budget() {
    let info = deployment(
        Some(131_072),
        ModelControls {
            context_kind: ContextWindowLayout::Independent,
            max_input: NonZeroU32::new(1024),
            ..ModelControls::default()
        },
    );
    let mut prompts = Vec::new();
    for action in ["models.compact(review)", "models.loop(review)"] {
        let lua = format!(
            "local review = models.get('default', {{ max_tokens = 8192, effort = 'highest' }})
             messages:user(string.rep('x', 6000))
             messages:assistant('first')
             messages:user('second')
             messages:assistant('reply')
             messages:user('third')
             {action}
             return messages[1].content"
        );
        let mut replies = vec![text("short")];
        if action == "models.loop(review)" {
            replies.push(text("done"));
        }
        let scripted = ScriptedChat::new(replies);
        let trace = Scenario::one(&lua)
            .current_model(info.clone())
            .chat(&scripted)
            .run();
        assert_eq!(trace.text(), "Summary of the earlier conversation: short");
        let requests = scripted.requests();
        let prompt = requests[0].messages[0].content().to_owned();
        assert!(prompt.contains("- Open items"));
        assert!(prompt.len() <= 2048);
        prompts.push(prompt);
        for request in requests {
            assert_eq!(request.requested.effort, Some(ThinkingEffort::Highest));
            assert_eq!(request.options.effort, Some(ThinkingEffort::from("high")));
            assert_eq!(request.options.max_tokens, NonZeroU32::new(8192));
        }
    }
    assert_eq!(prompts[0], prompts[1]);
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
         messages:user('change')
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
         messages:user(string.rep('x', 20000))
         messages:assistant('one')
         messages:user('two')
         messages:assistant('two')
         messages:user('three')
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
        "default",
        "An unannotated model",
        runvil_types::ModelId::new("test", "test-model").expect("valid model id"),
        ModelBindingOptions::new(),
        None,
    ));
    let (out, scripted) = run_over(set, &one_round(20_000), vec![text("ok")]);
    assert_eq!(out, "sent");
    assert_eq!(scripted.call_count(), 1);
}
