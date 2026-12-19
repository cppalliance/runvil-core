//! The store answer's record: each outcome's fixed run-log JSON, and a
//! failure's tag and display text.

use super::*;

#[test]
fn the_store_answer_records_byte_identical_json_for_every_outcome() {
    let unit = EffectAnswer::Vfs(Ok(VfsOutcome::Unit));
    assert_eq!(
        serde_json::to_string(&unit.record()).expect("a store answer records"),
        r#"{"Vfs":{"Ok":"Unit"}}"#
    );
    assert_eq!(answer_round_trip(&unit.to_record()), unit.to_record());

    let text = EffectAnswer::Vfs(Ok(VfsOutcome::Text("the read".to_owned())));
    assert_eq!(
        serde_json::to_string(&text.record()).expect("a store answer records"),
        r#"{"Vfs":{"Ok":{"Text":"the read"}}}"#
    );
    assert_eq!(answer_round_trip(&text.to_record()), text.to_record());

    let paths = EffectAnswer::Vfs(Ok(VfsOutcome::Paths(vec![
        "a.txt".to_owned(),
        "b.txt".to_owned(),
    ])));
    assert_eq!(
        serde_json::to_string(&paths.record()).expect("a store answer records"),
        r#"{"Vfs":{"Ok":{"Paths":["a.txt","b.txt"]}}}"#
    );
    assert_eq!(answer_round_trip(&paths.to_record()), paths.to_record());

    let flag = EffectAnswer::Vfs(Ok(VfsOutcome::Bool(true)));
    assert_eq!(
        serde_json::to_string(&flag.record()).expect("a store answer records"),
        r#"{"Vfs":{"Ok":{"Bool":true}}}"#
    );
    assert_eq!(answer_round_trip(&flag.to_record()), flag.to_record());
}

#[test]
fn a_failed_store_answer_records_the_vfs_errors_tag_and_display_text() {
    let error = VfsError::NotFound {
        path: "missing.txt".to_owned(),
    };
    let expected = error.to_string();
    assert_eq!(expected, "not found: missing.txt");
    let answer = EffectAnswer::Vfs(Err(error));
    let record = answer.to_record();
    assert_eq!(
        record,
        AnswerRecord::Vfs(Err(FailureRecord::new("not_found", expected)))
    );
    assert_eq!(
        serde_json::to_string(&answer.record()).expect("a store answer records"),
        r#"{"Vfs":{"Err":{"kind":"not_found","message":"not found: missing.txt"}}}"#
    );
    assert_eq!(answer_round_trip(&record), record);
}
