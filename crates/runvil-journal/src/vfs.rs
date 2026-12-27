use runvil_harness::vfs::VfsOp;
use serde_json::{Map, Value};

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

pub(crate) fn op(record: &Value) -> Option<VfsOp> {
    let mut entries = record.as_object()?.iter();
    let (name, fields) = entries.next()?;
    if entries.next().is_some() {
        return None;
    }
    let fields = fields.as_object()?;
    let text = |field: &str| fields.get(field)?.as_str().map(str::to_owned);
    let line = |field: &str| match fields.get(field)? {
        Value::Null => Some(None),
        value => value.as_i64().map(Some),
    };
    let size = |field: &str| fields.get(field)?.as_u64();
    let flag = |field: &str| fields.get(field)?.as_bool();
    Some(match name.as_str() {
        "Write" => VfsOp::Write {
            path: text("path")?,
            contents: contents(fields)?,
        },
        "Append" => VfsOp::Append {
            path: text("path")?,
            contents: contents(fields)?,
        },
        "Read" => VfsOp::Read {
            path: text("path")?,
            start: line("start")?,
            end: line("end")?,
        },
        "ReadNumbered" => VfsOp::ReadNumbered {
            path: text("path")?,
            start: line("start")?,
            end: line("end")?,
        },
        "StrReplace" => VfsOp::StrReplace {
            path: text("path")?,
            old: text("old")?,
            new: text("new")?,
        },
        "Delete" => VfsOp::Delete {
            path: text("path")?,
        },
        "Glob" => VfsOp::Glob {
            pattern: text("pattern")?,
        },
        "Exists" => VfsOp::Exists {
            path: text("path")?,
        },
        "Stat" => VfsOp::Stat {
            path: text("path")?,
        },
        "List" => VfsOp::List {
            path: text("path")?,
        },
        "ReadRange" => VfsOp::ReadRange {
            path: text("path")?,
            offset: size("offset")?,
            len: size("len")?,
        },
        "Mkdir" => VfsOp::Mkdir {
            path: text("path")?,
            recursive: flag("recursive")?,
        },
        "Remove" => VfsOp::Remove {
            path: text("path")?,
            recursive: flag("recursive")?,
        },
        "Rename" => VfsOp::Rename {
            from: text("from")?,
            to: text("to")?,
        },
        "Copy" => VfsOp::Copy {
            from: text("from")?,
            to: text("to")?,
        },
        _ => return None,
    })
}

fn contents(fields: &Map<String, Value>) -> Option<Vec<u8>> {
    if let Some(text) = fields.get("contents") {
        return text.as_str().map(|text| Vec::from(text.as_bytes()));
    }
    let hex = fields.get("contents_hex")?.as_str()?;
    if !hex.len().is_multiple_of(2) || !hex.bytes().all(|digit| digit.is_ascii_hexdigit()) {
        return None;
    }
    (0..hex.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&hex[at..at + 2], 16).ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use runvil_harness::vfs::VfsOp;
    use serde_json::json;

    use super::op;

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
            assert_eq!(op(&record), expected, "{record}");
        }
    }
}
