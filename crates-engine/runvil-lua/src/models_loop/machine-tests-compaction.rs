//! Tests for the machine's built-in Rust compaction after an overflow:
//! summarizing through `infer`, discarding without `infer`, the uncounted
//! retry, the one compaction a round gets, and the messages a retry
//! appends, which its restore keeps.

use serde_json::json;

use super::{
    Input, answered, arrived, batch, batched, chatting, from_operator, records, reply, settle, show,
};
use crate::compactors::OverflowReason;
use crate::messages::MessageList;
use crate::models_loop::tests::round;
use crate::protocol::{ChatOutcome, ChatResult};
use crate::tests::{assistant, user};

/// The precheck's and the provider's exhaustion, as the machine raises it.
const PRECHECK: &str = "new context_exhausted|context exhausted: the request precheck overflowed \
                        the model's context window";
const PROVIDER: &str = "new context_exhausted|context exhausted: the provider rejected the \
                        request as exceeding the model's context window";

/// The round answer that overflowed for `reason`.
fn overflow(reason: OverflowReason) -> Input<&'static str> {
    answered(ChatResult {
        outcome: ChatOutcome::Overflow(reason),
        ..round()
    })
}

/// A list holding three user turns, the first long enough for a short
/// summary to shrink the total token estimate.
fn long_list() -> MessageList {
    let list = MessageList::default();
    list.push(user(&"x".repeat(400))).unwrap();
    list.push(assistant("a1")).unwrap();
    list.push(user("q2")).unwrap();
    list.push(assistant("a2")).unwrap();
    list.push(user("q3")).unwrap();
    list
}

#[test]
fn an_overflow_yields_infer_and_a_failed_infer_restores_the_list_and_raises() {
    let list = long_list();
    let before = records(&list);
    let mut machine = chatting(2, &list);
    let step = show(&machine.step(overflow(OverflowReason::Precheck)));
    assert!(
        step.starts_with("infer -|Summarize this conversation:\nuser: \""),
        "got {step}"
    );
    assert_eq!(
        show(&machine.step(Input::Summarized(Err("failure")))),
        "raise failure"
    );
    assert_eq!(records(&list), before);
}

#[test]
fn a_compaction_that_shrank_retries_without_counting_and_keeps_its_records() {
    let list = long_list();
    let mut machine = chatting(1, &list);
    assert!(
        show(&machine.step(overflow(OverflowReason::Precheck)))
            .starts_with("infer -|Summarize this conversation:\n")
    );
    assert_eq!(
        show(&machine.step(Input::Summarized(Ok("short".to_owned())))),
        "chat list -",
        "the retry is not counted against a cap of 1"
    );
    assert_eq!(
        show(&machine.step(reply("done"))),
        "return",
        "the round spent the cap, so the loop returns without the last read"
    );
    assert_eq!(
        records(&list),
        [
            "user Summary of the earlier conversation: short||",
            "user q2||",
            "assistant a2||",
            "user q3||",
            "assistant done||",
        ]
    );
}

#[test]
fn a_second_overflow_restores_the_snapshot_and_a_failed_retry_keeps_the_compaction() {
    let list = long_list();
    let before = records(&list);
    let mut machine = chatting(2, &list);
    machine.step(overflow(OverflowReason::Precheck));
    machine.step(Input::Summarized(Ok("short".to_owned())));
    assert_eq!(
        show(&machine.step(overflow(OverflowReason::Provider))),
        PROVIDER
    );
    assert_eq!(records(&list), before);

    let mut machine = chatting(2, &list);
    machine.step(overflow(OverflowReason::Provider));
    machine.step(Input::Summarized(Ok("short".to_owned())));
    assert_eq!(
        show(&machine.step(Input::Answered(Err("stopped")))),
        "raise stopped"
    );
    assert_eq!(
        records(&list),
        [
            "user Summary of the earlier conversation: short||",
            "user q2||",
            "assistant a2||",
            "user q3||",
        ],
        "a retry that fails another way keeps the compacted records"
    );
}

#[test]
fn a_retry_answered_with_tool_calls_drops_the_snapshot_so_a_later_round_compacts_again() {
    let list = long_list();
    let mut machine = chatting(3, &list);
    machine.step(overflow(OverflowReason::Precheck));
    machine.step(Input::Summarized(Ok("x".repeat(200))));
    assert_eq!(show(&machine.step(batch(&["c1"]))), "tool_calls c1@7");
    assert_eq!(show(&machine.step(batched(&["r1"]))), "chat list -");
    // Append two more user turns so the next overflow has a summarizable window again.
    list.push(user("q4")).unwrap();
    list.push(user("q5")).unwrap();
    assert!(
        show(&machine.step(overflow(OverflowReason::Provider)))
            .starts_with("infer -|Summarize this conversation:\n"),
        "the next round's overflow compacts instead of restoring"
    );
    assert_eq!(
        show(&machine.step(Input::Summarized(Ok("tiny".to_owned())))),
        "chat list -"
    );
    assert_eq!(show(&machine.step(reply("done"))), "arrivals");
    settle(&mut machine);
    assert_eq!(
        records(&list),
        [
            "user Summary of the earlier conversation: tiny||",
            "user q4||",
            "user q5||",
            "assistant done||",
        ]
    );
}

#[test]
fn a_message_a_compacted_retry_appends_survives_the_restore_of_a_second_overflow() {
    let list = long_list();
    let mut expected = records(&list);
    expected.push(from_operator("late"));
    let mut machine = chatting(2, &list);
    machine.step(overflow(OverflowReason::Precheck));
    machine.step(Input::Summarized(Ok("short".to_owned())));
    assert_eq!(show(&machine.step(arrived(&["late"]))), "chat list -");
    assert_eq!(
        show(&machine.step(overflow(OverflowReason::Provider))),
        PROVIDER,
        "the round still compacts once"
    );
    assert_eq!(
        records(&list),
        expected,
        "the restore puts back the records before the compaction and keeps the message"
    );
}

#[test]
fn a_summary_that_does_not_shrink_the_list_restores_the_snapshot_and_raises() {
    let list = long_list();
    let before = records(&list);
    let mut machine = chatting(2, &list);
    machine.step(overflow(OverflowReason::Precheck));
    assert_eq!(
        show(&machine.step(Input::Summarized(Ok("y".repeat(1_000))))),
        PRECHECK,
        "a summary larger than what it replaced fails the shrink check"
    );
    assert_eq!(records(&list), before);
}

#[test]
fn discard_only_compaction_retries_without_yielding_infer() {
    let list = MessageList::default();
    let mut discard = user(&"d".repeat(400));
    discard.meta = Some(json!({ "compact": "discard" }));
    list.push(discard).unwrap();
    list.push(user("q1")).unwrap();
    list.push(user("q2")).unwrap();

    let mut machine = chatting(1, &list);
    assert_eq!(
        show(&machine.step(overflow(OverflowReason::Precheck))),
        "chat list -",
        "discarding the oversized record retries chat directly with no infer yield"
    );
    assert_eq!(records(&list), ["user q1||", "user q2||"]);
}
