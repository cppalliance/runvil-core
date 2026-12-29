//! Tests for the send record `commit` keeps: the round a send extends, how
//! many leading messages it shares with that round's request, and the
//! model the send went to.

use std::num::NonZeroU32;

use runvil_types::{InferenceRoundId, ModelDescriptor, ModelId, ThinkingSupport};

use super::request;
use crate::test_vm::TestVm;

/// The model named `name` that a send goes to.
fn model(name: &str) -> ModelDescriptor {
    ModelDescriptor::new(
        ModelId::new("test", name).expect("a valid model id"),
        "A test model",
        NonZeroU32::new(8192).expect("a non-zero context window"),
        ThinkingSupport::Never,
    )
}

#[test]
fn the_first_commit_extends_nothing() {
    let vm = TestVm::new().build();
    let list = vm.messages();
    vm.exec("context:system('s'); context:user('u')");
    assert_eq!(
        list.commit(
            InferenceRoundId::new(0),
            model("test-model"),
            &request(list)
        ),
        None
    );
}

#[test]
fn a_resend_with_no_changes_keeps_every_message() {
    let vm = TestVm::new().build();
    let list = vm.messages();
    vm.exec("context:system('s'); context:user('u')");
    let sent = request(list);
    let _ = list.commit(InferenceRoundId::new(0), model("test-model"), &sent);
    assert_eq!(
        list.commit(
            InferenceRoundId::new(1),
            model("test-model"),
            &request(list)
        ),
        Some((InferenceRoundId::new(0), 2))
    );
}

#[test]
fn private_replay_and_tool_error_status_both_change_the_request_delta() {
    use runvil_types::{BlockContent, InferenceResponse, Message, ToolReply};
    let turn: InferenceResponse = serde_json::from_str(include_str!(
        "../../../crates/runvil-types/tests/fixtures/signed-turn.json"
    ))
    .expect("signed turn");
    let vm = TestVm::new().build();
    let list = vm.messages();
    let mut messages = vec![Message::user("go")];
    messages.extend(
        turn.exchange(vec![ToolReply::text(turn.pending_calls()[0], "value")])
            .expect("complete exchange"),
    );
    assert_eq!(
        list.commit(InferenceRoundId::new(0), model("claude"), &messages),
        None
    );
    messages[1].blocks[0].replay = None;
    assert_eq!(
        list.commit(InferenceRoundId::new(1), model("claude"), &messages),
        Some((InferenceRoundId::new(0), 1))
    );
    let BlockContent::ToolReply(result) = &mut messages[2].blocks[0].kind else {
        panic!("exchange ends with a tool result");
    };
    result.is_error = true;
    assert_eq!(
        list.commit(InferenceRoundId::new(2), model("claude"), &messages),
        Some((InferenceRoundId::new(1), 2))
    );
}

#[test]
fn appends_keep_the_whole_previous_request() {
    let vm = TestVm::new().build();
    let list = vm.messages();
    vm.exec("context:system('s'); context:user('u1')");
    let _ = list.commit(
        InferenceRoundId::new(0),
        model("test-model"),
        &request(list),
    );
    vm.exec("context:assistant('a1'); context:user('u2')");
    let next = request(list);
    assert_eq!(next.len(), 4);
    assert_eq!(
        list.commit(InferenceRoundId::new(1), model("test-model"), &next),
        Some((InferenceRoundId::new(0), 2))
    );
}

#[test]
fn a_replace_in_the_middle_keeps_the_messages_before_the_first_change() {
    let vm = TestVm::new().build();
    let list = vm.messages();
    vm.exec(
        "context:system('s'); context:user('u1'); context:assistant('a1'); context:user('u2'); context:assistant('a2'); context:user('u3')",
    );
    let _ = list.commit(
        InferenceRoundId::new(0),
        model("test-model"),
        &request(list),
    );
    let mut records = list.to_records();
    records[3].content = crate::protocol::MessageContent::Text("changed".into());
    list.set_records(records.into_iter().map(std::sync::Arc::new).collect());
    assert_eq!(
        list.commit(
            InferenceRoundId::new(1),
            model("test-model"),
            &request(list)
        ),
        Some((InferenceRoundId::new(0), 3))
    );
}

#[test]
fn a_system_edit_keeps_nothing() {
    let vm = TestVm::new().build();
    let list = vm.messages();
    vm.exec("context:system('s'); context:user('u1'); context:assistant('a1'); context:user('u2')");
    let _ = list.commit(
        InferenceRoundId::new(0),
        model("test-model"),
        &request(list),
    );
    let mut records = list.to_records();
    records[0].content = crate::protocol::MessageContent::Text("other".into());
    list.set_records(records.into_iter().map(std::sync::Arc::new).collect());
    assert_eq!(
        list.commit(
            InferenceRoundId::new(1),
            model("test-model"),
            &request(list)
        ),
        Some((InferenceRoundId::new(0), 0))
    );
}

#[test]
fn removing_the_terminal_reply_keeps_all_but_the_last_message() {
    let vm = TestVm::new().build();
    let list = vm.messages();
    vm.exec("context:system('s'); context:user('u'); context:assistant('a')");
    let sent = request(list);
    assert_eq!(sent.len(), 3);
    let _ = list.commit(InferenceRoundId::new(0), model("test-model"), &sent);
    let mut records = list.to_records();
    records.pop();
    list.set_records(records.into_iter().map(std::sync::Arc::new).collect());
    assert_eq!(
        list.commit(
            InferenceRoundId::new(1),
            model("test-model"),
            &request(list)
        ),
        Some((InferenceRoundId::new(0), 2))
    );
}

#[test]
fn each_commit_records_its_round_for_the_next_one() {
    let vm = TestVm::new().build();
    let list = vm.messages();
    vm.exec("context:user('u')");
    assert_eq!(
        list.commit(
            InferenceRoundId::new(3),
            model("test-model"),
            &request(list)
        ),
        None
    );
    vm.exec("context:assistant('a'); context:user('again')");
    assert_eq!(
        list.commit(
            InferenceRoundId::new(7),
            model("test-model"),
            &request(list)
        ),
        Some((InferenceRoundId::new(3), 1))
    );
    assert_eq!(
        list.commit(
            InferenceRoundId::new(9),
            model("test-model"),
            &request(list)
        ),
        Some((InferenceRoundId::new(7), 3))
    );
}

#[test]
fn each_commit_records_the_model_its_send_went_to() {
    let vm = TestVm::new().build();
    let list = vm.messages();
    assert_eq!(
        list.last_model(),
        None,
        "a list that never sent names no model"
    );
    vm.exec("context:user('u')");
    let first = model("first-model").with_provider("acme");
    let _ = list.commit(InferenceRoundId::new(0), first.clone(), &request(list));
    assert_eq!(list.last_model(), Some(first));
    let second = model("second-model");
    let _ = list.commit(InferenceRoundId::new(1), second.clone(), &request(list));
    assert_eq!(
        list.last_model(),
        Some(second),
        "each send replaces the model of the one before"
    );
}
