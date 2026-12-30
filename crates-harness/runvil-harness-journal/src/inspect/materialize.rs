//! Apply confirmed mutations in answer order, entirely on private memory mounts.

use std::collections::{BTreeMap, BTreeSet, HashMap, btree_map::Entry};

use runvil_harness::harness::{Record, RecordKind};
use runvil_harness::vfs::{Access, Origin, VfsError, VfsOp, VfsRef, validate_store_path};
use serde::Deserialize;
use serde_json::Value;

use super::MaterializedFiles;
use crate::error::JournalError;
use crate::vfs;

struct Request {
    store: Option<String>,
    op: VfsOp,
    read: bool,
}

#[derive(Default)]
pub(crate) struct Materializer {
    pending: HashMap<(String, u32, Option<u64>), Request>,
    stores: BTreeMap<String, Access>,
    tools: ToolEvidence,
}

impl Materializer {
    pub(crate) fn push(&mut self, record: &Record) -> Result<(), JournalError> {
        let key = || (record.task_id.clone(), record.task_seq, record.effect_id);
        let invalid = || {
            JournalError::Corrupt(format!(
                "inconsistent file record at task {} sequence {}",
                record.task_id, record.task_seq
            ))
        };
        let file = record.payload.get("Vfs");
        match record.kind {
            RecordKind::Event => {}
            RecordKind::Effect => {
                let Some(file) = file else { return Ok(()) };
                let store = match (file.get("store"), file.get("call")) {
                    (Some(Value::String(chain)), None) if !chain.is_empty() => Some(chain.clone()),
                    (None, Some(call)) if call.is_u64() => None,
                    _ => return Err(invalid()),
                };
                let op = file.get("op").ok_or_else(invalid)?;
                let request = Request {
                    store,
                    op: VfsOp::deserialize(op).map_err(|_| invalid())?,
                    read: vfs::is_read(op),
                };
                if self.pending.insert(key(), request).is_some() {
                    return Err(invalid());
                }
            }
            RecordKind::Answer => {
                let receipt = record.payload.get("VfsReceipt");
                let Some(request) = self.pending.remove(&key()) else {
                    return if file.is_some() || receipt.is_some() {
                        Err(invalid())
                    } else {
                        Ok(())
                    };
                };
                if record.payload == "Dropped" {
                    return Ok(());
                }
                let (result, success) = match (&request.store, file, receipt) {
                    (Some(_), Some(result), None) => (result, "Unit"),
                    (None, None, Some(result)) => (result, "Done"),
                    _ => return Err(invalid()),
                };
                match (result.get("Ok"), result.get("Err")) {
                    (None, Some(_)) => return Ok(()),
                    (Some(_), None) if request.read => return Ok(()),
                    (Some(tag), None) if tag == success => {}
                    _ => return Err(invalid()),
                }
                if let Some(chain) = request.store {
                    let access = match self.stores.entry(chain) {
                        Entry::Occupied(entry) => entry.into_mut(),
                        Entry::Vacant(entry) => entry.insert(memory()?),
                    };
                    // Store paths are stricter than ordinary VFS paths. Reject
                    // malformed successes instead of normalizing them elsewhere.
                    match &request.op {
                        VfsOp::Write { path, .. }
                        | VfsOp::Append { path, .. }
                        | VfsOp::StrReplace { path, .. }
                        | VfsOp::Delete { path } => {
                            validate_store_path(path).map_err(reconstruction)?;
                        }
                        _ => return Err(invalid()),
                    }
                    access.perform(&request.op).map_err(reconstruction)?;
                } else {
                    self.tools.apply(request.op)?;
                }
            }
        }
        Ok(())
    }

    pub(crate) fn finish(self) -> Result<(MaterializedFiles, BTreeSet<String>), JournalError> {
        let mut files = MaterializedFiles::default();
        for (chain, access) in self.stores {
            let entries = collect_files(&access)?;
            if !entries.is_empty() {
                files.stores.insert(chain, entries);
            }
        }
        let mut unavailable = BTreeSet::new();
        for (path, file) in self.tools.entries {
            match file {
                Evidence::Exact(bytes) => {
                    files.vfs.insert(path, bytes);
                }
                Evidence::Unknown => {
                    unavailable.insert(path);
                }
                Evidence::Removed | Evidence::Directory => {}
            }
        }
        Ok((files, unavailable))
    }
}

fn memory() -> Result<Access, JournalError> {
    VfsRef::default()
        .acquire(Origin::new("runvil-harness-journal::materialize"))
        .map_err(reconstruction)
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "Result::map_err passes the VFS error by value"
)]
fn reconstruction(error: VfsError) -> JournalError {
    JournalError::Corrupt(format!("file reconstruction failed: {}", error.tag()))
}

fn collect_files(access: &Access) -> Result<BTreeMap<String, Vec<u8>>, JournalError> {
    let mut files = BTreeMap::new();
    // Each directory listing scans the whole memory store. Access filters the
    // backend's glob matches to files and returns relative paths for "**".
    for path in access.glob("**").map_err(reconstruction)? {
        let bytes = access.read(&path).map_err(reconstruction)?;
        files.insert(path, bytes);
    }
    Ok(files)
}

/// A tool's workdir can contain files that predate the run, or change between
/// calls. Track what the successful receipts establish, without treating the
/// evidence as a complete filesystem on which those calls must succeed again.
#[derive(Default)]
struct ToolEvidence {
    entries: BTreeMap<String, Evidence>,
}

enum Evidence {
    Exact(Vec<u8>),
    Unknown,
    Removed,
    Directory,
}

impl ToolEvidence {
    fn apply(&mut self, op: VfsOp) -> Result<(), JournalError> {
        match op {
            VfsOp::Write { path, contents } => {
                self.set(tool_key(&path)?, Evidence::Exact(contents));
            }
            VfsOp::Append { path, contents } => {
                let key = tool_key(&path)?;
                match self.entries.get_mut(&key) {
                    Some(Evidence::Exact(bytes)) => bytes.extend(contents),
                    Some(Evidence::Removed) => self.set(key, Evidence::Exact(contents)),
                    _ => self.set(key, Evidence::Unknown),
                }
            }
            VfsOp::StrReplace { path, old, new } => {
                let key = tool_key(&path)?;
                // A successful replacement with a missing or ambiguous anchor
                // proves the previous workdir evidence was stale.
                let updated = match self.entries.get(&key) {
                    Some(Evidence::Exact(bytes)) => std::str::from_utf8(bytes)
                        .ok()
                        .filter(|text| !old.is_empty() && text.matches(&old).count() == 1)
                        .map(|text| text.replacen(&old, &new, 1).into_bytes()),
                    _ => None,
                };
                self.set(key, updated.map_or(Evidence::Unknown, Evidence::Exact));
            }
            VfsOp::Delete { path } | VfsOp::Remove { path, .. } => {
                self.set(tool_key(&path)?, Evidence::Removed);
            }
            VfsOp::Mkdir { path, .. } => {
                self.set(tool_key(&path)?, Evidence::Directory);
            }
            VfsOp::Copy { from, to } => {
                let file = match self.entries.get(&tool_key(&from)?) {
                    Some(Evidence::Exact(bytes)) => Evidence::Exact(bytes.clone()),
                    _ => Evidence::Unknown,
                };
                self.set(tool_key(&to)?, file);
            }
            VfsOp::Rename { from, to } => {
                let source = tool_key(&from)?;
                let dest = tool_key(&to)?;
                if source != dest {
                    let file = self.entries.insert(source.clone(), Evidence::Removed);
                    let file = match file {
                        Some(Evidence::Removed) | None => Evidence::Unknown,
                        Some(file) => file,
                    };
                    let mut children = Vec::new();
                    if matches!(file, Evidence::Directory) {
                        let prefix = format!("{source}/");
                        children.extend(
                            self.entries
                                .extract_if(.., |key, _| key.starts_with(&prefix)),
                        );
                    }
                    self.set(dest.clone(), file);
                    for (path, child) in children {
                        self.entries
                            .insert(format!("{dest}{}", &path[source.len()..]), child);
                    }
                }
            }
            _ => return Err(JournalError::Corrupt("expected a file mutation".to_owned())),
        }
        Ok(())
    }

    fn set(&mut self, key: String, file: Evidence) {
        if matches!(self.entries.get(&key), Some(Evidence::Directory)) {
            let prefix = format!("{key}/");
            self.entries.retain(|path, _| !path.starts_with(&prefix));
        }
        for (end, _) in key.match_indices('/') {
            self.entries
                .insert(key[..end].to_owned(), Evidence::Directory);
        }
        self.entries.insert(key, file);
    }
}

// Match the virtual namespace's lexical aliases without asking the host OS.
fn tool_key(path: &str) -> Result<String, JournalError> {
    let mut parts = Vec::new();
    for part in path.split(['/', '\\']) {
        match part {
            "" | "." => {}
            ".." => {
                parts
                    .pop()
                    .ok_or_else(|| JournalError::Corrupt("invalid VFS path".to_owned()))?;
            }
            _ => parts.push(part),
        }
    }
    if parts.is_empty() {
        return Err(JournalError::Corrupt("expected a VFS file path".to_owned()));
    }
    Ok(parts.join("/"))
}

#[test]
fn collect_files_scans_once_across_nested_directories() -> Result<(), Box<dyn std::error::Error>> {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use runvil_harness::vfs::{MemoryBackend, Op};

    let scans = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&scans);
    let access = VfsRef::builder()
        .mount("/", MemoryBackend::new())
        .on_op(move |event| {
            if matches!(event.op(), Op::Glob | Op::List) {
                observed.fetch_add(1, Ordering::Relaxed);
            }
        })
        .build()
        .acquire(Origin::new("collect_files"))?;

    access.write("empty", b"")?;
    access.write("deleted/only", b"gone")?;
    access.remove("deleted/only", false)?;
    let mut expected = BTreeMap::from([("empty".to_owned(), Vec::new())]);
    for i in 0..64 {
        let path = format!("dir {i}/資料/.file[*]?.bin");
        let bytes = vec![0xff; i + 1];
        access.write(&path, &bytes)?;
        expected.insert(path, bytes);
    }

    assert_eq!(collect_files(&access)?, expected);
    assert_eq!(scans.load(Ordering::Relaxed), 1);
    Ok(())
}
