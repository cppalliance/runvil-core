//! A tool sees the outcome, while the Engine sees only a receipt. Archive
//! the observed outcome and use the Engine to derive the receipt from it.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use runvil_harness::effect::EffectAnswer;
use runvil_harness::harness::make_recorder_error;
use runvil_harness::vfs::{Entry, FileType, Stat, VfsError, VfsOutcome};
use runvil_types::Error;
use serde::Deserialize;
use serde_json::Value;

use super::failure;

type Observed = Result<VfsOutcome, VfsError>;

pub(super) fn encode(file: &Observed) -> Result<Value, Error> {
    match file {
        Ok(outcome) => {
            // Share the Engine's lossless store representation, including
            // UTF-8 or hex for bytes and signed timestamps for stat fields.
            let mut record = EffectAnswer::Vfs(Ok(outcome.clone())).record();
            record
                .as_object_mut()
                .and_then(|object| object.remove("Vfs"))
                .ok_or_else(|| make_recorder_error("invalid Engine file outcome"))
        }
        // The compact failure contains only its tag and display text.
        Err(error) => serde_json::to_value(Result::<(), _>::Err(failure::encode(error)?))
            .map_err(make_recorder_error),
    }
}

pub(super) fn decode(raw: &Value) -> Result<Observed, Error> {
    match Result::<Outcome, Value>::deserialize(raw).map_err(make_recorder_error)? {
        Ok(value) => Ok(Ok(value.rebuild()?)),
        Err(error) => Ok(Err(failure::decode(&error)?)),
    }
}

#[derive(Deserialize)]
enum Outcome {
    Unit,
    Text(String),
    Paths(Vec<String>),
    Bool(bool),
    Stat(Metadata),
    Entries(Vec<DirectoryEntry>),
    Bytes(Bytes),
}

impl Outcome {
    fn rebuild(self) -> Result<VfsOutcome, Error> {
        Ok(match self {
            Self::Unit => VfsOutcome::Unit,
            Self::Text(text) => VfsOutcome::Text(text),
            Self::Paths(paths) => VfsOutcome::Paths(paths),
            Self::Bool(exists) => VfsOutcome::Bool(exists),
            Self::Stat(stat) => VfsOutcome::Stat(stat.rebuild()?),
            Self::Entries(entries) => VfsOutcome::Entries(
                entries
                    .into_iter()
                    .map(DirectoryEntry::rebuild)
                    .collect::<Result<_, _>>()?,
            ),
            Self::Bytes(bytes) => VfsOutcome::Bytes(bytes.rebuild()?),
        })
    }
}

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum Bytes {
    Text { contents: String },
    Hex { contents_hex: String },
}

impl Bytes {
    fn rebuild(self) -> Result<Vec<u8>, Error> {
        match self {
            Self::Text { contents } => Ok(contents.into_bytes()),
            Self::Hex { contents_hex } => {
                if !contents_hex.len().is_multiple_of(2) || !contents_hex.is_ascii() {
                    return Err(make_recorder_error("invalid hex file contents"));
                }
                (0..contents_hex.len())
                    .step_by(2)
                    .map(|i| {
                        u8::from_str_radix(&contents_hex[i..i + 2], 16).map_err(make_recorder_error)
                    })
                    .collect()
            }
        }
    }
}

#[derive(Deserialize)]
struct DirectoryEntry {
    name: String,
    stat: Metadata,
    description: Option<String>,
}

impl DirectoryEntry {
    fn rebuild(self) -> Result<Entry, Error> {
        Ok(Entry::new(self.name, self.stat.rebuild()?).with_description(self.description))
    }
}

#[derive(Deserialize)]
struct Metadata {
    file_type: String,
    size: u64,
    mode: Option<u32>,
    modified: Option<Time>,
    created: Option<Time>,
}

impl Metadata {
    fn rebuild(self) -> Result<Stat, Error> {
        let kind = match self.file_type.as_str() {
            "file" => FileType::File,
            "directory" => FileType::Directory,
            "symlink" => FileType::Symlink,
            "fifo" => FileType::Fifo,
            "socket" => FileType::Socket,
            "char_device" => FileType::CharDevice,
            "block_device" => FileType::BlockDevice,
            _ => return Err(make_recorder_error("unknown recorded file type")),
        };
        Ok(Stat::new(kind, self.size)
            .with_mode(self.mode)
            .with_modified(self.modified.map(Time::rebuild).transpose()?)
            .with_created(self.created.map(Time::rebuild).transpose()?))
    }
}

#[derive(Deserialize)]
struct Time {
    secs: i64,
    nanos: u32,
}

impl Time {
    fn rebuild(self) -> Result<SystemTime, Error> {
        const SECOND: u32 = 1_000_000_000;
        if self.nanos >= SECOND {
            return Err(make_recorder_error("invalid file timestamp fraction"));
        }
        let secs = self.secs.unsigned_abs();
        let time = if self.secs >= 0 {
            UNIX_EPOCH.checked_add(Duration::new(secs, self.nanos))
        } else if self.nanos == 0 {
            UNIX_EPOCH.checked_sub(Duration::from_secs(secs))
        } else {
            UNIX_EPOCH.checked_sub(Duration::new(secs - 1, SECOND - self.nanos))
        };
        time.ok_or_else(|| make_recorder_error("out-of-range file timestamp"))
    }
}
