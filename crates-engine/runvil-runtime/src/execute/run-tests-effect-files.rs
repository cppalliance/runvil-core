//! The records of a file operation that a tool call asked for: the
//! effect's record names the call by its effect id where a `store` call's
//! names its store, the answer's record holds the receipt of the outcome
//! and never the content, and a receipt is the count of an outcome's
//! bytes, entries, or paths.

use std::time::UNIX_EPOCH;

use runvil_vfs::{Entry, FileType, Stat};

use super::*;

/// A fresh access over an empty memory filesystem.
fn access() -> Arc<Access> {
    Arc::new(
        runvil_vfs::VfsRef::default()
            .acquire(runvil_vfs::Origin::new("effect record fixture"))
            .expect("the stock backend acquires"),
    )
}

#[test]
fn a_tools_file_effect_records_its_call_where_a_store_call_records_its_store() {
    let op = || VfsOp::Write {
        path: "note.md".to_owned(),
        contents: b"hello".to_vec(),
    };
    let asked_by_a_tool = Effect::Vfs(VfsRequest {
        asker: VfsAsker::Tool { call: EffectId(7) },
        access: access(),
        op: op(),
    });
    assert_eq!(
        serde_json::to_string(&asked_by_a_tool.record()).expect("a record serializes"),
        r#"{"Vfs":{"call":7,"op":{"Write":{"contents":"hello","path":"note.md"}}}}"#
    );
    let asked_by_lua = Effect::Vfs(VfsRequest {
        asker: VfsAsker::Lua {
            store: ChainId::root(),
        },
        access: access(),
        op: op(),
    });
    assert_eq!(
        asked_by_lua.record(),
        json!({
            "Vfs": {
                "store": "0",
                "op": { "Write": { "path": "note.md", "contents": "hello" } }
            }
        })
    );
    for effect in [asked_by_a_tool, asked_by_lua] {
        let record = effect.to_record();
        assert_eq!(round_trip(&record), record);
    }
}

#[test]
fn a_receipt_answer_records_the_receipt_and_never_the_content() {
    let stat = Stat::new(FileType::File, 3);
    let cases = [
        (VfsReceipt::Done, json!({"VfsReceipt":{"Ok":"Done"}})),
        (
            VfsReceipt::Bytes(12),
            json!({"VfsReceipt":{"Ok":{"Bytes":12}}}),
        ),
        (
            VfsReceipt::Count(3),
            json!({"VfsReceipt":{"Ok":{"Count":3}}}),
        ),
        (
            VfsReceipt::Bool(true),
            json!({"VfsReceipt":{"Ok":{"Bool":true}}}),
        ),
        (
            VfsReceipt::Stat(stat),
            json!({"VfsReceipt":{"Ok":{"Stat":{"file_type":"file","size":3,"mode":null,"modified":null,"created":null}}}}),
        ),
    ];
    for (receipt, expected) in cases {
        let answer = EffectAnswer::VfsReceipt(Ok(receipt));
        let record = answer.to_record();
        assert_eq!(answer.record(), expected);
        assert_eq!(answer_round_trip(&record), record);
    }
}

#[test]
fn a_failed_receipt_answer_records_the_vfs_errors_tag_and_display_text() {
    let error = VfsError::NotFound {
        path: "/gone.md".to_owned(),
    };
    let answer = EffectAnswer::VfsReceipt(Err(error));
    let record = answer.to_record();
    assert_eq!(
        serde_json::to_string(&answer.record()).expect("a receipt answer records"),
        r#"{"VfsReceipt":{"Err":{"kind":"not_found","message":"not found: /gone.md"}}}"#
    );
    assert_eq!(answer_round_trip(&record), record);
}

#[test]
fn a_receipt_is_the_outcome_with_a_count_in_place_of_its_content() {
    let stat = Stat::new(FileType::Directory, 0);
    let entries = vec![
        Entry::new("a.md", Stat::new(FileType::File, 1)),
        Entry::new("b.md", Stat::new(FileType::File, 2)),
    ];
    let cases = [
        (VfsOutcome::Unit, VfsReceipt::Done),
        (
            VfsOutcome::Text("h\u{e9}llo".to_owned()),
            VfsReceipt::Bytes(6),
        ),
        (
            VfsOutcome::Bytes(vec![0xff, 0x00, 0x01]),
            VfsReceipt::Bytes(3),
        ),
        (
            VfsOutcome::Paths(vec!["a.md".to_owned(), "b.md".to_owned()]),
            VfsReceipt::Count(2),
        ),
        (VfsOutcome::Entries(entries), VfsReceipt::Count(2)),
        (VfsOutcome::Bool(false), VfsReceipt::Bool(false)),
        (VfsOutcome::Stat(stat.clone()), VfsReceipt::Stat(stat)),
    ];
    for (outcome, receipt) in cases {
        assert_eq!(VfsReceipt::of(&outcome), receipt, "{outcome:?}");
    }
}

#[test]
fn each_operation_and_outcome_records_its_expected_wire_json() {
    let path = || "a.md".to_owned();
    let op_cases = [
        (
            VfsOp::Write {
                path: path(),
                contents: b"hello".to_vec(),
            },
            json!({"Write":{"path":"a.md","contents":"hello"}}),
        ),
        (
            VfsOp::Write {
                path: "blob.bin".to_owned(),
                contents: vec![0xff, 0x00, 0x0a, b'a'],
            },
            json!({"Write":{"path":"blob.bin","contents_hex":"ff000a61"}}),
        ),
        (
            VfsOp::Append {
                path: "blob.bin".to_owned(),
                contents: vec![0x80],
            },
            json!({"Append":{"path":"blob.bin","contents_hex":"80"}}),
        ),
        (
            VfsOp::Read {
                path: path(),
                start: Some(2),
                end: None,
            },
            json!({"Read":{"path":"a.md","start":2,"end":null}}),
        ),
        (
            VfsOp::ReadNumbered {
                path: path(),
                start: None,
                end: None,
            },
            json!({"ReadNumbered":{"path":"a.md","start":null,"end":null}}),
        ),
        (
            VfsOp::StrReplace {
                path: path(),
                old: "one".to_owned(),
                new: "two".to_owned(),
            },
            json!({"StrReplace":{"path":"a.md","old":"one","new":"two"}}),
        ),
        (
            VfsOp::Delete { path: path() },
            json!({"Delete":{"path":"a.md"}}),
        ),
        (
            VfsOp::Glob {
                pattern: "*.md".to_owned(),
            },
            json!({"Glob":{"pattern":"*.md"}}),
        ),
        (
            VfsOp::Exists { path: path() },
            json!({"Exists":{"path":"a.md"}}),
        ),
        (
            VfsOp::Stat { path: path() },
            json!({"Stat":{"path":"a.md"}}),
        ),
        (
            VfsOp::List {
                path: "docs".to_owned(),
            },
            json!({"List":{"path":"docs"}}),
        ),
        (
            VfsOp::ReadRange {
                path: path(),
                offset: 4,
                len: u64::MAX,
            },
            json!({"ReadRange":{"path":"a.md","offset":4,"len":u64::MAX}}),
        ),
        (
            VfsOp::Mkdir {
                path: "docs".to_owned(),
                recursive: true,
            },
            json!({"Mkdir":{"path":"docs","recursive":true}}),
        ),
        (
            VfsOp::Remove {
                path: "docs".to_owned(),
                recursive: false,
            },
            json!({"Remove":{"path":"docs","recursive":false}}),
        ),
        (
            VfsOp::Rename {
                from: path(),
                to: "b.md".to_owned(),
            },
            json!({"Rename":{"from":"a.md","to":"b.md"}}),
        ),
        (
            VfsOp::Copy {
                from: path(),
                to: "b.md".to_owned(),
            },
            json!({"Copy":{"from":"a.md","to":"b.md"}}),
        ),
    ];
    for (op, expected) in op_cases {
        assert_eq!(serde_json::to_value(&op).expect("op serializes"), expected);
    }

    let stat = Stat::new(FileType::Symlink, 9)
        .with_mode(Some(0o755))
        .with_modified(Some(UNIX_EPOCH + Duration::from_millis(1500)))
        .with_created(Some(UNIX_EPOCH - Duration::from_millis(1500)));
    assert_eq!(
        serde_json::to_value(VfsOutcome::Stat(stat)).expect("outcome serializes"),
        json!({
            "Stat": {
                "file_type": "symlink",
                "size": 9,
                "mode": 493,
                "modified": { "secs": 1, "nanos": 500_000_000 },
                "created": { "secs": -2, "nanos": 500_000_000 },
            }
        })
    );
}
