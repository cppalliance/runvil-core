//! Rebuild wire requests from the recorded chat deltas.
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;

use runvil_prompt::test_support::one_section;
use runvil_types::{ErrorCode, InferenceRoundId, make_context_overflow_error};

use super::fixtures::echo_tool;
use super::models_loop::loop_scenario;
use super::*;
use crate::test_support::scenario::chat_answer;

/// One issued round as the driver saw it: its record, and the wire
/// messages the live effect sent.
struct Sent {
    record: EffectRecord,
    live: Vec<Value>,
}

impl Sent {
    /// The record's `after`, `keep`, and logged messages.
    fn shape(&self) -> (Option<InferenceRoundId>, u64, &[Value]) {
        match &self.record {
            EffectRecord::Chat {
                after,
                keep,
                messages,
                ..
            } => (*after, *keep, messages),
            other => panic!("a round records a chat record: {other:?}"),
        }
    }
}

/// Each round a scenario's model was sent, as it was sent, in issue order.
type SentLog = Rc<RefCell<Vec<Sent>>>;

/// A loop section running `lua` with `echo` bound and offered, its render
/// passed through, its model rounds answered from `replies` in order and
/// every tool call by the echo tool, beside the log its model keeps of
/// each round it is sent.
fn echo_rounds(lua: &str, replies: Vec<EffectAnswer>) -> (Scenario, SentLog) {
    let replies = RefCell::new(replies.into_iter());
    let sent = SentLog::default();
    let rounds = Rc::clone(&sent);
    let scenario = loop_scenario(one_section(&format!("tools.offer('tools/echo')\n{lua}")))
        .offer("echo", echo_tool())
        .chat_with(move |effect| {
            let messages = match effect {
                Effect::Chat { messages, .. } => messages,
                other => panic!("only model rounds reach the model: {other:?}"),
            };
            rounds.borrow_mut().push(Sent {
                record: effect.to_record(),
                live: messages
                    .iter()
                    .map(|message| serde_json::to_value(message).expect("a message serializes"))
                    .collect(),
            });
            replies
                .borrow_mut()
                .next()
                .expect("the script covers every round")
        });
    (scenario, sent)
}

/// Asserts `trace` issued the section's render and then only model rounds
/// and tool calls, then rebuilds every request from the records alone and
/// asserts each equals the wire messages its live effect sent. Every
/// `after` must name a round recorded earlier in the log.
#[track_caller]
fn assert_rebuilds(trace: &Trace, sent: &[Sent]) {
    let non_models: Vec<_> = trace
        .effects()
        .iter()
        .filter(|(effect, _)| !matches!(effect, EffectRecord::Models(_)))
        .collect();
    let (render, rest) = non_models.split_first().expect("the run issues effects");
    assert!(
        matches!(render.0, EffectRecord::Render { .. }),
        "the section's render comes first: {render:?}"
    );
    assert!(
        rest.iter().all(|(effect, _)| matches!(
            effect,
            EffectRecord::Chat { .. } | EffectRecord::ToolCall { .. }
        )),
        "then only model rounds and tool calls are issued: {rest:?}"
    );
    let mut requests: BTreeMap<InferenceRoundId, Vec<Value>> = BTreeMap::new();
    for one in sent {
        let round = match &one.record {
            EffectRecord::Chat { round, .. } => round,
            other => panic!("a round records a chat record: {other:?}"),
        };
        let (after, keep, messages) = one.shape();
        let base: &[Value] = match after {
            Some(after) => requests.get(&after).unwrap_or_else(|| {
                panic!("round {round:?} extends round {after:?}, which the log has not recorded")
            }),
            None => &[],
        };
        let kept = usize::try_from(keep).expect("keep fits in usize");
        assert!(
            kept <= base.len(),
            "round {round:?} keeps {kept} of round {after:?}'s {} messages",
            base.len()
        );
        let rebuilt: Vec<Value> = base[..kept].iter().chain(messages).cloned().collect();
        assert_eq!(
            rebuilt, one.live,
            "round {round:?} rebuilds to the request it sent"
        );
        requests.insert(*round, rebuilt);
    }
}

/// The wire message a user record with `content` projects to.
fn user(content: &str) -> Value {
    json!({ "role": "user", "blocks": [{"type":"text", "text":content}] })
}

/// The wire message an assistant reply with `content` projects to.
fn assistant(content: &str) -> Value {
    json!({ "role": "assistant", "blocks": [{"type":"text", "text":content}] })
}

#[test]
fn a_tool_round_logs_only_the_call_and_its_result() {
    let (scenario, log) = echo_rounds(
        "context:user('hello')\n\
         return models.loop()",
        vec![
            chat_answer(&calls(&[("call_1", "echo", r#"{"value":"hi"}"#)])),
            chat_answer(&text("done")),
        ],
    );
    let trace = scenario.run();
    let sent = log.take();
    assert_eq!(trace.text(), "done");
    assert_rebuilds(&trace, &sent);
    assert_eq!(sent.len(), 2, "two rounds");
    assert_eq!(sent[0].shape(), (None, 0, &[user("hello")][..]));
    let (after, keep, messages) = sent[1].shape();
    assert_eq!((after, keep), (Some(InferenceRoundId::new(0)), 1));
    let roles: Vec<&Value> = messages.iter().map(|message| &message["role"]).collect();
    assert_eq!(roles, [&json!("assistant"), &json!("tool")]);
}

#[test]
fn a_followup_logs_only_the_reply_and_new_user_turn() {
    let (scenario, log) = echo_rounds(
        "context:user('one')\n\
         models.loop()\n\
         context:user('two')\n\
         return models.loop()",
        vec![chat_answer(&text("a1")), chat_answer(&text("a2"))],
    );
    let trace = scenario.run();
    let sent = log.take();
    assert_eq!(trace.text(), "a2");
    assert_rebuilds(&trace, &sent);
    assert_eq!(
        sent[1].shape(),
        (
            Some(InferenceRoundId::new(0)),
            1,
            &[assistant("a1"), user("two")][..]
        ),
        "only new records reach the log"
    );
}

#[test]
fn a_resend_with_no_changes_logs_no_messages_and_keeps_the_whole_request() {
    let failure = Error::from_text(ErrorCode::MalformedResponse, "garbled reply");
    let (scenario, log) = echo_rounds(
        "context:user('one')\n\
         assert(not pcall(models.loop), 'the first round fails')\n\
         return models.loop()",
        vec![EffectAnswer::Chat(Err(failure)), chat_answer(&text("a1"))],
    );
    let trace = scenario.run();
    let sent = log.take();
    assert_eq!(trace.text(), "a1");
    assert_rebuilds(&trace, &sent);
    assert_eq!(sent.len(), 2, "the failed send and its resend");
    assert_eq!(
        sent[1].shape(),
        (Some(InferenceRoundId::new(0)), 1, &[][..])
    );
}

#[test]
fn a_run_that_compacted_after_an_overflow_rebuilds_every_request_from_its_records() {
    let overflow = make_context_overflow_error(Some(5000), Some(4096), "too large");
    let (scenario, log) = echo_rounds(
        "context:system('be brief')\n\
         context:user('first turn is long enough that a short summary shrinks the list')\n\
         models.loop()\n\
         context:user('two')\n\
         models.loop()\n\
         context:user('three')\n\
         return models.loop()",
        vec![
            chat_answer(&text("a1")),
            chat_answer(&text("a2")),
            EffectAnswer::Chat(Err(overflow)),
            chat_answer(&text("s1")),
            chat_answer(&text("a3")),
        ],
    );
    let trace = scenario.run();
    let sent = log.take();
    assert_eq!(trace.text(), "a3");
    assert_rebuilds(&trace, &sent);
    assert_eq!(
        sent.len(),
        5,
        "the first two rounds, the overflowed third round, the summary, and the retry"
    );
    assert_eq!(
        sent[4].shape(),
        (
            Some(InferenceRoundId::new(2)),
            1,
            &[
                user("Summary of the earlier conversation: s1\n\ntwo"),
                assistant("a2"),
                user("three")
            ][..]
        ),
        "the retry logs the compacted suffix once"
    );
}
