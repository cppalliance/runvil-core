//! The `Chat` effect's record keeps `after` and `keep` and logs only the
//! request's messages after the first `keep`, while the effect still holds
//! the whole request, and the `Render` effect's record keeps the slot's
//! alias, the entry, and the offered ids. Then the answer record: a `Chat`
//! answer projects to the reply or the requested tool names beside the
//! model and finish reason, never the bodies; a `Render` answer keeps its
//! rendered tools whole; a `ToolCall` answer projects to its text and
//! trust; and every failure projects to its kind's tag and its display
//! text, a model round's or a tool call's to its code's tag and its prose.

use runvil_types::{ErrorCode, PackId, RawProviderExchange, ToolCall, ToolOutputTrust};
use serde_json::json;

use super::*;
use crate::test_support::scenario::test_binding;

#[path = "run-tests-effect-files.rs"]
mod files;
#[path = "run-tests-effect-store.rs"]
mod store;

/// Serializes the answer record's JSON value and reads it back.
#[track_caller]
fn answer_round_trip(record: &AnswerRecord) -> AnswerRecord {
    let wire = record.record();
    let text = serde_json::to_string(&wire).expect("an answer record serializes");
    let reread: Value =
        serde_json::from_str(&text).expect("a serialized answer record deserializes");
    assert_eq!(reread, wire);
    record.clone()
}

/// Round 3's effect over `messages`, extending `after`, an earlier round
/// with how many of the messages it shares.
fn chat_effect(messages: Vec<SharedItem>, after: Option<(InferenceRoundId, u64)>) -> Effect {
    let binding = test_binding("writer", "A general model for tests", "test-model");
    Effect::Chat {
        binding,
        messages: messages.into(),
        after,
        tools: Vec::new(),
        round: InferenceRound::new(InferenceRoundId::new(3), InferenceRoundOrigin::Chat),
        frozen_tools: Some(json!({ "entry": "0.0", "static_set": [], "dynamic_set": [] })),
    }
}

/// The three-message request the record cases send.
fn three_messages() -> Vec<SharedItem> {
    vec![
        SharedItem::user("ask"),
        SharedItem::assistant("reply"),
        SharedItem::user("again"),
    ]
}

#[test]
fn a_chat_record_copies_after_and_keep_and_logs_only_the_messages_after_keep() {
    let effect = chat_effect(three_messages(), Some((InferenceRoundId::new(2), 2)));
    let record = effect.to_record();
    let EffectRecord::Chat {
        round,
        after,
        keep,
        messages,
        ..
    } = &record
    else {
        panic!("a chat effect records a chat record: {record:?}");
    };
    assert_eq!(*round, InferenceRoundId::new(3));
    assert_eq!(*after, Some(InferenceRoundId::new(2)));
    assert_eq!(*keep, 2);
    assert_eq!(
        *messages,
        vec![json!({ "role": "user", "blocks": [{"type":"text", "text":"again"}] })],
        "the first two messages repeat round 2's request"
    );
    let Effect::Chat { messages, .. } = &effect else {
        panic!("the effect is a chat round");
    };
    assert_eq!(
        messages.len(),
        3,
        "the effect still sends the whole request"
    );

    let text = serde_json::to_string(&effect.record()).expect("a record serializes");
    let wire: Value = serde_json::from_str(&text).expect("a record is JSON");
    assert_eq!(
        wire["Chat"]["after"],
        json!(2),
        "after is a bare round number"
    );
    assert_eq!(wire["Chat"]["keep"], json!(2));
    assert_eq!(wire, effect.record());
}

#[test]
fn a_keep_equal_to_the_message_count_logs_no_messages() {
    let record = chat_effect(three_messages(), Some((InferenceRoundId::new(2), 3))).to_record();
    let EffectRecord::Chat {
        after,
        keep,
        messages,
        ..
    } = &record
    else {
        panic!("a chat effect records a chat record: {record:?}");
    };
    assert_eq!((*after, *keep), (Some(InferenceRoundId::new(2)), 3));
    assert!(
        messages.is_empty(),
        "the request repeats round 2's whole: {messages:?}"
    );
}

/// The `tools` Pack's one tool, `tools/echo`, as `description` describes
/// it under the wire name `wire_name`.
#[track_caller]
fn tools_pack(description: &str, wire_name: &str) -> Vec<PackToolSets<ToolDescriptor>> {
    let echo = ToolId::parse("tools/echo")
        .expect("a fixture tool id")
        .into_tool_info(description, json!({ "type": "object" }))
        .with_wire_name(wire_name);
    vec![PackToolSets::new(
        PackId::parse("tools").expect("a fixture Pack id"),
        vec![echo],
        Vec::new(),
    )]
}

#[test]
fn a_render_record_keeps_the_slots_alias_the_entry_and_the_offered_ids() {
    let effect = Effect::Render {
        entry: "0.0".to_owned(),
        binding: test_binding("writer", "A general model for tests", "test-model"),
        offered: tools_pack("Echo the value.", "echo"),
    };
    let canonical = effect.record();
    assert_eq!(
        canonical.to_string(),
        r#"{"Render":{"alias":"writer","entry":"0.0","offered":[{"dynamic_set":[],"pack":"tools","static_set":["tools/echo"]}]}}"#
    );
    assert_eq!(canonical, effect.to_record().record());
}

#[test]
fn a_render_answer_records_each_rendered_tool_whole() {
    let answer = EffectAnswer::Render(tools_pack("Shout the value.", "shout"));
    let record = answer.to_record();
    let canonical = answer.record();
    assert_eq!(
        canonical.to_string(),
        r#"{"Render":[{"dynamic_set":[],"pack":"tools","static_set":[{"description":"Shout the value.","input_schema":{"type":"object"},"name":"echo","pack":"tools","wire_name":"shout"}]}]}"#
    );
    assert_eq!(canonical, record.record());
    assert_eq!(answer_round_trip(&record), record);
}

#[test]
fn effect_and_answer_records_match_their_json_form() {
    let effect = Effect::Timer {
        duration: Duration::from_millis(500),
    };
    assert_eq!(
        effect.record(),
        serde_json::from_str::<Value>(r#"{"Timer":{"seconds":0.5}}"#).expect("the record reads")
    );
    for (line, expected) in [
        (
            r#"{"Chat":{"Ok":{"model":"m","finish_reason":null,"reply":"hi","tool_calls":[]}}}"#,
            AnswerRecord::Chat(Ok(
                ChatAnswerRecord::new("m").with_reply(Some("hi".to_owned()))
            )),
        ),
        (r#""Dropped""#, AnswerRecord::Dropped),
    ] {
        let read: Value = serde_json::from_str(line).expect("the record reads");
        assert_eq!(read, expected.record(), "{line}");
    }
}

#[test]
fn a_first_send_records_no_after_and_logs_every_message() {
    let record = chat_effect(three_messages(), None).to_record();
    let EffectRecord::Chat {
        after,
        keep,
        messages,
        ..
    } = &record
    else {
        panic!("a chat effect records a chat record: {record:?}");
    };
    assert_eq!((*after, *keep), (None, 0));
    assert_eq!(messages.len(), 3, "the whole request starts here");
}

/// A completion with `finish_reason` and both bodies set: what a
/// transport hands the loop, as opposed to the bare canned one.
fn finished_completion(result: InferenceResponse, finish_reason: &str) -> InferenceResponse {
    let raw = RawProviderExchange::new(
        json!({ "messages": [{ "role": "user", "blocks": [{"type":"text", "text":"ask"}] }] }),
        json!({ "model": "test-model", "choices": [{ "index": 0, "finish_reason": finish_reason }] }),
    );
    result.with_raw(raw)
}

fn test_dispatch_model(name: &str) -> Box<runvil_types::ModelDescriptor> {
    Box::new(runvil_types::ModelDescriptor::new(
        runvil_types::ModelId::new("test", name).expect("valid id"),
        "test",
        None,
        None,
    ))
}

#[test]
fn a_chat_answer_records_the_reply_model_and_finish_reason_without_the_bodies() {
    let answer = EffectAnswer::Chat(Ok((
        Box::new(finished_completion(
            InferenceResponse::text("test-model", "the reply").expect("valid reply"),
            "stop",
        )),
        test_dispatch_model("test-model"),
    )));
    let record = answer.to_record();
    assert_eq!(
        record,
        AnswerRecord::Chat(Ok(ChatAnswerRecord::new("test-model")
            .with_finish_reason(Some("stop".to_owned()))
            .with_reply(Some("the reply".to_owned()))))
    );
    let text = serde_json::to_string(&answer.record()).expect("an answer record serializes");
    assert!(
        !text.contains("choices") && !text.contains("messages"),
        "the round's bodies travel as debug events, not in the answer: {text}"
    );
    assert_eq!(answer_round_trip(&record), record);
}

#[test]
fn a_chat_answer_with_tool_calls_records_their_names_in_call_order_and_no_reply() {
    let calls = InferenceResponse::tool_calls(
        "test-model",
        vec![
            ToolCall::from_parts("call-1", "grab", json!({ "value": "hi" })).expect("a whole call"),
            ToolCall::from_parts("call-2", "echo", json!({})).expect("a whole call"),
        ],
    )
    .expect("valid calls");
    let answer = EffectAnswer::Chat(Ok((
        Box::new(finished_completion(calls, "tool_calls")),
        test_dispatch_model("test-model"),
    )));
    let record = answer.to_record();
    assert_eq!(
        record,
        AnswerRecord::Chat(Ok(ChatAnswerRecord::new("test-model")
            .with_finish_reason(Some("tool_calls".to_owned()))
            .with_tool_calls(vec!["grab".to_owned(), "echo".to_owned()])))
    );
    let text = serde_json::to_string(&answer.record()).expect("an answer record serializes");
    assert!(
        !text.contains("call-1") && !text.contains("value"),
        "the calls' ids and arguments stay in the tool-call event: {text}"
    );
    assert_eq!(answer_round_trip(&record), record);
}

#[test]
fn a_canned_chat_answer_records_normal_stop() {
    let completion =
        InferenceResponse::text("canned-model", "canned").expect("a text result is accepted");
    let answer = EffectAnswer::Chat(Ok((
        Box::new(completion),
        test_dispatch_model("canned-model"),
    )));
    assert_eq!(
        answer.to_record(),
        AnswerRecord::Chat(Ok(ChatAnswerRecord::new("canned-model")
            .with_finish_reason(Some("stop".into()))
            .with_reply(Some("canned".to_owned()))))
    );
}

#[test]
fn a_failed_chat_answer_records_the_codes_tag_and_the_errors_prose() {
    let mut error = Error::from_text(
        ErrorCode::MalformedResponse,
        "the model backend sent a reply that could not be understood: \
         completion stream ended without the [DONE] sentinel",
    );
    error.message.push_str(": provider said <hidden>");
    assert!(
        error.message.contains("hidden"),
        "the message holds the detail"
    );
    let expected = error.prose.clone();
    assert!(
        expected.ends_with("without the [DONE] sentinel"),
        "the recorded text keeps the crate-authored specific: {expected}"
    );
    assert!(!expected.contains("hidden"), "the detail is never recorded");
    let record = EffectAnswer::Chat(Err(error)).to_record();
    assert_eq!(
        record,
        AnswerRecord::Chat(Err(FailureRecord::new("malformed_response", expected)))
    );
    assert_eq!(answer_round_trip(&record), record);
}

#[test]
fn a_tool_call_answer_records_the_outputs_text_and_trust() {
    let trusted_ans = EffectAnswer::ToolCall(Ok(ToolOutput::trusted("done")));
    let trusted = trusted_ans.to_record();
    assert_eq!(
        trusted,
        AnswerRecord::ToolCall(Ok(ToolAnswerRecord::new("done", ToolOutputTrust::Trusted)))
    );
    assert_eq!(
        serde_json::to_string(&trusted_ans.record()).expect("a tool answer records"),
        r#"{"ToolCall":{"Ok":{"text":"done","trust":"trusted"}}}"#
    );
    assert_eq!(answer_round_trip(&trusted), trusted);

    let untrusted = EffectAnswer::ToolCall(Ok(ToolOutput::untrusted("<html>"))).to_record();
    assert_eq!(
        untrusted,
        AnswerRecord::ToolCall(Ok(ToolAnswerRecord::new(
            "<html>",
            ToolOutputTrust::Untrusted
        )))
    );
    assert_eq!(answer_round_trip(&untrusted), untrusted);
}

#[test]
fn a_failed_tool_call_answer_records_the_errors_prose_and_hides_its_cause() {
    let error = Error::from_text(ErrorCode::ToolBackend, "backend failed")
        .with_cause(&std::io::Error::other("boom"));
    assert!(
        error.message.contains("boom"),
        "the message holds the cause"
    );
    let record = EffectAnswer::ToolCall(Err(error)).to_record();
    assert_eq!(
        record,
        AnswerRecord::ToolCall(Err(FailureRecord::new("tool_backend", "backend failed"))),
        "the prose is the model-safe text; the cause stays in the message"
    );
    assert_eq!(answer_round_trip(&record), record);
}

#[test]
fn a_failed_tool_call_answer_records_its_codes_tag() {
    for code in [
        ErrorCode::ToolInvalidArguments,
        ErrorCode::ToolBackend,
        ErrorCode::ToolTransport,
        ErrorCode::ToolOther,
        ErrorCode::Internal,
    ] {
        let record = EffectAnswer::ToolCall(Err(Error::from_text(code, "failed"))).to_record();
        assert_eq!(
            record,
            AnswerRecord::ToolCall(Err(FailureRecord::new(code.tag(), "failed"))),
            "{code:?}"
        );
    }
}

#[test]
fn a_failure_record_of_each_kind_round_trips_through_json() {
    let cases = [
        (
            EffectAnswer::Chat(Err(Error::from_text(
                ErrorCode::RateLimited,
                "the model backend is limiting the request rate",
            ))),
            r#"{"Chat":{"Err":{"kind":"rate_limited","message":"the model backend is limiting the request rate"}}}"#,
        ),
        (
            EffectAnswer::ToolCall(Err(Error::from_text(
                ErrorCode::ToolInvalidArguments,
                "path is required",
            ))),
            r#"{"ToolCall":{"Err":{"kind":"tool_invalid_arguments","message":"path is required"}}}"#,
        ),
        (
            EffectAnswer::Vfs(Err(VfsError::ReadOnly {
                path: "notes.md".to_owned(),
            })),
            r#"{"Vfs":{"Err":{"kind":"read_only","message":"read-only: notes.md is served read-only and cannot change"}}}"#,
        ),
    ];
    for (answer, line) in cases {
        let record = answer.to_record();
        assert_eq!(
            serde_json::to_string(&answer.record()).expect("a failure record serializes"),
            line
        );
        assert_eq!(answer_round_trip(&record), record);
    }
}

#[track_caller]
fn assert_exact_round_trip(record: &Value, typed_wire: &Value) {
    let text = serde_json::to_string(record).expect("a record serializes");
    assert_eq!(
        record, typed_wire,
        "the public record is the typed record's JSON: {text}"
    );
    let reread: Value = serde_json::from_str(&text).expect("a record's text is JSON");
    assert_eq!(&reread, record, "the text reads back to the same value");
}

#[test]
fn every_kinds_public_record_is_json_that_round_trips_exactly() {
    let access = || {
        Arc::new(
            runvil_vfs::VfsRef::default()
                .acquire(runvil_vfs::Origin::new("effect record fixture"))
                .expect("the stock backend acquires"),
        )
    };
    let effects = [
        chat_effect(three_messages(), Some((InferenceRoundId::new(2), 1))),
        Effect::Render {
            entry: "0.0".to_owned(),
            binding: test_binding("writer", "A general model for tests", "test-model"),
            offered: tools_pack("Echo the value.", "echo"),
        },
        Effect::ToolCall(ToolCallRequest {
            tool: ToolId::parse("tools/echo").expect("a fixture tool id"),
            alias: "echo".to_owned(),
            args: json!({ "value": 0.1, "nested": { "b": 1, "a": [true, null] } }),
            origin: ToolCallOrigin::new("Only", ToolCaller::Model).with_entry("0.0"),
            model: None,
            survives_stop: false,
        }),
        Effect::Vfs(VfsRequest {
            asker: VfsAsker::Lua {
                store: ChainId::root().child(3),
            },
            access: access(),
            op: VfsOp::Write {
                path: "note.md".to_owned(),
                contents: b"hello".to_vec(),
            },
        }),
        Effect::Vfs(VfsRequest {
            asker: VfsAsker::Tool { call: EffectId(7) },
            access: access(),
            op: VfsOp::Write {
                path: "/blob.bin".to_owned(),
                contents: vec![0xff, 0x00],
            },
        }),
        Effect::Timer {
            duration: Duration::from_millis(500),
        },
    ];
    for effect in &effects {
        assert_exact_round_trip(&effect.record(), &effect.to_record().record());
    }
    let answers = [
        EffectAnswer::Chat(Ok((
            Box::new(finished_completion(
                InferenceResponse::text("test-model", "the reply").expect("valid reply"),
                "stop",
            )),
            test_dispatch_model("test-model"),
        ))),
        EffectAnswer::Chat(Err(Error::from_text(
            ErrorCode::RateLimited,
            "the model backend is limiting the request rate",
        ))),
        EffectAnswer::Render(tools_pack("Shout the value.", "shout")),
        EffectAnswer::ToolCall(Ok(ToolOutput::untrusted("<html>"))),
        EffectAnswer::Vfs(Ok(VfsOutcome::Paths(vec!["a.txt".to_owned()]))),
        EffectAnswer::VfsReceipt(Ok(VfsReceipt::Bytes(12))),
        EffectAnswer::VfsReceipt(Err(VfsError::NotFound {
            path: "/gone.md".to_owned(),
        })),
        EffectAnswer::Timer,
        EffectAnswer::Dropped,
    ];
    for answer in &answers {
        assert_exact_round_trip(&answer.record(), &answer.to_record().record());
    }
}
