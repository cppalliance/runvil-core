//! The file operations as values: [`VfsOp`], one operation with its
//! arguments, and [`VfsOutcome`], what a performed operation returns.

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::stat::{Entry, Stat};
#[cfg(doc)]
use crate::{Access, Op, VfsError};

/// One file operation with its arguments, which [`Access::perform`] runs.
///
/// The list serves two askers. The `store` functions of a prompt's Lua
/// use the first eight operations. A tool call may ask for any operation
/// of the list, and the file functions of the C contract ask for
/// `Write`, `Append`, and the last seven.
///
/// The separate [`Op`] names only the kind of a file operation (`Read`,
/// `Write`, `Rename`, and so on), which a policy matches on and a watcher
/// is told about.
///
/// The line bounds of `Read` and `ReadNumbered` are `i64`. A negative
/// bound converts to 0 when the operation runs, so the range check
/// rejects it with the same error a zero bound produces. A positive
/// bound that `usize` cannot hold, which a 32-bit target has, counts as
/// past the last line.
///
/// The type holds only plain data, so an operation can be kept, compared,
/// and written to a record.
///
/// The enum is closed on purpose: it has no `#[non_exhaustive]`, so a
/// `match` on it names every operation and needs no wildcard arm. A new
/// operation breaks the build at each such `match`, rather than reaching
/// code that cannot perform it, record it, or pass it on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VfsOp {
    /// Creates the file at `path`, or replaces its content, with
    /// `contents`.
    Write {
        /// The path of the file.
        path: String,
        /// The bytes the file holds afterward.
        contents: Vec<u8>,
    },
    /// Adds `contents` to the end of the file at `path`, and creates the
    /// file when it is absent.
    Append {
        /// The path of the file.
        path: String,
        /// The bytes to add.
        contents: Vec<u8>,
    },
    /// Reads the file at `path` as text.
    ///
    /// With both bounds omitted, it reads the whole file verbatim, preserving
    /// any trailing newline. With `start`, it reads a 1-based inclusive range
    /// of lines and strips one trailing `\r\n` or `\n` from the selected
    /// range. An `end` given alone or a `start` below 1 fails with
    /// [`VfsError::InvalidRange`] before reading the file. A `start` past the
    /// last line reads as empty text, whatever `end` is, so `end < start` is
    /// checked only after reading the file when `start` is within the file.
    Read {
        /// The path of the file.
        path: String,
        /// The optional 1-based first line.
        start: Option<i64>,
        /// The optional 1-based last line.
        end: Option<i64>,
    },
    /// Reads like `Read` and prefixes each line with its line number in
    /// the file. The bounds and validation order work the same way; every
    /// line has one trailing `\r\n` or `\n` stripped before joining with `\n`.
    ReadNumbered {
        /// The path of the file.
        path: String,
        /// The optional 1-based first line.
        start: Option<i64>,
        /// The optional 1-based last line.
        end: Option<i64>,
    },
    /// Replaces `old` with `new` in the file at `path`.
    StrReplace {
        /// The path of the file.
        path: String,
        /// The anchor text, which must occur exactly once.
        old: String,
        /// The replacement text.
        new: String,
    },
    /// Removes the file or empty directory at `path`, and succeeds when
    /// the path is absent. A directory that still holds entries is
    /// refused.
    Delete {
        /// The path to remove.
        path: String,
    },
    /// Lists the paths that match `pattern`.
    Glob {
        /// The glob pattern.
        pattern: String,
    },
    /// Reports whether anything exists at `path`.
    Exists {
        /// The path to test.
        path: String,
    },
    /// Returns the type and the length of what `path` names.
    Stat {
        /// The path to describe.
        path: String,
    },
    /// Lists the entries of the directory at `path`.
    List {
        /// The path of the directory.
        path: String,
    },
    /// Reads up to `len` bytes of the file at `path`, from the byte
    /// `offset` on.
    ReadRange {
        /// The path of the file.
        path: String,
        /// The byte the read starts at.
        offset: u64,
        /// The most bytes the read returns.
        len: u64,
    },
    /// Creates the directory at `path`.
    Mkdir {
        /// The path of the directory.
        path: String,
        /// Whether to create the missing parent directories too.
        recursive: bool,
    },
    /// Removes the file or directory at `path`, and fails with
    /// [`VfsError::NotFound`] when the path is absent.
    Remove {
        /// The path to remove.
        path: String,
        /// Whether to remove a directory that holds entries, with
        /// everything under it.
        recursive: bool,
    },
    /// Moves the file or directory at `from` to `to`.
    Rename {
        /// The path to move.
        from: String,
        /// The path it moves to.
        to: String,
    },
    /// Copies the file at `from` to `to`.
    Copy {
        /// The path of the file to copy.
        from: String,
        /// The path of the copy.
        to: String,
    },
}

/// What one performed [`VfsOp`] returns.
///
/// Closed on purpose, like [`VfsOp`]: a new outcome breaks the build at
/// each `match` that names every outcome, rather than reaching code that
/// has no record form for it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum VfsOutcome {
    /// The operation succeeded and returns nothing: a write, an append, a
    /// replacement, a delete, a directory creation, a removal, a rename,
    /// or a copy.
    Unit,
    /// The text of a `Read` or a `ReadNumbered`: the whole file, or the
    /// requested range of lines.
    Text(String),
    /// The paths that match the pattern of a `Glob`, in sorted order.
    Paths(Vec<String>),
    /// Whether the path of an `Exists` exists.
    Bool(bool),
    /// The metadata of the path of a `Stat`.
    Stat(Stat),
    /// The entries of the directory of a `List`.
    Entries(Vec<Entry>),
    /// The bytes of a `ReadRange`.
    #[serde(with = "bytes_obj")]
    Bytes(Vec<u8>),
}

/// Encodes `Write`/`Append` and `Bytes` payloads as UTF-8 `contents` when
/// valid UTF-8, or lowercase hexadecimal `contents_hex` otherwise.
fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(HEX[usize::from(byte >> 4)] as char);
        out.push(HEX[usize::from(byte & 0x0f)] as char);
    }
    out
}

fn hex_decode<E: serde::de::Error>(hex: &str) -> Result<Vec<u8>, E> {
    if !hex.len().is_multiple_of(2) || !hex.bytes().all(|digit| digit.is_ascii_hexdigit()) {
        return Err(E::custom("invalid hex file contents"));
    }
    (0..hex.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&hex[at..at + 2], 16).map_err(E::custom))
        .collect()
}

struct WriteBodyRef<'a> {
    path: &'a str,
    contents: &'a [u8],
}

impl Serialize for WriteBodyRef<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct as _;

        let mut body = serializer.serialize_struct("WriteBody", 2)?;
        body.serialize_field("path", self.path)?;
        if let Ok(text) = std::str::from_utf8(self.contents) {
            body.serialize_field("contents", text)?;
        } else {
            body.serialize_field("contents_hex", &hex_encode(self.contents))?;
        }
        body.end()
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawWriteBody {
    path: String,
    contents: Option<String>,
    contents_hex: Option<String>,
}

impl RawWriteBody {
    fn into_parts<E: serde::de::Error>(self) -> Result<(String, Vec<u8>), E> {
        let bytes = match (self.contents, self.contents_hex) {
            (Some(text), None) => text.into_bytes(),
            (None, Some(hex)) => hex_decode(&hex)?,
            _ => {
                return Err(E::custom(
                    "expected exactly one of contents or contents_hex",
                ));
            }
        };
        Ok((self.path, bytes))
    }
}

impl Serialize for VfsOp {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        enum VfsOpRef<'a> {
            Write(WriteBodyRef<'a>),
            Append(WriteBodyRef<'a>),
            Read {
                path: &'a str,
                start: Option<i64>,
                end: Option<i64>,
            },
            ReadNumbered {
                path: &'a str,
                start: Option<i64>,
                end: Option<i64>,
            },
            StrReplace {
                path: &'a str,
                old: &'a str,
                new: &'a str,
            },
            Delete {
                path: &'a str,
            },
            Glob {
                pattern: &'a str,
            },
            Exists {
                path: &'a str,
            },
            Stat {
                path: &'a str,
            },
            List {
                path: &'a str,
            },
            ReadRange {
                path: &'a str,
                offset: u64,
                len: u64,
            },
            Mkdir {
                path: &'a str,
                recursive: bool,
            },
            Remove {
                path: &'a str,
                recursive: bool,
            },
            Rename {
                from: &'a str,
                to: &'a str,
            },
            Copy {
                from: &'a str,
                to: &'a str,
            },
        }

        let wire = match self {
            Self::Write { path, contents } => VfsOpRef::Write(WriteBodyRef { path, contents }),
            Self::Append { path, contents } => VfsOpRef::Append(WriteBodyRef { path, contents }),
            Self::Read { path, start, end } => VfsOpRef::Read {
                path,
                start: *start,
                end: *end,
            },
            Self::ReadNumbered { path, start, end } => VfsOpRef::ReadNumbered {
                path,
                start: *start,
                end: *end,
            },
            Self::StrReplace { path, old, new } => VfsOpRef::StrReplace { path, old, new },
            Self::Delete { path } => VfsOpRef::Delete { path },
            Self::Glob { pattern } => VfsOpRef::Glob { pattern },
            Self::Exists { path } => VfsOpRef::Exists { path },
            Self::Stat { path } => VfsOpRef::Stat { path },
            Self::List { path } => VfsOpRef::List { path },
            Self::ReadRange { path, offset, len } => VfsOpRef::ReadRange {
                path,
                offset: *offset,
                len: *len,
            },
            Self::Mkdir { path, recursive } => VfsOpRef::Mkdir {
                path,
                recursive: *recursive,
            },
            Self::Remove { path, recursive } => VfsOpRef::Remove {
                path,
                recursive: *recursive,
            },
            Self::Rename { from, to } => VfsOpRef::Rename { from, to },
            Self::Copy { from, to } => VfsOpRef::Copy { from, to },
        };
        wire.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for VfsOp {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        enum VfsOpWire {
            Write(RawWriteBody),
            Append(RawWriteBody),
            Read {
                path: String,
                start: Option<i64>,
                end: Option<i64>,
            },
            ReadNumbered {
                path: String,
                start: Option<i64>,
                end: Option<i64>,
            },
            StrReplace {
                path: String,
                old: String,
                new: String,
            },
            Delete {
                path: String,
            },
            Glob {
                pattern: String,
            },
            Exists {
                path: String,
            },
            Stat {
                path: String,
            },
            List {
                path: String,
            },
            ReadRange {
                path: String,
                offset: u64,
                len: u64,
            },
            Mkdir {
                path: String,
                recursive: bool,
            },
            Remove {
                path: String,
                recursive: bool,
            },
            Rename {
                from: String,
                to: String,
            },
            Copy {
                from: String,
                to: String,
            },
        }

        Ok(match VfsOpWire::deserialize(deserializer)? {
            VfsOpWire::Write(body) => {
                let (path, contents) = body.into_parts()?;
                Self::Write { path, contents }
            }
            VfsOpWire::Append(body) => {
                let (path, contents) = body.into_parts()?;
                Self::Append { path, contents }
            }
            VfsOpWire::Read { path, start, end } => Self::Read { path, start, end },
            VfsOpWire::ReadNumbered { path, start, end } => Self::ReadNumbered { path, start, end },
            VfsOpWire::StrReplace { path, old, new } => Self::StrReplace { path, old, new },
            VfsOpWire::Delete { path } => Self::Delete { path },
            VfsOpWire::Glob { pattern } => Self::Glob { pattern },
            VfsOpWire::Exists { path } => Self::Exists { path },
            VfsOpWire::Stat { path } => Self::Stat { path },
            VfsOpWire::List { path } => Self::List { path },
            VfsOpWire::ReadRange { path, offset, len } => Self::ReadRange { path, offset, len },
            VfsOpWire::Mkdir { path, recursive } => Self::Mkdir { path, recursive },
            VfsOpWire::Remove { path, recursive } => Self::Remove { path, recursive },
            VfsOpWire::Rename { from, to } => Self::Rename { from, to },
            VfsOpWire::Copy { from, to } => Self::Copy { from, to },
        })
    }
}

mod bytes_obj {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    use super::{hex_decode, hex_encode};

    #[derive(Serialize)]
    #[serde(untagged)]
    enum BytesRef<'a> {
        Text { contents: &'a str },
        Hex { contents_hex: String },
    }

    #[derive(Deserialize)]
    #[serde(untagged, deny_unknown_fields)]
    enum BytesWire {
        Text { contents: String },
        Hex { contents_hex: String },
    }

    pub(super) fn serialize<S: Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        let wire = if let Ok(text) = std::str::from_utf8(bytes) {
            BytesRef::Text { contents: text }
        } else {
            BytesRef::Hex {
                contents_hex: hex_encode(bytes),
            }
        };
        wire.serialize(serializer)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Vec<u8>, D::Error> {
        match BytesWire::deserialize(deserializer)? {
            BytesWire::Text { contents } => Ok(contents.into_bytes()),
            BytesWire::Hex { contents_hex } => hex_decode(&contents_hex),
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{VfsOp, VfsOutcome};
    use crate::stat::{Entry, FileType, Stat};

    #[test]
    fn vfs_op_and_outcome_round_trip_text_binary_and_reject_bad_bytes() {
        let ops = [
            VfsOp::Write {
                path: "a.txt".to_owned(),
                contents: b"hello".to_vec(),
            },
            VfsOp::Append {
                path: "b.bin".to_owned(),
                contents: vec![0xff, 0x00, 0x0a],
            },
            VfsOp::Read {
                path: "a.txt".to_owned(),
                start: Some(2),
                end: None,
            },
            VfsOp::ReadNumbered {
                path: "a.txt".to_owned(),
                start: None,
                end: None,
            },
            VfsOp::StrReplace {
                path: "a.txt".to_owned(),
                old: "old".to_owned(),
                new: "new".to_owned(),
            },
            VfsOp::Delete {
                path: "a.txt".to_owned(),
            },
            VfsOp::Glob {
                pattern: "*.md".to_owned(),
            },
            VfsOp::Exists {
                path: "a.txt".to_owned(),
            },
            VfsOp::Stat {
                path: "a.txt".to_owned(),
            },
            VfsOp::List {
                path: "/".to_owned(),
            },
            VfsOp::ReadRange {
                path: "a.txt".to_owned(),
                offset: 4,
                len: 8,
            },
            VfsOp::Mkdir {
                path: "dir".to_owned(),
                recursive: true,
            },
            VfsOp::Remove {
                path: "dir".to_owned(),
                recursive: false,
            },
            VfsOp::Rename {
                from: "a.txt".to_owned(),
                to: "b.txt".to_owned(),
            },
            VfsOp::Copy {
                from: "b.txt".to_owned(),
                to: "c.txt".to_owned(),
            },
        ];
        for op in ops {
            let raw = serde_json::to_value(&op).unwrap();
            assert_eq!(serde_json::from_value::<VfsOp>(raw).unwrap(), op);
        }
        assert!(
            serde_json::from_value::<VfsOp>(
                json!({"Write": {"path": "a", "contents": "x", "contents_hex": "78"}})
            )
            .is_err()
        );
        assert!(serde_json::from_value::<VfsOp>(json!({"Write": {"path": "a"}})).is_err());
        assert!(
            serde_json::from_value::<VfsOp>(json!({"Write": {"path": "a", "contents_hex": "+a"}}))
                .is_err()
        );
        assert!(
            serde_json::from_value::<VfsOp>(json!({"Exists": {"path": "a", "extra": true}}))
                .is_err()
        );

        let outcomes = [
            VfsOutcome::Unit,
            VfsOutcome::Text("hi".to_owned()),
            VfsOutcome::Paths(vec!["/a".to_owned()]),
            VfsOutcome::Bool(true),
            VfsOutcome::Stat(Stat::new(FileType::File, 4)),
            VfsOutcome::Entries(vec![Entry::new("a", Stat::new(FileType::File, 4))]),
            VfsOutcome::Bytes(b"utf8".to_vec()),
            VfsOutcome::Bytes(vec![0xff, 0x01]),
        ];
        for outcome in outcomes {
            let raw = serde_json::to_value(&outcome).unwrap();
            assert_eq!(serde_json::from_value::<VfsOutcome>(raw).unwrap(), outcome);
        }
        assert!(
            serde_json::from_value::<VfsOutcome>(
                json!({"Bytes": {"contents": "a", "contents_hex": "61"}})
            )
            .is_err()
        );
        assert!(
            serde_json::from_value::<VfsOutcome>(json!({"Bytes": {"contents_hex": "f"}})).is_err()
        );
    }
}
