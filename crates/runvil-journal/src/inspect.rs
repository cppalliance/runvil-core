//! Run inspection, section timelines, and store/VFS materialization from recorded logs.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

use runvil::Timestamp;
use runvil::harness::{Record, RecordKind, RunId};
use runvil::vfs::{Access, FileType, Origin, VfsOp, VfsOutcome, VfsRef};
use serde_json::Value;

use crate::error::JournalError;
use crate::journal::Launch;
use crate::vfs;

/// Terminal or active status of a journaled run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum RunStatus {
    /// Run has not ended yet.
    Running,
    /// Run completed with a final output string.
    Completed,
    /// Run paused at a configured [`crate::StopCondition`] breakpoint.
    Paused,
    /// Run was canceled externally or timed out.
    Canceled,
    /// Run ended with an error.
    Failed,
}

impl RunStatus {
    /// Returns the lowercase database tag for this status.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Paused => "paused",
            Self::Canceled => "canceled",
            Self::Failed => "failed",
        }
    }

    pub(crate) fn from_db(status: Option<&str>) -> Self {
        match status {
            Some("completed") => Self::Completed,
            Some("paused") => Self::Paused,
            Some("canceled") => Self::Canceled,
            Some("failed") => Self::Failed,
            _ => Self::Running,
        }
    }
}

/// Summary metadata for one run stored in a [`crate::Journal`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunInfo {
    /// Run identifier.
    pub id: RunId,
    /// Launch parameters (prompt, args, bound model).
    pub launch: Launch,
    /// Run start timestamp.
    pub started_at: Timestamp,
    /// Run completion timestamp, if ended.
    pub ended_at: Option<Timestamp>,
    /// Current or terminal status.
    pub status: RunStatus,
    /// Output text, error message, or breakpoint summary once ended.
    pub result: Option<String>,
    /// Parent run id if this run was created via [`crate::Journal::fork`].
    pub parent_run_id: Option<RunId>,
    /// Number of records replayed from the parent prefix.
    pub replayed_records: u64,
    /// Clean prefix cutoff recorded when a breakpoint paused this run.
    pub paused_at_seq: Option<u64>,
    /// Total number of records stored for this run.
    pub record_count: usize,
}

/// Summary of one section execution inside a recorded run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SectionSpan {
    /// Task id that executed this section (for example `"0"` or `"0.1"`).
    pub task_id: String,
    /// Section heading text (empty for the preamble).
    pub section: String,
    /// Record index of the `section_started` event.
    pub start_seq: usize,
    /// Record index of the matching `section_finished` event, if completed.
    pub end_seq: Option<usize>,
    /// Number of model `Chat` effects issued during this section.
    pub model_rounds: usize,
    /// Number of `ToolCall` effects issued during this section.
    pub tool_calls: usize,
    /// Number of mutating store `Vfs` effects issued during this section.
    pub store_writes: usize,
}

/// Reconstructed snapshot of every prompt store and virtual tool filesystem at a
/// point in a recorded run.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MaterializedFiles {
    /// Per-chain prompt stores: chain id (such as `"0"` or `"0.0"`) ->
    /// relative store path -> exact file bytes.
    pub stores: BTreeMap<String, BTreeMap<String, Vec<u8>>>,
    /// Files created or modified by tool VFS operations: relative path ->
    /// exact file bytes.
    pub vfs: BTreeMap<String, Vec<u8>>,
}

impl MaterializedFiles {
    /// Writes every reconstructed store file under `<dir>/store/<chain_id>/...`
    /// and every tool VFS file under `<dir>/vfs/...`.
    ///
    /// Returns the sorted list of exported paths relative to `dir`.
    ///
    /// # Errors
    ///
    /// Returns [`JournalError::Io`] if creating directories or writing files
    /// fails, or [`JournalError::Corrupt`] if a recorded path escapes `dir`.
    pub fn export(&self, dir: &Path) -> Result<Vec<PathBuf>, JournalError> {
        let mut written = Vec::new();
        for (chain_id, files) in &self.stores {
            let safe_chain = sanitize_relative(chain_id)?;
            for (rel_path, bytes) in files {
                let safe_rel = sanitize_relative(rel_path)?;
                let rel_out = PathBuf::from("store").join(&safe_chain).join(&safe_rel);
                write_exported_file(dir, &rel_out, bytes)?;
                written.push(rel_out);
            }
        }
        for (rel_path, bytes) in &self.vfs {
            let safe_rel = sanitize_relative(rel_path)?;
            let rel_out = PathBuf::from("vfs").join(&safe_rel);
            write_exported_file(dir, &rel_out, bytes)?;
            written.push(rel_out);
        }
        written.sort();
        Ok(written)
    }
}

/// Reconstructs all prompt stores and tool VFS files by replaying every
/// succeeded mutating `Vfs` effect in `records` up to `up_to_seq` (exclusive
/// record count, or all records when `None`).
#[must_use]
pub fn materialize_records(records: &[Record], up_to_seq: Option<usize>) -> MaterializedFiles {
    let limit = up_to_seq.map_or(records.len(), |n| n.min(records.len()));
    let slice = &records[..limit];

    let mut succeeded = HashSet::<(&str, u32)>::new();
    for record in slice {
        if record.kind == RecordKind::Answer
            && (record.payload.pointer("/Vfs/Ok").is_some()
                || record.payload.pointer("/VfsReceipt/Ok").is_some())
        {
            succeeded.insert((record.task_id.as_str(), record.task_seq));
        }
    }

    let mut store_handles = BTreeMap::<String, VfsRef>::new();
    let mut tool_handle: Option<VfsRef> = None;

    for record in slice {
        if record.kind != RecordKind::Effect {
            continue;
        }
        if !succeeded.contains(&(record.task_id.as_str(), record.task_seq)) {
            continue;
        }
        let Some(vfs_obj) = record.payload.get("Vfs") else {
            continue;
        };
        let Some(op_value) = vfs_obj.get("op") else {
            continue;
        };
        if vfs::is_read(op_value) {
            continue;
        }
        let Some(op) = vfs::op(op_value) else {
            continue;
        };
        if let Some(chain_id) = vfs_obj.get("store").and_then(Value::as_str) {
            let handle = store_handles.entry(chain_id.to_owned()).or_default();
            apply_op(handle, &op);
        } else if vfs_obj.get("call").is_some() {
            let handle = tool_handle.get_or_insert_with(VfsRef::default);
            apply_op(handle, &op);
        }
    }

    let mut stores = BTreeMap::new();
    for (chain_id, handle) in &store_handles {
        let files = collect_vfs_files(handle);
        if !files.is_empty() {
            stores.insert(chain_id.clone(), files);
        }
    }

    let vfs_files = tool_handle
        .as_ref()
        .map(collect_vfs_files)
        .unwrap_or_default();

    MaterializedFiles {
        stores,
        vfs: vfs_files,
    }
}

/// Computes an ordered section timeline across all tasks in `records`.
#[must_use]
pub fn section_timeline(records: &[Record]) -> Vec<SectionSpan> {
    let mut spans = Vec::<SectionSpan>::new();
    let mut active = HashMap::<String, Vec<usize>>::new();

    for (seq, record) in records.iter().enumerate() {
        match record.kind {
            RecordKind::Event => {
                let kind = record.payload.get("kind").and_then(Value::as_str);
                let section = record
                    .payload
                    .get("section")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                match kind {
                    Some("section_started") => {
                        let idx = spans.len();
                        spans.push(SectionSpan {
                            task_id: record.task_id.clone(),
                            section: section.to_owned(),
                            start_seq: seq,
                            end_seq: None,
                            model_rounds: 0,
                            tool_calls: 0,
                            store_writes: 0,
                        });
                        active.entry(record.task_id.clone()).or_default().push(idx);
                    }
                    Some("section_finished") => {
                        if let Some(stack) = active.get_mut(&record.task_id)
                            && let Some(idx) = stack.pop()
                        {
                            spans[idx].end_seq = Some(seq);
                        }
                    }
                    _ => {}
                }
            }
            RecordKind::Effect => {
                let Some(idx) = active
                    .get(&record.task_id)
                    .and_then(|stack| stack.last())
                    .copied()
                else {
                    continue;
                };
                if record.payload.get("Chat").is_some() {
                    spans[idx].model_rounds += 1;
                } else if record.payload.get("ToolCall").is_some() {
                    spans[idx].tool_calls += 1;
                } else if let Some(op) = record.payload.pointer("/Vfs/op")
                    && record.payload.pointer("/Vfs/store").is_some()
                    && !vfs::is_read(op)
                {
                    spans[idx].store_writes += 1;
                }
            }
            RecordKind::Answer => {}
        }
    }

    spans
}

fn apply_op(handle: &VfsRef, op: &VfsOp) {
    // lint-allow(swallowed-error): materialization replays onto a fresh in-memory VFS, so ops depending on external workdir baselines skip cleanly
    let Ok((access, scope)) = handle.acquire_scope(Origin::new("runvil-journal::materialize"))
    else {
        return;
    };
    let _ = access.perform(op);
    scope.end();
}

fn collect_vfs_files(handle: &VfsRef) -> BTreeMap<String, Vec<u8>> {
    let mut out = BTreeMap::new();
    let Ok((access, scope)) = handle.acquire_scope(Origin::new("runvil-journal::collect")) else {
        return out;
    };
    walk_dir(&access, "/", &mut out);
    scope.end();
    out
}

fn walk_dir(access: &Access, dir: &str, out: &mut BTreeMap<String, Vec<u8>>) {
    // lint-allow(swallowed-error): empty or missing directory ends recursion over in-memory VFS
    let Ok(VfsOutcome::Entries(entries)) = access.perform(&VfsOp::List {
        path: dir.to_owned(),
    }) else {
        return;
    };
    for entry in entries {
        let child = if dir == "/" {
            format!("/{}", entry.name)
        } else {
            format!("{dir}/{}", entry.name)
        };
        match entry.stat.file_type {
            FileType::Directory => walk_dir(access, &child, out),
            FileType::File => {
                let bytes = if entry.stat.size == 0 {
                    Vec::new()
                } else {
                    match access.perform(&VfsOp::ReadRange {
                        path: child.clone(),
                        offset: 0,
                        len: entry.stat.size,
                    }) {
                        Ok(VfsOutcome::Bytes(bytes)) => bytes,
                        _ => continue,
                    }
                };
                let rel = child.trim_start_matches('/').to_owned();
                out.insert(rel, bytes);
            }
            _ => {}
        }
    }
}

fn sanitize_relative(raw: &str) -> Result<PathBuf, JournalError> {
    let trimmed = raw.trim_start_matches('/');
    let mut clean = PathBuf::new();
    for component in Path::new(trimmed).components() {
        match component {
            Component::Normal(part) => clean.push(part),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(JournalError::Corrupt(format!(
                    "unsafe recorded path cannot be exported: {raw:?}"
                )));
            }
        }
    }
    if clean.as_os_str().is_empty() {
        return Err(JournalError::Corrupt(format!(
            "empty recorded path cannot be exported: {raw:?}"
        )));
    }
    Ok(clean)
}

fn write_exported_file(root: &Path, rel: &Path, bytes: &[u8]) -> Result<(), JournalError> {
    let target = root.join(rel);
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent).map_err(|source| JournalError::Io {
            context: format!("create export directory {}", parent.display()),
            source,
        })?;
    }
    fs::write(&target, bytes).map_err(|source| JournalError::Io {
        context: format!("write exported file {}", target.display()),
        source,
    })
}

impl From<io::Error> for JournalError {
    fn from(source: io::Error) -> Self {
        JournalError::Io {
            context: String::from("journal i/o"),
            source,
        }
    }
}

#[cfg(test)]
mod tests {
    use runvil::harness::{Record, RecordKind};
    use serde_json::json;

    use super::{materialize_records, section_timeline};

    fn vfs_effect(task: &str, seq: u32, store: &str, op: &serde_json::Value) -> Record {
        Record {
            task_id: task.to_owned(),
            task_seq: seq,
            kind: RecordKind::Effect,
            effect_id: Some(u64::from(seq)),
            payload: json!({ "Vfs": { "store": store, "op": op } }),
        }
    }

    fn vfs_ok(task: &str, seq: u32) -> Record {
        Record {
            task_id: task.to_owned(),
            task_seq: seq,
            kind: RecordKind::Answer,
            effect_id: Some(u64::from(seq)),
            payload: json!({ "VfsReceipt": { "Ok": "Unit" } }),
        }
    }

    #[test]
    fn materializes_write_append_replace_delete_and_time_travel_cutoff() {
        let records = vec![
            vfs_effect(
                "0",
                1,
                "0",
                &json!({ "Write": { "path": "notes/a.md", "contents": "hello" } }),
            ),
            vfs_ok("0", 1),
            vfs_effect(
                "0",
                2,
                "0",
                &json!({ "Append": { "path": "notes/a.md", "contents": " world" } }),
            ),
            vfs_ok("0", 2),
            vfs_effect(
                "0",
                3,
                "0",
                &json!({ "StrReplace": { "path": "notes/a.md", "old": "world", "new": "runvil" } }),
            ),
            vfs_ok("0", 3),
            vfs_effect(
                "0",
                4,
                "0",
                &json!({ "Write": { "path": "temp.md", "contents": "gone" } }),
            ),
            vfs_ok("0", 4),
            vfs_effect("0", 5, "0", &json!({ "Delete": { "path": "temp.md" } })),
            vfs_ok("0", 5),
            vfs_effect(
                "0",
                6,
                "0.0",
                &json!({ "Write": { "path": "child.md", "contents": "isolated" } }),
            ),
            vfs_ok("0", 6),
        ];

        // At seq 2 (after first write + ok), only notes/a.md = "hello".
        let early = materialize_records(&records, Some(2));
        assert_eq!(early.stores["0"]["notes/a.md"], b"hello");
        assert!(!early.stores.contains_key("0.0"));

        // At end: notes/a.md updated, temp.md deleted, child store 0.0 isolated.
        let full = materialize_records(&records, None);
        assert_eq!(full.stores["0"]["notes/a.md"], b"hello runvil");
        assert!(!full.stores["0"].contains_key("temp.md"));
        assert_eq!(full.stores["0.0"]["child.md"], b"isolated");
    }

    #[test]
    fn builds_section_timeline_with_counts() {
        let records = vec![
            Record {
                task_id: String::from("0"),
                task_seq: 0,
                kind: RecordKind::Event,
                effect_id: None,
                payload: json!({ "kind": "section_started", "section": "Step1" }),
            },
            Record {
                task_id: String::from("0"),
                task_seq: 1,
                kind: RecordKind::Effect,
                effect_id: Some(1),
                payload: json!({ "Chat": { "round": 0 } }),
            },
            vfs_effect(
                "0",
                2,
                "0",
                &json!({ "Write": { "path": "s1.md", "contents": "x" } }),
            ),
            Record {
                task_id: String::from("0"),
                task_seq: 3,
                kind: RecordKind::Event,
                effect_id: None,
                payload: json!({ "kind": "section_finished", "section": "Step1" }),
            },
        ];

        let timeline = section_timeline(&records);
        assert_eq!(timeline.len(), 1);
        assert_eq!(timeline[0].section, "Step1");
        assert_eq!(timeline[0].start_seq, 0);
        assert_eq!(timeline[0].end_seq, Some(3));
        assert_eq!(timeline[0].model_rounds, 1);
        assert_eq!(timeline[0].store_writes, 1);
    }
}
