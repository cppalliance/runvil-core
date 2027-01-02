//! Tests for the shared model-turn report: a completion's metadata
//! diagnostics reach the run log as `model_metadata_degraded` events, in
//! their fixed place after `model_turn_completed`; its metrics ride the
//! reply event; its raw exchange feeds the debug capture; and its content
//! events carry the round's id and the model the completion names.

use runvil_engine_types::emitter::EventSink;
use runvil_types::{InferenceMetrics, InferenceRoundId, RawProviderExchange, TokenUsage};
use serde_json::{Value, json};

use super::*;
use crate::test_support::scenario::ChatAnswerRecord;

#[test]
fn a_late_answer_updates_attribution_without_restoring_the_selection_or_usage_anchor() {
    use crate::execute::{EffectAnswer, LiveWork};
    use crate::test_support::scenario::{Scenario, test_model, test_model_with};
    use runvil_types::{
        ModelBindingOptions, ModelCatalog, ModelRole, ModelSelection, ThinkingSupport,
    };
    use std::num::NonZeroU32;

    let mut run = Scenario::one(
        "context:user('question'); return models.loop(models.get('default', {max_tokens=128}))",
    )
    .current_model(test_model("original"))
    .into_rig();
    let [issued]: [_; 1] = run.pending().0.try_into().unwrap();
    let Effect::Chat { binding, .. } = issued.effect() else {
        panic!("expected Chat")
    };
    assert_eq!(binding.id().name(), "original");
    assert_eq!(binding.invocation().max_tokens, NonZeroU32::new(128));
    let live = test_model_with("live", 8192, ThinkingSupport::Never);
    let caller = ModelBindingOptions::new().with_max_tokens(NonZeroU32::new(512));
    let selection = ModelSelection {
        selected_model: None,
        roles: [(
            ModelRole::default_role(),
            runvil_types::RoleAssignment::Scalar(runvil_types::ModelRoleMember {
                id: live.id().clone(),
                options: caller.clone(),
            }),
        )]
        .into(),
    };
    run.set_models(ModelCatalog::new([live.clone()]).unwrap(), selection)
        .unwrap();
    assert_eq!(binding.id().name(), "original");
    let (id, _, work) = run.prepare_live(issued).unwrap().into_parts();
    let LiveWork::Chat {
        binding: rebound,
        request,
        ..
    } = work
    else {
        panic!("expected a live chat");
    };
    assert_eq!(rebound.render_info(), live);
    assert_eq!(rebound.binding_options(), &caller);
    assert_eq!(rebound.invocation().max_tokens, NonZeroU32::new(128));
    assert_eq!(request.options().max_tokens, NonZeroU32::new(128));

    // A pending request may itself have been redirected at handoff.
    let dispatch = test_model_with("dispatched", 4096, ThinkingSupport::Never);
    let reply = canned().with_metrics(usage_metrics(3400, 100));
    run.resume(
        id,
        EffectAnswer::Chat(Ok((Box::new(reply), Box::new(dispatch.clone())))),
    );
    let scheduler = run.scheduler_for_test();
    let (_, chain) = scheduler.chains.iter().next().unwrap();
    let vm = chain.frame().unwrap().vm();
    assert_eq!(vm.messages().last_model(), Some(dispatch));
    assert!(!chain.anchor.has_data_for_test());
    let current = vm.current_model().unwrap().unwrap();
    assert_eq!(current.render_info(), live);
    assert_eq!(current.binding_options(), &caller);
    assert_eq!(current.invocation().max_tokens, None);
    let default = scheduler.models().unwrap().assigned_default().unwrap();
    assert_eq!(default.render_info(), live);
    assert_eq!(run.turns_for_test(), 1);
    assert_eq!(run.finished().unwrap(), "hi");
}

/// A text completion `hi` as a wire client hands it over: served by
/// `model` and finished by `stop`, holding one diagnostic line per
/// metadata section it degraded and `metrics` when it measured any, with
/// the request it sent and the response it rebuilt as the raw exchange.
fn completion(
    model: &str,
    metrics: Option<InferenceMetrics>,
    diagnostics: &[&str],
) -> InferenceResponse {
    let response = json!({
        "model": model,
        "choices": [{
            "index": 0,
            "message": { "role": "assistant", "content": "hi" },
            "finish_reason": "stop",
        }],
    });
    let completion = InferenceResponse::text(model, "hi")
        .expect("a text result is accepted")
        .with_metadata_diagnostics(diagnostics.iter().map(|&line| line.to_owned()).collect())
        .with_raw(RawProviderExchange::new(
            json!({ "messages": [] }),
            response,
        ));
    match metrics {
        Some(metrics) => completion.with_metrics(metrics),
        None => completion,
    }
}

/// Metrics holding only the token accounting of a round that sent
/// `prompt_tokens` and got `completion_tokens` back.
fn usage_metrics(prompt_tokens: u32, completion_tokens: u32) -> InferenceMetrics {
    InferenceMetrics::new().with_usage(Some(TokenUsage::new(
        prompt_tokens,
        completion_tokens,
        prompt_tokens + completion_tokens,
    )))
}

/// Reports `completion` as chat turn 3, round 5, and returns the events it
/// pushed.
fn report(completion: InferenceResponse) -> Vec<Event> {
    report_with(completion, false)
}

/// Reports `completion` as chat turn 3, round 5, capturing debug bodies
/// when `debug` is set, and returns the events it pushed.
fn report_with(mut completion: InferenceResponse, debug: bool) -> Vec<Event> {
    let sink = EventSink::default();
    let emitter = Emitter::root(sink.clone(), debug);
    let _ = report_model_turn(
        &emitter,
        "Chat",
        3,
        InferenceRoundId::new(5),
        &mut completion,
        InferenceRoundOrigin::Chat,
    );
    sink.take()
}

/// A text completion built without a transport: it carries no metrics and
/// no raw exchange until a builder adds them.
fn canned() -> InferenceResponse {
    InferenceResponse::text("canned-model", "hi").expect("a text result is accepted")
}

fn thinking() -> InferenceResponse {
    use runvil_types::{BlockContent, MessageBlock, MessageRole};
    InferenceResponse::new(
        "canned-model",
        vec![SharedItem::new(
            MessageRole::Assistant,
            vec![
                MessageBlock::new(BlockContent::Reasoning {
                    text: Some("hmm".into()),
                }),
                MessageBlock::text("hi"),
            ],
        )],
        InferenceStopReason::Stop,
    )
    .expect("valid reasoning turn")
}

/// The metrics every `AssistantReply` in `events` carries, in order.
fn reply_metrics(events: &[Event]) -> Vec<Option<InferenceMetrics>> {
    events
        .iter()
        .filter_map(|event| match event {
            Event::AssistantReply { metrics, .. } => Some(metrics.clone()),
            _ => None,
        })
        .collect()
}

/// What one `Response` debug event carried.
#[derive(Debug, PartialEq)]
struct Captured {
    body: Value,
    finish_reason: Option<String>,
    reasoning_content: Option<String>,
}

/// The body of every `Request` debug event in `events`, in order.
fn requests(events: &[Event]) -> Vec<Value> {
    events
        .iter()
        .filter_map(|event| match event {
            Event::Request { body, .. } => Some(body.clone()),
            _ => None,
        })
        .collect()
}

/// Every `Response` debug event in `events`, in order.
fn responses(events: &[Event]) -> Vec<Captured> {
    events
        .iter()
        .filter_map(|event| match event {
            Event::Response {
                body,
                finish_reason,
                reasoning_content,
                ..
            } => Some(Captured {
                body: body.clone(),
                finish_reason: finish_reason.clone(),
                reasoning_content: reasoning_content.clone(),
            }),
            _ => None,
        })
        .collect()
}
/// The `(turn, message)` of every `ModelMetadataDegraded` in `events`.
fn degraded(events: &[Event]) -> Vec<(u32, &str)> {
    events
        .iter()
        .filter_map(|event| match event {
            Event::ModelMetadataDegraded { turn, message, .. } => Some((*turn, message.as_str())),
            _ => None,
        })
        .collect()
}

#[test]
fn a_malformed_metadata_section_reports_a_degraded_event_after_the_completed_turn() {
    let events = report(completion(
        "test-model",
        None,
        &["malformed `usage` in completion response ignored: invalid type: string \"lots\""],
    ));

    let found = degraded(&events);
    assert_eq!(
        found.len(),
        1,
        "one malformed section, one event: {events:?}"
    );
    let (turn, message) = found[0];
    assert_eq!(turn, 3, "the event carries the turn it degraded");
    assert!(
        message.starts_with("malformed `usage` in completion response ignored: "),
        "the message names the section: {message}"
    );
    assert!(
        matches!(
            events.as_slice(),
            [
                Event::ModelTurnCompleted { section, .. },
                Event::ModelMetadataDegraded { .. },
                Event::AssistantReply { .. },
            ] if section == "Chat"
        ),
        "the report sits between the completed turn and the reply: {events:?}"
    );
}

#[test]
fn each_malformed_section_and_a_missing_model_report_once_each() {
    let events = report(completion(
        "fallback-model",
        None,
        &[
            "completion response named no string `model`; using the requested name",
            "malformed `usage` in completion response ignored: not an object",
            "malformed `metrics` in completion response ignored: not an object",
        ],
    ));
    let messages: Vec<&str> = degraded(&events)
        .into_iter()
        .map(|(_, message)| message)
        .collect();
    assert_eq!(messages.len(), 3, "{events:?}");
    assert_eq!(
        messages[0],
        "completion response named no string `model`; using the requested name"
    );
    assert!(messages[1].starts_with("malformed `usage`"), "{messages:?}");
    assert!(
        messages[2].starts_with("malformed `metrics`"),
        "{messages:?}"
    );
}

#[test]
fn well_formed_metadata_reports_no_degraded_event() {
    let events = report(completion("test-model", Some(usage_metrics(5, 1)), &[]));
    assert!(degraded(&events).is_empty(), "{events:?}");
}

#[test]
fn the_reply_event_carries_the_metrics_the_completion_holds() {
    let metrics = usage_metrics(7, 3);
    let events = report(canned().with_metrics(metrics.clone()));
    assert_eq!(reply_metrics(&events), vec![Some(metrics)]);
}

#[test]
fn a_completion_with_no_metrics_reports_none_on_the_reply_event() {
    let events = report(canned());
    assert_eq!(
        reply_metrics(&events),
        vec![None],
        "the Engine adds no metrics of its own: {events:?}"
    );
}

#[test]
fn debug_capture_emits_the_request_and_response_from_the_raw_exchange() {
    let request = json!({ "model": "m", "messages": [{ "role": "user", "content": "ask" }] });
    let response = json!({ "choices": [{ "message": { "content": "hi" } }] });
    let completion = canned().with_raw(RawProviderExchange::new(request.clone(), response.clone()));
    let events = report_with(completion, true);
    assert_eq!(requests(&events), vec![request]);
    assert_eq!(
        responses(&events),
        vec![Captured {
            body: response,
            finish_reason: Some("stop".to_owned()),
            reasoning_content: None,
        }]
    );
    assert!(
        matches!(
            events.as_slice(),
            [
                Event::Request { turn: 3, .. },
                Event::Response { turn: 3, .. },
                Event::ModelTurnCompleted { .. },
                Event::AssistantReply { .. },
            ]
        ),
        "the pair comes first, before the completed-turn report: {events:?}"
    );
}

#[test]
fn a_completion_with_no_raw_exchange_still_reports_its_pair_with_null_bodies() {
    let events = report_with(canned(), true);
    assert_eq!(requests(&events), vec![Value::Null], "{events:?}");
    assert_eq!(
        responses(&events),
        vec![Captured {
            body: Value::Null,
            finish_reason: Some("stop".to_owned()),
            reasoning_content: None,
        }],
        "{events:?}"
    );
}

#[test]
fn the_thinking_and_reply_events_carry_the_round_they_were_reported_under() {
    let events = report(thinking());
    let rounds: Vec<InferenceRoundId> = events
        .iter()
        .filter_map(|event| match event {
            Event::Thinking { round, .. } | Event::AssistantReply { round, .. } => Some(*round),
            _ => None,
        })
        .collect();
    assert_eq!(
        rounds,
        vec![InferenceRoundId::new(5), InferenceRoundId::new(5)],
        "{events:?}"
    );
}

#[test]
fn the_content_events_and_the_answer_record_name_the_model_the_completion_names() {
    let completion = thinking()
        .with_model("routed-model")
        .expect("valid routed model");
    let record = ChatAnswerRecord::from(&completion);
    let events = report(completion);
    let models: Vec<&str> = events
        .iter()
        .filter_map(|event| match event {
            Event::Thinking { model, .. } | Event::AssistantReply { model, .. } => {
                Some(model.as_str())
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        models,
        ["routed-model", "routed-model"],
        "the events follow the completion's label, not the name it was built with"
    );
    assert_eq!(record.model, "routed-model");
}

#[test]
fn a_raw_exchange_is_not_captured_while_debug_is_off() {
    let completion = canned().with_raw(RawProviderExchange::new(json!({}), json!({})));
    let events = report_with(completion, false);
    assert!(requests(&events).is_empty(), "{events:?}");
    assert!(responses(&events).is_empty(), "{events:?}");
}

#[test]
fn an_infer_round_answered_with_tool_calls_fails_as_a_retryable_malformed_reply() {
    use std::sync::Arc;
    use std::sync::atomic::AtomicU32;

    use runvil_types::ToolCall;

    use crate::test_support::recording::null_emitter;

    let calls = vec![ToolCall::from_parts("call-1", "grab", json!({})).expect("a whole call")];
    let completion = InferenceResponse::tool_calls("test-model", calls).expect("a whole result");
    let error = accept_infer(
        Ok(Box::new(completion)),
        InferenceRoundId::new(0),
        None,
        &ReportingHandles {
            emitter: Arc::new(null_emitter()),
            turns: Arc::new(AtomicU32::new(0)),
        },
        "Infer",
    )
    .expect_err("no tools were advertised, so tool calls are refused");
    assert_eq!(
        error.code,
        ErrorCode::MalformedResponse,
        "a reply that broke protocol is malformed, so it may come back well formed"
    );
}
