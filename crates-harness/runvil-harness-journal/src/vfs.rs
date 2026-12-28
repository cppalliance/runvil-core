use serde_json::Value;

const READS: [&str; 7] = [
    "Read",
    "ReadNumbered",
    "ReadRange",
    "Glob",
    "Exists",
    "Stat",
    "List",
];

pub(crate) fn is_read(record: &Value) -> bool {
    record
        .as_object()
        .and_then(|op| op.keys().next())
        .is_some_and(|kind| READS.contains(&kind.as_str()))
}

#[cfg(test)]
mod tests {
    use runvil_harness::vfs::VfsOp;
    use serde::Deserialize;
    use serde_json::json;

    #[test]
    fn every_recorded_operation_reads_back_as_the_one_the_tool_asked_for() {
        let path = || "/notes/a.md".to_owned();
        let cases = [
            (
                json!({ "Write": { "path": "/notes/a.md", "contents": "ship" } }),
                Some(VfsOp::Write {
                    path: path(),
                    contents: Vec::from(*b"ship"),
                }),
            ),
            (
                json!({ "Append": { "path": "/notes/a.md", "contents_hex": "ff00" } }),
                Some(VfsOp::Append {
                    path: path(),
                    contents: Vec::from([0xff, 0x00]),
                }),
            ),
            (
                json!({ "Read": { "path": "/notes/a.md", "start": 2, "end": null } }),
                Some(VfsOp::Read {
                    path: path(),
                    start: Some(2),
                    end: None,
                }),
            ),
            (
                json!({ "ReadNumbered": { "path": "/notes/a.md", "start": null, "end": -1 } }),
                Some(VfsOp::ReadNumbered {
                    path: path(),
                    start: None,
                    end: Some(-1),
                }),
            ),
            (
                json!({ "StrReplace": { "path": "/notes/a.md", "old": "Friday", "new": "Monday" } }),
                Some(VfsOp::StrReplace {
                    path: path(),
                    old: "Friday".to_owned(),
                    new: "Monday".to_owned(),
                }),
            ),
            (
                json!({ "Delete": { "path": "/notes/a.md" } }),
                Some(VfsOp::Delete { path: path() }),
            ),
            (
                json!({ "Glob": { "pattern": "/notes/*.md" } }),
                Some(VfsOp::Glob {
                    pattern: "/notes/*.md".to_owned(),
                }),
            ),
            (
                json!({ "Exists": { "path": "/notes/a.md" } }),
                Some(VfsOp::Exists { path: path() }),
            ),
            (
                json!({ "Stat": { "path": "/notes/a.md" } }),
                Some(VfsOp::Stat { path: path() }),
            ),
            (
                json!({ "List": { "path": "/notes/a.md" } }),
                Some(VfsOp::List { path: path() }),
            ),
            (
                json!({ "ReadRange": { "path": "/notes/a.md", "offset": 4, "len": 16 } }),
                Some(VfsOp::ReadRange {
                    path: path(),
                    offset: 4,
                    len: 16,
                }),
            ),
            (
                json!({ "Mkdir": { "path": "/notes/a.md", "recursive": true } }),
                Some(VfsOp::Mkdir {
                    path: path(),
                    recursive: true,
                }),
            ),
            (
                json!({ "Remove": { "path": "/notes/a.md", "recursive": false } }),
                Some(VfsOp::Remove {
                    path: path(),
                    recursive: false,
                }),
            ),
            (
                json!({ "Rename": { "from": "/notes/a.md", "to": "/b.md" } }),
                Some(VfsOp::Rename {
                    from: path(),
                    to: "/b.md".to_owned(),
                }),
            ),
            (
                json!({ "Copy": { "from": "/notes/a.md", "to": "/b.md" } }),
                Some(VfsOp::Copy {
                    from: path(),
                    to: "/b.md".to_owned(),
                }),
            ),
            (json!({ "Shred": { "path": "/notes/a.md" } }), None),
            (
                json!({ "Append": { "path": "/notes/a.md", "contents_hex": "f" } }),
                None,
            ),
            (
                json!({ "Exists": { "path": "/notes/a.md" }, "Stat": { "path": "/notes/a.md" } }),
                None,
            ),
        ];
        for (record, expected) in cases {
            assert_eq!(VfsOp::deserialize(&record).ok(), expected, "{record}");
        }
    }
}
