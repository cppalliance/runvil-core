//! Windowed journal inspection for the CLI and headless callers.
//!
//! ## Invariants
//!
//! - Replay files and extract details from the original records before compacting them.
//! - Redact before truncating. Only an explicit export writes original file bytes.

mod recording;
mod usage;

pub use recording::{export_recording, inspect_recording};

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};

use runvil_harness::harness::{Record, RecordKind, RunId};
use runvil_harness_journal::{
    Journal, MaterializedFiles, RecordingOptions, RunInfo, RunStatus, RunUsageReport, SectionSpan,
    StoredRecord,
};
use runvil_types::Timestamp;
use serde_json::{Map, Value, json};

use crate::diagnostics::{Diagnostic, ExitKind};
use crate::redact::Redactor;
use crate::runner::resolve_journal_path;

const DEFAULT_WINDOW_LIMIT: usize = 50;
const MAX_WINDOW_LIMIT: usize = 200;
const DEFAULT_MAX_BYTES: usize = 32 * 1024;
const MAX_FAILURE_ANOMALIES: usize = 6;

// Keep the connection and all reads on one worker per request.
async fn read_on_worker<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, Diagnostic> + Send + 'static,
) -> Result<T, Diagnostic> {
    tokio::task::spawn_blocking(work).await.map_err(|_| {
        Diagnostic::new(
            ExitKind::Runtime,
            "journal.read_failed",
            "The inspection worker stopped before returning a result.",
            "The recording could not be read.",
            "Retry the inspection.",
        )
    })?
}

impl Redactor {
    /// Scrubs the display copy before a text formatter shortens it. The
    /// journal stores input JSON as a string, so the outer JSON redactor
    /// alone cannot recognize sensitive keys inside it.
    pub fn redact_run_info(&self, info: &mut RunInfo) {
        for text in std::iter::once(&mut info.launch.args).chain(info.result.as_mut()) {
            if text.trim_start().starts_with(['{', '['])
                && let Ok(json) = serde_json::from_str::<Value>(text)
            {
                let clean = self.redact_json(&json);
                if clean != json {
                    *text = clean.to_string();
                }
            }
            if let std::borrow::Cow::Owned(clean) = self.redact_str(text) {
                *text = clean;
            }
        }
    }
}

/// View selector for [`inspect_run_json`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum InspectKind {
    /// Run metadata, timeline, usage summary, store/vfs index, and failure digest.
    #[default]
    Summary,
    /// Full per-call usage table.
    Usage,
    /// Most expensive calls by uncached input and output tokens.
    Top(usize),
    /// Bounded previews of all prompt store files.
    Store,
    /// Bounded previews of all tool VFS files.
    Vfs,
    /// Windowed event records (`from_seq`, `limit`, or `tail`).
    Events,
    /// Windowed effect and answer records (`from_seq`, `limit`, or `tail`).
    Effects,
    /// Recorded setup, Plugin permissions, startup state and source sizes.
    Manifest,
    /// Archived prompt text keyed by exact finder name.
    Sources,
    /// One archived source, looked up by name without resolving a path.
    Source(String),
    /// Windowed model requests, including binding and tool sets.
    Rounds,
    /// Windowed compact records with their complete persisted details.
    Details,
}

fn needs_manifest(views: &[InspectKind]) -> bool {
    views.iter().any(|view| {
        matches!(
            view,
            InspectKind::Manifest | InspectKind::Sources | InspectKind::Source(_)
        )
    })
}

fn recording_files(
    recording: &mut runvil_harness_journal::RunRecording,
) -> Result<MaterializedFiles, Diagnostic> {
    match recording.outputs.take() {
        Some(files) => Ok(files),
        None => recording
            .materialize()
            .map_err(|err| Diagnostic::from_journal_error("journal.read_failed", &err)),
    }
}

/// Parameters for [`inspect_run_json`] (kept <= 12 fields for `build-checks`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InspectQuery {
    /// Recorded run identifier to inspect.
    pub run_id: RunId,
    /// Optional explicit SQLite journal file path.
    pub journal: Option<PathBuf>,
    /// Primary view, included alongside any additional views in [`Self::report`].
    pub kind: InspectKind,
    /// Optional exclusive record cutoff for time-travel inspection.
    pub at: Option<usize>,
    /// Optional task filter (`"0"`, `"0.1"`).
    pub task: Option<String>,
    /// Optional inclusive start sequence for windowed records.
    pub from_seq: Option<usize>,
    /// Maximum records returned in windowed views (default 50, capped at 200).
    pub limit: Option<usize>,
    /// Return the final `N` matching records instead of starting at `from_seq`.
    pub tail: Option<usize>,
    /// Optional baseline run id to diff token usage against.
    pub diff: Option<RunId>,
    /// Optional single `store` file path (`"draft.md"` or `"chain:draft.md"`) to read.
    pub read_store: Option<String>,
    /// Optional single `vfs` file path to read.
    pub read_vfs: Option<String>,
    /// Byte limit per file, source, manifest field or detailed payload (default 32 KiB).
    pub max_bytes: Option<usize>,
}

impl InspectQuery {
    /// Creates a default summary [`InspectQuery`] for `run_id`.
    #[must_use]
    pub fn summary(run_id: RunId, journal: Option<PathBuf>) -> Self {
        Self {
            run_id,
            journal,
            kind: InspectKind::Summary,
            at: None,
            task: None,
            from_seq: None,
            limit: None,
            tail: None,
            diff: None,
            read_store: None,
            read_vfs: None,
            max_bytes: None,
        }
    }

    /// Keep the event sequence and context while reserving debug bodies and
    /// model reasoning for the explicit detail view. Apply to a display copy
    /// after extracting any requested full details.
    pub fn compact_events(records: &mut [StoredRecord]) {
        for stored in records {
            if stored.record.kind != RecordKind::Event {
                continue;
            }
            if let Some(event) = stored.record.payload.as_object_mut() {
                match event.get("kind").and_then(Value::as_str) {
                    Some("thinking") => {
                        event.remove("text");
                    }
                    Some("request" | "response") => {
                        event.remove("body");
                        event.remove("reasoning_content");
                    }
                    _ => {}
                }
            }
        }
    }

    /// Keep visible conversation blocks in compact effects. A later round
    /// can repeat reasoning and provider replay data from earlier turns.
    /// Apply only to display copies after extracting full details.
    pub fn compact_effects(records: &mut [StoredRecord]) {
        for stored in records {
            if stored.record.kind != RecordKind::Effect {
                continue;
            }
            let Some(Value::Array(messages)) = stored.record.payload.pointer_mut("/Chat/messages")
            else {
                continue;
            };
            for message in messages.iter_mut().filter_map(Value::as_object_mut) {
                message.remove("replay");
                let Some(Value::Array(blocks)) = message.get_mut("blocks") else {
                    continue;
                };
                for block in blocks.iter_mut().filter_map(Value::as_object_mut) {
                    block.remove("replay");
                    if matches!(
                        block.get("type").and_then(Value::as_str),
                        Some("reasoning" | "opaque")
                    ) {
                        block.retain(|key, _| key == "type");
                    }
                }
            }
        }
    }

    fn snapshot(&self, journal: &Journal) -> Result<MaterializedFiles, Diagnostic> {
        if self.at.is_none()
            && let Some(files) = journal
                .outputs(self.run_id)
                .map_err(|err| Diagnostic::from_journal_error("journal.read_failed", &err))?
        {
            return Ok(files);
        }
        journal
            .materialize(self.run_id, self.at)
            .map_err(|err| Diagnostic::from_journal_error("journal.read_failed", &err))
    }

    fn render_archive(
        &self,
        manifest: Option<Value>,
        stored: &[StoredRecord],
        views: &[InspectKind],
        redactor: &Redactor,
    ) -> Result<Map<String, Value>, Diagnostic> {
        let mut fields = Map::new();
        let max_bytes = self.preview_limit();
        let metadata = views.contains(&InspectKind::Manifest);
        let source = views.iter().find_map(|view| match view {
            InspectKind::Source(name) => Some(name.as_str()),
            _ => None,
        });
        let sources = source.is_some() || views.contains(&InspectKind::Sources);
        if metadata || sources {
            let mut manifest = manifest.unwrap_or(Value::Null);
            let graph = manifest
                .as_object_mut()
                .and_then(|obj| obj.remove("sources"))
                .unwrap_or(Value::Null);
            if metadata {
                if let Some(entries) = graph.as_object() {
                    let index = entries.iter().map(|(name, text)| {
                        (name.clone(), Value::from(text.as_str().map_or(0, str::len)))
                    });
                    fields.insert(
                        "source_index".into(),
                        redactor.redact_json(&Value::Object(index.collect())),
                    );
                }
                fields.insert(
                    "manifest".into(),
                    bounded_fields(&manifest, redactor, max_bytes),
                );
            }
            if sources {
                let selected = select_sources(graph, source)?;
                fields.insert(
                    "sources".into(),
                    bounded_fields(&selected, redactor, max_bytes),
                );
            }
        }
        let cutoff = self.at.unwrap_or(stored.len()).min(stored.len());
        let records = &stored[..cutoff];
        if views.contains(&InspectKind::Rounds) {
            // A request can be on another page, or inherited from a parent
            // before this run dispatches it to a different provider.
            let answers: BTreeMap<_, _> = records
                .iter()
                .filter(|row| row.record.kind == RecordKind::Answer)
                .filter_map(|row| {
                    let target = row.answer.as_ref()?.get("attribution")?;
                    Some(((row.record.task_id.as_str(), row.record.effect_id?), target))
                })
                .collect();
            let rounds = windowed_records(
                records,
                self,
                |rec| rec.kind == RecordKind::Effect && rec.payload.get("Chat").is_some(),
                |seq, sr| {
                    let target = sr
                        .record
                        .effect_id
                        .and_then(|id| answers.get(&(sr.record.task_id.as_str(), id)).copied());
                    round_json(seq, sr, target, redactor, max_bytes)
                },
            );
            fields.insert("rounds".into(), rounds);
        }
        if views.contains(&InspectKind::Details) {
            let details = windowed_records(
                records,
                self,
                |_| true,
                |seq, sr| detail_json(seq, sr, redactor, max_bytes),
            );
            fields.insert("details".into(), details);
        }
        Ok(fields)
    }
}

fn select_sources(mut graph: Value, name: Option<&str>) -> Result<Value, Diagnostic> {
    if let Some(name) = name {
        let Some(entries) = graph
            .as_object_mut()
            .filter(|entries| entries.contains_key(name))
        else {
            return Err(Diagnostic::new(
                ExitKind::UsageOrCheck,
                "inspect.source_not_found",
                format!("source {name:?} was not archived for this run"),
                "Source lookup uses the recorded finder name.",
                "Check `source_index` in the manifest view.",
            ));
        };
        entries.retain(|key, _| key == name);
    }
    Ok(graph)
}

fn bounded_fields(fields: &Value, redactor: &Redactor, max_bytes: usize) -> Value {
    let mut clean = redactor.redact_json(fields);
    if let Some(entries) = clean.as_object_mut() {
        for value in entries.values_mut() {
            *value = bounded(value.take(), max_bytes);
        }
    }
    clean
}

// Always redact before slicing: a cutoff inside a token must not leak its prefix.
fn bounded(value: Value, max_bytes: usize) -> Value {
    let mut preview = match value {
        Value::String(text) if text.len() > max_bytes => text,
        Value::Array(_) | Value::Object(_) => {
            let json = value.to_string();
            if json.len() <= max_bytes {
                return value;
            }
            json
        }
        _ => return value,
    };
    let total_bytes = preview.len();
    preview.truncate(preview.floor_char_boundary(max_bytes));
    json!({"truncated": true, "total_bytes": total_bytes, "preview": preview})
}

fn round_json(
    seq: usize,
    sr: &StoredRecord,
    attribution: Option<&Value>,
    redactor: &Redactor,
    max_bytes: usize,
) -> Value {
    let compact = &sr.record.payload["Chat"];
    let mut row = record_header(
        seq,
        &sr.record,
        redactor.redact_str(&sr.record.task_id).into_owned(),
    );
    if let Some(target) = attribution {
        row.insert(
            "attribution".into(),
            bounded(redactor.redact_json(target), max_bytes),
        );
    }
    // When request detail is absent, fall back to the compact record. Never
    // resolve a missing binding against a current catalog or invent schemas.
    let chat = sr.answer.as_ref().and_then(|request| request.get("Chat"));
    if let Some(round) = compact.get("round").or_else(|| chat?.get("round")) {
        row.insert(
            "round".into(),
            bounded(redactor.redact_json(round), max_bytes),
        );
    }
    if let Some(alias) = compact
        .get("alias")
        .or_else(|| chat?.pointer("/binding/alias"))
    {
        row.insert(
            "alias".into(),
            bounded(redactor.redact_json(alias), max_bytes),
        );
    }
    if let Some(chat) = chat {
        // Only the detail view opts in to conversation and wire bodies, even
        // if a future journal stores them alongside the model/tool offer.
        let mut request = Map::new();
        for key in ["binding", "round", "origin", "tools", "frozen_tools"] {
            if let Some(value) = chat.get(key) {
                request.insert(key.into(), bounded(redactor.redact_json(value), max_bytes));
            }
        }
        row.insert("request".into(), Value::Object(request));
    } else {
        row.insert("request".into(), Value::Null);
        for key in ["model", "tools", "temperature", "max_tokens", "thinking"] {
            if let Some(value) = compact.get(key) {
                row.insert(key.into(), bounded(redactor.redact_json(value), max_bytes));
            }
        }
    }
    Value::Object(row)
}

fn detail_json(seq: usize, sr: &StoredRecord, redactor: &Redactor, max_bytes: usize) -> Value {
    let mut row = record_header(
        seq,
        &sr.record,
        redactor.redact_str(&sr.record.task_id).into_owned(),
    );
    row.insert(
        "payload".into(),
        bounded(redactor.redact_json(&sr.record.payload), max_bytes),
    );
    row.insert(
        "detail".into(),
        sr.answer.as_ref().map_or(Value::Null, |value| {
            bounded(redactor.redact_json(value), max_bytes)
        }),
    );
    Value::Object(row)
}

/// Lists the runs in the selected journal for display. A missing journal is empty.
///
/// # Errors
/// Returns [`Diagnostic`] if opening or reading the SQLite journal fails.
pub async fn list_runs(
    journal_path: Option<&Path>,
    redactor: &Redactor,
) -> Result<Vec<RunInfo>, Diagnostic> {
    let path = resolve_journal_path(journal_path);
    let redactor = redactor.clone();
    read_on_worker(move || read_runs(&path, &redactor)).await
}

fn read_runs(path: &Path, redactor: &Redactor) -> Result<Vec<RunInfo>, Diagnostic> {
    let Some(journal) = Journal::open_read_only(path)
        .map_err(|err| Diagnostic::from_journal_error("journal.open_failed", &err))?
    else {
        return Ok(Vec::new());
    };
    let mut runs = journal
        .runs()
        .map_err(|err| Diagnostic::from_journal_error("journal.read_failed", &err))?;
    for info in &mut runs {
        redactor.redact_run_info(info);
    }
    Ok(runs)
}

/// Lists all runs recorded in `journal_path` as a secret-redacted JSON array.
///
/// # Errors
/// Returns [`Diagnostic`] if opening or reading the SQLite journal fails.
pub async fn list_runs_json(
    journal_path: Option<&Path>,
    redactor: &Redactor,
) -> Result<Value, Diagnostic> {
    let path = resolve_journal_path(journal_path);
    let redactor = redactor.clone();
    read_on_worker(move || {
        let runs = read_runs(&path, &redactor)?;
        let items = runs.iter().map(run_info_json).collect();
        Ok(redactor.redact_json(&Value::Array(items)))
    })
    .await
}

/// One recording, projected for text tables or [`Self::into_json`]. The selected
/// fields contain only display data, never raw file bytes or hidden sidecars.
#[derive(Debug)]
pub struct InspectReport {
    /// Run metadata, including the original, unfiltered record count.
    pub info: RunInfo,
    /// Actual exclusive endpoint after clipping to the recording length.
    pub cutoff: usize,
    /// Timeline restricted to the selected task and prefix.
    pub timeline: Vec<SectionSpan>,
    /// Usage for the same task and prefix.
    pub usage: RunUsageReport,
    /// Full baseline run for the same task, when comparing runs.
    pub diff_base: Option<(RunId, RunUsageReport)>,
    /// Include all calls in addition to the usage summary.
    pub include_calls: bool,
    /// Optional number of calls to rank.
    pub top: Option<usize>,
    /// Journal, file views, archive fields, record windows and recovery hints.
    pub fields: Map<String, Value>,
}

impl InspectReport {
    /// Renders the report for structured consumers. Compact record views keep
    /// their pagination metadata alongside the selected records.
    #[must_use]
    pub fn into_json(self, redactor: &Redactor) -> Value {
        let mut root = Map::new();
        root.insert("run".into(), run_info_json(&self.info));
        root.insert("usage".into(), self.usage_json());
        root.insert("timeline".into(), timeline_json(&self.timeline));
        if let Some((id, base)) = &self.diff_base {
            root.insert("diff".into(), self.usage_diff_json(*id, base));
        }
        let mut result = redactor.redact_json(&Value::Object(root));
        if let Value::Object(output) = &mut result {
            output.extend(self.fields);
        }
        result
    }
}

/// Inspects the primary view of one recorded run. Use [`InspectQuery::report`]
/// to combine views.
///
/// # Errors
/// Returns [`Diagnostic`] if the journal or run id does not exist or cannot be read.
pub async fn inspect_run_json(
    query: &InspectQuery,
    redactor: &Redactor,
) -> Result<Value, Diagnostic> {
    query.clone().json_report(Vec::new(), redactor).await
}

impl InspectQuery {
    fn preview_limit(&self) -> usize {
        self.max_bytes.unwrap_or(DEFAULT_MAX_BYTES).max(1)
    }

    /// Reads one recording and combines all selected views without writing files.
    ///
    /// # Errors
    /// Returns a diagnostic for missing or unreadable recordings, sources or files.
    pub async fn report(
        &self,
        views: &[InspectKind],
        redactor: &Redactor,
    ) -> Result<InspectReport, Diagnostic> {
        let query = self.clone();
        let views = views.to_vec();
        let redactor = redactor.clone();
        read_on_worker(move || query.build_report(views, None, &redactor)).await
    }

    /// Also exports the exact, unredacted snapshot to a trusted directory.
    /// All requested reads must succeed before the first write.
    /// Retrying the same snapshot counts matching files as exported. A file
    /// with different contents stops the export without being overwritten.
    ///
    /// # Errors
    /// As for [`Self::report`]. Files written before an export failure remain
    /// in place. Resolve conflicts or retry in a trusted empty directory.
    pub async fn report_and_export(
        &self,
        views: &[InspectKind],
        directory: &Path,
        redactor: &Redactor,
    ) -> Result<InspectReport, Diagnostic> {
        let query = self.clone();
        let views = views.to_vec();
        let directory = directory.to_path_buf();
        let redactor = redactor.clone();
        recording::export_on_worker(move || query.build_report(views, Some(&directory), &redactor))
            .await
    }

    async fn json_report(
        self,
        views: Vec<InspectKind>,
        redactor: &Redactor,
    ) -> Result<Value, Diagnostic> {
        let redactor = redactor.clone();
        read_on_worker(move || {
            Ok(self
                .build_report(views, None, &redactor)?
                .into_json(&redactor))
        })
        .await
    }

    fn recording_options(&self, views: &[InspectKind], same_run: bool) -> RecordingOptions {
        RecordingOptions {
            end: if same_run { None } else { self.at },
            manifest: needs_manifest(views),
            outputs: self.at.is_none(),
        }
    }

    fn open_recording(&self) -> Result<(PathBuf, Journal), Diagnostic> {
        let path = resolve_journal_path(self.journal.as_deref());
        let journal = Journal::open_read_only(&path)
            .map_err(|err| Diagnostic::from_journal_error("journal.open_failed", &err))?
            .ok_or_else(|| Diagnostic::journal_not_found(&path))?;
        Ok((path, journal))
    }

    fn build_report(
        &self,
        mut views: Vec<InspectKind>,
        directory: Option<&Path>,
        redactor: &Redactor,
    ) -> Result<InspectReport, Diagnostic> {
        let (path, journal) = self.open_recording()?;
        views.push(self.kind.clone());
        // Comparing a prefix with the same run needs its full history once.
        let same_run = self.diff == Some(self.run_id);
        let options = self.recording_options(&views, same_run);
        let mut recording = journal
            .recording(self.run_id, options)
            .map_err(|err| Diagnostic::from_journal_error("journal.read_failed", &err))?;
        let task = self.task.as_deref();
        let diff_base = match self.diff {
            Some(id) if same_run => {
                let base = recording.usage_report(task);
                if let Some(at) = self.at {
                    recording.records.truncate(at);
                }
                Some((id, base))
            }
            Some(id) => {
                let base = journal
                    .usage_report(id, None, task)
                    .map_err(|err| Diagnostic::from_journal_error("journal.read_failed", &err))?;
                Some((id, base))
            }
            None => None,
        };
        let interrupted_at = if recording.info.status == RunStatus::Canceled {
            journal
                .manifest(self.run_id)
                .ok()
                .flatten()
                .and_then(|m| m["interrupted_at"].as_u64())
        } else {
            None
        };
        drop(journal);
        let mut fields = self.render_archive(
            recording.manifest.take(),
            &recording.records,
            &views,
            redactor,
        )?;
        let files = recording_files(&mut recording)?;
        let timeline = recording
            .section_timeline()
            .into_iter()
            .filter(|span| task_matches(task, &span.task_id))
            .collect::<Vec<_>>();
        let usage = recording.usage_report(task);
        let mut info = recording.info;
        let mut stored = recording.records;
        redactor.redact_run_info(&mut info);

        let mut summary = Map::new();
        summary.insert(
            "journal".into(),
            Value::from(path.to_string_lossy().as_ref()),
        );
        if matches!(info.status, RunStatus::Failed | RunStatus::Canceled) {
            summary.insert(
                "failure".into(),
                build_failure_digest(&info, &stored, interrupted_at, &path, self, redactor),
            );
        }
        insert_file_indices_and_reads(&mut summary, &files, self, &views, redactor)?;
        self.compact_windows(&mut fields, &mut stored, &views, redactor);
        let cutoff = stored.len();
        drop(stored);
        if let Some(dir) = directory {
            let paths = recording::export_files(&files, dir)?;
            summary.insert(
                "dumped".into(),
                json!({"dir":dir.to_string_lossy(),"files":paths}),
            );
        }
        if let Value::Object(clean) = redactor.redact_json(&Value::Object(summary)) {
            fields.extend(clean);
        }
        Ok(InspectReport {
            info,
            cutoff,
            timeline,
            usage,
            diff_base,
            include_calls: views.contains(&InspectKind::Usage),
            top: views.iter().find_map(|view| match view {
                InspectKind::Top(n) => Some(*n),
                _ => None,
            }),
            fields,
        })
    }

    fn compact_windows(
        &self,
        fields: &mut Map<String, Value>,
        stored: &mut [StoredRecord],
        views: &[InspectKind],
        redactor: &Redactor,
    ) {
        let max_bytes = self.preview_limit();
        for (view, name) in [
            (InspectKind::Events, "events"),
            (InspectKind::Effects, "effects"),
        ] {
            if !views.contains(&view) {
                continue;
            }
            let events = view == InspectKind::Events;
            if events {
                Self::compact_events(stored);
            } else {
                Self::compact_effects(stored);
            }
            let window = windowed_records(
                stored,
                self,
                |rec| (rec.kind == RecordKind::Event) == events,
                |seq, sr| record_json(seq, sr, redactor, max_bytes),
            );
            fields.insert(name.into(), window);
        }
    }
}

fn windowed_records(
    stored: &[StoredRecord],
    query: &InspectQuery,
    matches: impl Fn(&Record) -> bool,
    render: impl Fn(usize, &StoredRecord) -> Value,
) -> Value {
    let matching = stored.iter().enumerate().filter(|(_, sr)| {
        matches(&sr.record) && task_matches(query.task.as_deref(), &sr.record.task_id)
    });
    let total = matching.clone().count();
    let limit = query
        .tail
        .or(query.limit)
        .unwrap_or(DEFAULT_WINDOW_LIMIT)
        .clamp(1, MAX_WINDOW_LIMIT);
    let (from, skip) = if query.tail.is_some() {
        (0, total.saturating_sub(limit))
    } else {
        (query.from_seq.unwrap_or(0), 0)
    };
    let mut page = matching.skip_while(|(seq, _)| *seq < from).skip(skip);
    let mut next = None;
    let records: Vec<Value> = page
        .by_ref()
        .take(limit)
        .map(|(seq, sr)| {
            next = Some(seq + 1);
            render(seq, sr)
        })
        .collect();
    let has_more = page.next().is_some();
    let mut window = json!({
        "total_records": total,
        "returned": records.len(),
        "has_more": has_more,
        "next_from_seq": if has_more { next } else { None },
    });
    window["records"] = Value::Array(records);
    window
}

#[derive(Clone, Copy)]
struct FrameSpan<'a> {
    task_id: &'a str,
    section: &'a str,
    start_seq: usize,
    close_seq: Option<usize>,
}

struct FailureScan<'a> {
    terminal: Option<(usize, &'a StoredRecord)>,
    fatal_render: Option<(usize, &'a StoredRecord, usize, &'a StoredRecord)>,
    root_run_failed: Option<(usize, &'a StoredRecord)>,
    anomalies: VecDeque<(usize, &'a StoredRecord)>,
    in_flight: BTreeMap<u64, (usize, &'a StoredRecord)>,
    post_fail_dropped: Vec<(usize, &'a StoredRecord, usize, &'a StoredRecord)>,
    settled_tasks: BTreeSet<&'a str>,
    frames: Vec<FrameSpan<'a>>,
}

fn push_anomaly<'a>(
    anomalies: &mut VecDeque<(usize, &'a StoredRecord)>,
    entry: (usize, &'a StoredRecord),
) {
    if anomalies.len() == MAX_FAILURE_ANOMALIES {
        anomalies.pop_front();
    }
    anomalies.push_back(entry);
}

fn event_kind(record: &Record) -> Option<&str> {
    (record.kind == RecordKind::Event)
        .then(|| record.payload.get("kind").and_then(Value::as_str))
        .flatten()
}

fn scan_failure_records<'a>(
    stored: &'a [StoredRecord],
    task_filter: Option<&str>,
) -> FailureScan<'a> {
    let mut scan = FailureScan {
        terminal: None,
        fatal_render: None,
        root_run_failed: None,
        anomalies: VecDeque::with_capacity(MAX_FAILURE_ANOMALIES),
        in_flight: BTreeMap::new(),
        post_fail_dropped: Vec::new(),
        settled_tasks: BTreeSet::new(),
        frames: Vec::new(),
    };
    let mut active_frames = BTreeMap::<&'a str, Vec<usize>>::new();
    let mut last_closed = BTreeMap::<&'a str, usize>::new();

    for (seq, sr) in stored.iter().enumerate() {
        let rec = &sr.record;
        let matched = task_matches(task_filter, &rec.task_id);
        match rec.kind {
            RecordKind::Effect => {
                if let Some(id) = rec.effect_id {
                    scan.in_flight.insert(id, (seq, sr));
                }
            }
            RecordKind::Answer => {
                if let Some(id) = rec.effect_id
                    && let Some((req_seq, req_sr)) = scan.in_flight.remove(&id)
                {
                    if rec.payload.as_str() == Some("Dropped") && scan.root_run_failed.is_some() {
                        scan.post_fail_dropped.push((req_seq, req_sr, seq, sr));
                    } else if rec.payload.get("RenderFailed").is_some() {
                        scan.fatal_render = Some((req_seq, req_sr, seq, sr));
                    }
                }
                if matched && is_error_answer(&rec.payload) {
                    push_anomaly(&mut scan.anomalies, (seq, sr));
                }
            }
            RecordKind::Event => {
                observe_failure_event(
                    &mut scan,
                    &mut active_frames,
                    &mut last_closed,
                    seq,
                    sr,
                    matched,
                );
            }
        }
    }
    scan
}

fn observe_failure_event<'a>(
    scan: &mut FailureScan<'a>,
    active_frames: &mut BTreeMap<&'a str, Vec<usize>>,
    last_closed: &mut BTreeMap<&'a str, usize>,
    seq: usize,
    sr: &'a StoredRecord,
    matched: bool,
) {
    let rec = &sr.record;
    let kind = event_kind(rec);
    let section = rec
        .payload
        .get("section")
        .and_then(Value::as_str)
        .unwrap_or("");
    match kind {
        Some("section_started") => {
            last_closed.remove(rec.task_id.as_str());
            let idx = scan.frames.len();
            scan.frames.push(FrameSpan {
                task_id: &rec.task_id,
                section,
                start_seq: seq,
                close_seq: None,
            });
            active_frames.entry(&rec.task_id).or_default().push(idx);
        }
        Some("lua_teardown_succeeded") => {
            if let Some(stack) = active_frames.get_mut(rec.task_id.as_str())
                && let Some(&idx) = stack.last()
                && scan.frames[idx].section == section
            {
                scan.frames[idx].close_seq = Some(seq);
                stack.pop();
                last_closed.insert(&rec.task_id, idx);
            }
        }
        Some("section_finished") => {
            if let Some(idx) = last_closed.remove(rec.task_id.as_str())
                && scan.frames[idx].section == section
            {
                scan.frames[idx].close_seq = Some(seq);
            } else if let Some(stack) = active_frames.get_mut(rec.task_id.as_str())
                && let Some(&idx) = stack.last()
                && scan.frames[idx].section == section
            {
                scan.frames[idx].close_seq = Some(seq);
                stack.pop();
            }
        }
        Some("run_failed") => {
            scan.root_run_failed = Some((seq, sr));
            if matched {
                scan.terminal = Some((seq, sr));
                push_anomaly(&mut scan.anomalies, (seq, sr));
            }
            return;
        }
        Some("task_failed" | "task_succeeded" | "task_canceled") => {
            scan.settled_tasks.insert(&rec.task_id);
            if let Some(target) = rec.payload.get("task").and_then(Value::as_str) {
                scan.settled_tasks.insert(target);
            }
        }
        Some("task_abandoned")
            if rec.payload.get("reason").and_then(Value::as_str) != Some("run_terminated") =>
        {
            scan.settled_tasks.insert(&rec.task_id);
            if let Some(target) = rec.payload.get("task").and_then(Value::as_str) {
                scan.settled_tasks.insert(target);
            }
        }
        _ => {}
    }
    if matched
        && matches!(
            kind,
            Some(
                "lua_chunk_failed"
                    | "lua_library_load_failed"
                    | "tool_scope_validation_failed"
                    | "task_failed"
                    | "model_turn_failed"
                    | "tool_call_failed"
            )
        )
    {
        scan.terminal = Some((seq, sr));
        push_anomaly(&mut scan.anomalies, (seq, sr));
    }
}

fn active_frame_at<'a>(
    frames: &[FrameSpan<'a>],
    seq: usize,
    task_id: &str,
) -> Option<FrameSpan<'a>> {
    frames.iter().rev().copied().find(|frame| {
        frame.task_id == task_id
            && frame.start_seq <= seq
            && frame.close_seq.is_none_or(|end| seq <= end)
    })
}

fn is_handoff_request(record: &Record) -> bool {
    record.payload.get("Chat").is_some() || record.payload.get("Render").is_some()
}

fn is_safe_section_cut(stored: &[StoredRecord], cut: usize, interrupted_at: Option<u64>) -> bool {
    if interrupted_at.is_some_and(|limit| (cut as u64) > limit) {
        return false;
    }
    let mut open_tool_or_vfs = BTreeSet::new();
    for sr in stored.iter().take(cut) {
        let rec = &sr.record;
        match rec.kind {
            RecordKind::Effect => {
                if let Some(id) = rec.effect_id
                    && (rec.payload.get("ToolCall").is_some() || rec.payload.get("Vfs").is_some())
                {
                    open_tool_or_vfs.insert(id);
                }
            }
            RecordKind::Answer => {
                if let Some(id) = rec.effect_id {
                    open_tool_or_vfs.remove(&id);
                }
            }
            RecordKind::Event => {}
        }
    }
    open_tool_or_vfs.is_empty()
}

fn unique_frame<'a>(
    entries: &[(usize, &StoredRecord)],
    frames: &[FrameSpan<'a>],
    task_filter: Option<&str>,
) -> Option<FrameSpan<'a>> {
    let &(first_seq, first_sr) = entries.first()?;
    if !task_matches(task_filter, &first_sr.record.task_id) {
        return None;
    }
    let first_frame = active_frame_at(frames, first_seq, &first_sr.record.task_id)?;
    entries
        .iter()
        .skip(1)
        .all(|&(seq, sr)| {
            active_frame_at(frames, seq, &sr.record.task_id).is_some_and(|frame| {
                frame.task_id == first_frame.task_id && frame.start_seq == first_frame.start_seq
            })
        })
        .then_some(first_frame)
}

fn prev_root_record(stored: &[StoredRecord], before: usize) -> Option<(usize, &StoredRecord)> {
    (0..before).rev().find_map(|idx| {
        let sr = &stored[idx];
        (sr.record.task_id == "0" && event_kind(&sr.record) != Some("task_abandoned"))
            .then_some((idx, sr))
    })
}

fn step_unwound_root_frame(
    stored: &[StoredRecord],
    before: usize,
) -> Option<(usize, &StoredRecord)> {
    let (idx, sr) = prev_root_record(stored, before)?;
    if event_kind(&sr.record) == Some("lua_chunk_failed") {
        return Some((idx, sr));
    }
    if event_kind(&sr.record) != Some("lua_teardown_succeeded") {
        return None;
    }
    let (idx, sr) = prev_root_record(stored, idx)?;
    let (idx, sr) = if event_kind(&sr.record) == Some("lua_teardown_started") {
        prev_root_record(stored, idx)?
    } else {
        (idx, sr)
    };
    (event_kind(&sr.record) == Some("lua_chunk_failed")).then_some((idx, sr))
}

fn uncaught_root_chunk(stored: &[StoredRecord], r_seq: usize) -> Option<(usize, &StoredRecord)> {
    let mut best = step_unwound_root_frame(stored, r_seq)?;
    while let Some(inner) = step_unwound_root_frame(stored, best.0) {
        best = inner;
    }
    Some(best)
}

fn end_teardown_start(stored: &[StoredRecord], r_seq: usize) -> usize {
    let mut idx = r_seq;
    while idx > 0 {
        let rec = &stored[idx - 1].record;
        match event_kind(rec) {
            Some("task_abandoned") => idx -= 1,
            Some("lua_teardown_succeeded") => {
                let started = if idx >= 2
                    && stored[idx - 2].record.task_id == rec.task_id
                    && event_kind(&stored[idx - 2].record) == Some("lua_teardown_started")
                {
                    idx - 2
                } else {
                    idx - 1
                };
                let preceded_by_chunk_fail = (0..started)
                    .rev()
                    .find(|&i| {
                        stored[i].record.task_id == rec.task_id
                            && event_kind(&stored[i].record) != Some("task_abandoned")
                    })
                    .is_some_and(|i| event_kind(&stored[i].record) == Some("lua_chunk_failed"));
                if preceded_by_chunk_fail {
                    break;
                }
                idx = started;
            }
            _ => break,
        }
    }
    idx
}

fn resolve_sole_open_frame<'a>(
    stored: &'a [StoredRecord],
    scan: &FailureScan<'a>,
    r_seq: usize,
    r_sr: &'a StoredRecord,
    td_start: usize,
    task_filter: Option<&str>,
) -> (Option<(usize, &'a StoredRecord)>, Option<FrameSpan<'a>>) {
    let mut live_open_tasks: BTreeSet<&str> = scan
        .frames
        .iter()
        .filter(|frame| {
            !scan.settled_tasks.contains(frame.task_id)
                && frame.start_seq < td_start
                && frame.close_seq.is_none_or(|end| end >= td_start)
        })
        .map(|frame| frame.task_id)
        .collect();
    if live_open_tasks.len() == 1
        && let Some(sole_task) = live_open_tasks.pop_first()
        && task_matches(task_filter, sole_task)
        && let Some(frame) =
            active_frame_at(&scan.frames, td_start, sole_task).filter(|f| !f.section.is_empty())
    {
        let failing = if sole_task == "0" {
            Some((r_seq, r_sr))
        } else {
            Some((frame.start_seq, &stored[frame.start_seq]))
        };
        return (failing, Some(frame));
    }
    (scan.terminal, None)
}

fn resolve_failing_step<'a>(
    info: &RunInfo,
    stored: &'a [StoredRecord],
    scan: &FailureScan<'a>,
    task_filter: Option<&str>,
) -> (Option<(usize, &'a StoredRecord)>, Option<FrameSpan<'a>>) {
    if scan.root_run_failed.is_none() && stored.len() < info.record_count {
        return (None, None);
    }

    if let Some((req_seq, req_sr, ans_seq, ans_sr)) = scan.fatal_render {
        return if task_matches(task_filter, &req_sr.record.task_id) {
            (
                Some((ans_seq, ans_sr)),
                active_frame_at(&scan.frames, req_seq, &req_sr.record.task_id)
                    .filter(|f| !f.section.is_empty()),
            )
        } else {
            (scan.terminal, None)
        };
    }

    if let Some((r_seq, _)) = scan.root_run_failed
        && let Some((c_seq, c_sr)) = uncaught_root_chunk(stored, r_seq)
    {
        return if task_matches(task_filter, "0") {
            (
                Some((c_seq, c_sr)),
                active_frame_at(&scan.frames, c_seq, "0").filter(|f| !f.section.is_empty()),
            )
        } else {
            (scan.terminal, None)
        };
    }

    let mut interrupted: Vec<(usize, &'a StoredRecord, usize, &'a StoredRecord)> = scan
        .in_flight
        .values()
        .map(|&(seq, sr)| (seq, sr, seq, sr))
        .chain(scan.post_fail_dropped.iter().copied())
        .filter(|(_, req, _, _)| !scan.settled_tasks.contains(req.record.task_id.as_str()))
        .collect();
    if interrupted
        .iter()
        .any(|(_, req, _, _)| req.record.payload.get("Vfs").is_none())
    {
        interrupted.retain(|(_, req, _, _)| req.record.payload.get("Vfs").is_none());
    }
    if scan.root_run_failed.is_some()
        && interrupted
            .iter()
            .any(|(_, req, _, _)| is_handoff_request(&req.record))
    {
        interrupted.retain(|(_, req, _, _)| is_handoff_request(&req.record));
    }

    if !interrupted.is_empty() {
        let matching: Vec<_> = interrupted
            .into_iter()
            .filter(|(_, req, _, _)| task_matches(task_filter, &req.record.task_id))
            .collect();
        let reqs: Vec<_> = matching
            .iter()
            .map(|&(req_seq, req_sr, _, _)| (req_seq, req_sr))
            .collect();
        return match unique_frame(&reqs, &scan.frames, task_filter) {
            Some(frame) if !frame.section.is_empty() => (
                matching.last().map(|&(_, _, d_seq, d_sr)| (d_seq, d_sr)),
                Some(frame),
            ),
            _ => (scan.terminal, None),
        };
    }

    if let Some((r_seq, r_sr)) = scan.root_run_failed {
        let td_start = end_teardown_start(stored, r_seq);
        return resolve_sole_open_frame(stored, scan, r_seq, r_sr, td_start, task_filter);
    }

    (None, None)
}

fn build_failure_digest(
    info: &RunInfo,
    stored: &[StoredRecord],
    interrupted_at: Option<u64>,
    journal_path: &Path,
    query: &InspectQuery,
    redactor: &Redactor,
) -> Value {
    let task_filter = query.task.as_deref();
    let observed = scan_failure_records(stored, task_filter);
    let (failing, frame) = resolve_failing_step(info, stored, &observed, task_filter);
    let occurrence = frame.map(|target| {
        observed
            .frames
            .iter()
            .filter(|other| {
                other.start_seq <= target.start_seq
                    && other.section == target.section
                    && other.task_id == target.task_id
            })
            .count()
    });
    let replay_hint = frame
        .zip(occurrence)
        .filter(|(target, _)| {
            !target.section.is_empty()
                && is_safe_section_cut(stored, target.start_seq, interrupted_at)
        })
        .map(|(target, n)| {
            format!(
                "To retry the edited section, call runvil_replay with journal={}, \
             run_id={}, prompt=\"path/to/edited.md\", until_before={:?}, until_task={:?}, \
             occurrence={n}. Replace the prompt path. Live work can repeat writes.",
                json!(journal_path.to_string_lossy()),
                info.id.get(),
                target.section,
                target.task_id,
            )
        });
    let render = |(seq, sr)| record_json(seq, sr, redactor, query.preview_limit());

    json!({
        "status": info.status.as_str(),
        "result": info.result,
        "failing_seq": failing.map(|(seq, _)| seq),
        "failing_task": failing.map(|(_, sr)| &sr.record.task_id),
        "failing_section": frame.map(|target| target.section),
        "occurrence": occurrence,
        "terminal_event": observed.terminal.map(render),
        "recent_errors": observed.anomalies.into_iter().map(render).collect::<Vec<_>>(),
        "replay_hint": replay_hint,
    })
}

fn is_error_answer(payload: &Value) -> bool {
    if payload.as_str() == Some("Dropped") {
        return true;
    }
    let Some(obj) = payload.as_object() else {
        return false;
    };
    obj.contains_key("RenderFailed")
        || obj.values().any(|inner| {
            inner.get("Err").is_some()
                || inner.get("Error").is_some()
                || inner.get("Dropped").is_some()
                || inner.as_str() == Some("Dropped")
        })
}

fn insert_file_indices_and_reads(
    root: &mut Map<String, Value>,
    files: &MaterializedFiles,
    query: &InspectQuery,
    views: &[InspectKind],
    redactor: &Redactor,
) -> Result<(), Diagnostic> {
    let max_bytes = query.preview_limit();
    let mut stores_index = Map::new();
    for (chain, entries) in &files.stores {
        stores_index.insert(chain.clone(), index_map(entries));
    }
    root.insert(String::from("store_index"), Value::Object(stores_index));
    root.insert(String::from("vfs_index"), index_map(&files.vfs));

    if views.contains(&InspectKind::Store) {
        let stores = files
            .stores
            .iter()
            .map(|(chain, entries)| (chain.clone(), file_previews(entries, max_bytes, redactor)));
        root.insert("stores".into(), Value::Object(stores.collect()));
    }
    if views.contains(&InspectKind::Vfs) {
        root.insert("vfs".into(), file_previews(&files.vfs, max_bytes, redactor));
    }
    if let Some(ref target) = query.read_store {
        let bytes = lookup_store_file(&files.stores, target).ok_or_else(|| {
            Diagnostic::new(
                ExitKind::UsageOrCheck,
                "inspect.file_not_found",
                format!("store file `{target}` was not found at this sequence"),
                "The requested store file does not exist at the inspected point.",
                "Inspect `store_index` in the summary output for available file paths.",
            )
        })?;
        root.insert(
            String::from("store_file"),
            render_file_slice(target, bytes, max_bytes, redactor),
        );
    }
    if let Some(ref target) = query.read_vfs {
        let normalized = target.trim_start_matches('/');
        let bytes = files
            .vfs
            .get(target)
            .or_else(|| files.vfs.get(normalized))
            .ok_or_else(|| {
                Diagnostic::new(
                    ExitKind::UsageOrCheck,
                    "inspect.file_not_found",
                    format!("vfs file `{target}` was not found at this sequence"),
                    "The requested VFS file does not exist at the inspected point.",
                    "Inspect `vfs_index` in the summary output for available file paths.",
                )
            })?;
        root.insert(
            String::from("vfs_file"),
            render_file_slice(target, bytes, max_bytes, redactor),
        );
    }
    Ok(())
}

fn lookup_store_file<'a>(
    stores: &'a BTreeMap<String, BTreeMap<String, Vec<u8>>>,
    target: &str,
) -> Option<&'a [u8]> {
    if let Some((chain, path)) = target.split_once(':')
        && let Some(entries) = stores.get(chain)
        && let Some(bytes) = entries
            .get(path)
            .or_else(|| entries.get(path.trim_start_matches('/')))
    {
        return Some(bytes.as_slice());
    }
    let normalized = target.trim_start_matches('/');
    for entries in stores.values() {
        if let Some(bytes) = entries.get(target).or_else(|| entries.get(normalized)) {
            return Some(bytes.as_slice());
        }
    }
    None
}

fn render_file_slice(path: &str, bytes: &[u8], max_bytes: usize, redactor: &Redactor) -> Value {
    let total_bytes = bytes.len();
    // Only invalid bytes inside the window make it binary. Redact the entire
    // valid prefix so secrets crossing the window boundary still match.
    let text = bytes.utf8_chunks().next().map_or("", |chunk| chunk.valid());
    if text.len() < total_bytes.min(max_bytes) {
        return json!({
            "path": path,
            "total_bytes": total_bytes,
            "binary": true,
        });
    }
    let clean = redactor.redact_str(text);
    let end = clean.floor_char_boundary(max_bytes);
    json!({
        "path": path,
        "total_bytes": total_bytes,
        "truncated": text.len() < total_bytes || end < clean.len(),
        "text": &clean[..end],
    })
}

fn file_previews(
    entries: &BTreeMap<String, Vec<u8>>,
    max_bytes: usize,
    redactor: &Redactor,
) -> Value {
    let mut map = Map::with_capacity(entries.len());
    for (path, bytes) in entries {
        // Keep the CLI's bulk-file shape; the enclosing map supplies the path.
        let mut preview = render_file_slice(path, bytes, max_bytes, redactor);
        if let Some(obj) = preview.as_object_mut() {
            obj.remove("path");
            obj.remove("total_bytes");
            if obj.get("truncated") == Some(&Value::Bool(false)) {
                obj.remove("truncated");
            }
            obj.insert("bytes".into(), Value::from(bytes.len()));
        }
        map.insert(path.clone(), preview);
    }
    Value::Object(map)
}

fn index_map(entries: &BTreeMap<String, Vec<u8>>) -> Value {
    let mut map = Map::with_capacity(entries.len());
    for (path, bytes) in entries {
        map.insert(path.clone(), Value::from(bytes.len()));
    }
    Value::Object(map)
}

fn task_matches(filter: Option<&str>, task_id: &str) -> bool {
    filter.is_none_or(|wanted| wanted == task_id)
}

fn run_info_json(info: &RunInfo) -> Value {
    json!({
        "run_id": info.id.get(),
        "status": info.status.as_str(),
        "prompt": info.launch.prompt,
        "args": info.launch.args,
        "model": info.launch.model,
        "started_at_ms": info.started_at.unix_millis(),
        "ended_at_ms": info.ended_at.map(Timestamp::unix_millis),
        "parent_run_id": info.parent_run_id.map(RunId::get),
        "replayed_records": info.replayed_records,
        "paused_at_seq": info.paused_at_seq,
        "record_count": info.record_count,
        "result": info.result,
    })
}

fn timeline_json(timeline: &[SectionSpan]) -> Value {
    Value::Array(
        timeline
            .iter()
            .map(|span| {
                json!({
                    "task_id": span.task_id,
                    "section": span.section,
                    "start_seq": span.start_seq,
                    "end_seq": span.end_seq,
                    "model_rounds": span.model_rounds,
                    "tool_calls": span.tool_calls,
                    "store_writes": span.store_writes,
                })
            })
            .collect(),
    )
}

fn record_header(seq: usize, record: &Record, task_id: String) -> Map<String, Value> {
    let mut obj = Map::with_capacity(7);
    obj.insert(String::from("seq"), Value::from(seq));
    obj.insert(String::from("task_id"), Value::String(task_id));
    obj.insert(String::from("task_seq"), Value::from(record.task_seq));
    obj.insert(
        String::from("kind"),
        Value::String(String::from(record.kind.as_str())),
    );
    obj.insert(
        String::from("effect_id"),
        record.effect_id.map_or(Value::Null, Value::from),
    );
    obj
}

fn record_json(seq: usize, sr: &StoredRecord, redactor: &Redactor, max_bytes: usize) -> Value {
    let mut obj = record_header(
        seq,
        &sr.record,
        redactor.redact_str(&sr.record.task_id).into_owned(),
    );
    obj.insert(
        "payload".into(),
        bounded(redactor.redact_json(&sr.record.payload), max_bytes),
    );
    if let Some(metrics) = sr.metrics_json() {
        obj.insert("metrics".into(), redactor.redact_json(metrics));
    }
    if sr.record.kind == RecordKind::Answer
        && let Some(reason) = sr
            .answer
            .as_ref()
            .and_then(|answer| answer.pointer("/Err/facts/finish_reason"))
            .and_then(Value::as_str)
    {
        obj.insert(
            "finish_reason".into(),
            Value::String(redactor.redact_str(reason).into_owned()),
        );
    }
    Value::Object(obj)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_pages_preserve_task_sequence_and_unabridged_details() {
        let redactor = Redactor::new(["secret-value".into()]);
        let mut query = InspectQuery::summary(RunId::from_raw(1), None);
        query.task = Some("0.1".into());
        query.limit = Some(1);
        query.from_seq = Some(2);
        let views = [
            InspectKind::Events,
            InspectKind::Effects,
            InspectKind::Details,
            InspectKind::Rounds,
        ];
        let mut rows: Vec<_> = (0_u32..10)
            .map(|seq| {
                let event = seq.is_multiple_of(2);
                StoredRecord {
                    record: Record {
                        task_id: if seq == 2 { "0" } else { "0.1" }.into(),
                        task_seq: seq,
                        kind: if event {
                            RecordKind::Event
                        } else {
                            RecordKind::Effect
                        },
                        effect_id: Some(u64::from(seq)),
                        payload: if event {
                            json!({"kind":"thinking","text":"private thought"})
                        } else {
                            json!({"Chat":{"round":seq,"messages":[{"blocks":[
                                {"type":"reasoning","text":"private block"},
                                {"type":"text","text":"secret-value"}
                            ]}]}})
                        },
                    },
                    answer: None,
                }
            })
            .collect();
        let mut fields = query
            .render_archive(None, &rows, &views, &redactor)
            .unwrap();
        query.compact_windows(&mut fields, &mut rows, &views, &redactor);
        assert_eq!(fields["events"]["records"][0]["seq"], 4);
        assert_eq!(fields["events"]["next_from_seq"], 5);
        assert_eq!(fields["events"]["total_records"], 4);
        assert_eq!(fields["effects"]["records"][0]["seq"], 3);
        assert_eq!(fields["effects"]["next_from_seq"], 4);
        assert_eq!(fields["rounds"]["records"][0]["seq"], 3);
        assert_eq!(fields["details"]["records"][0]["seq"], 3);
        assert!(fields["details"].to_string().contains("private block"));
        assert!(!fields["effects"].to_string().contains("private block"));
        assert!(!fields["events"].to_string().contains("private thought"));
        assert!(fields["effects"].to_string().contains("[REDACTED]"));
        assert!(!Value::Object(fields).to_string().contains("secret-value"));
    }

    #[test]
    fn compact_chat_keeps_visible_text_and_block_positions_without_replay_data() {
        let mut rows = [StoredRecord {
            record: Record {
                task_id: "0".into(),
                task_seq: 1,
                effect_id: Some(1),
                kind: RecordKind::Effect,
                payload: json!({"Chat":{"messages":[{"role":"assistant", "replay":"private", "blocks":[
                    {"type":"reasoning","text":"private"},
                    {"type":"opaque","payload":"private"},
                    {"type":"text","text":"answer","replay":"private"}
                ]}]}}),
            },
            answer: None,
        }];
        InspectQuery::compact_effects(&mut rows);
        assert_eq!(
            rows[0].record.payload["Chat"]["messages"][0],
            json!({"role":"assistant", "blocks":[
                {"type":"reasoning"}, {"type":"opaque"}, {"type":"text","text":"answer"}
            ]})
        );
    }

    #[test]
    fn file_preview_classifies_only_visible_bytes_and_respects_char_boundaries() {
        let bytes = b"ab\xc3\xa9\xff";
        let preview = |limit| render_file_slice("note", bytes, limit, &Redactor::default());
        assert_eq!(preview(3)["text"], "ab");
        assert_eq!(
            preview(4),
            json!({"path": "note", "total_bytes": 5, "truncated": true, "text": "abé"})
        );
        assert_eq!(
            preview(5),
            json!({"path": "note", "total_bytes": 5, "binary": true})
        );
    }

    #[test]
    fn file_preview_redacts_across_cutoff_before_invalid_tail() {
        let redactor = Redactor::new(["opaque-provider-value".into()]);
        let bytes = b"value: opaque-provider-value\xff";
        let preview = render_file_slice("note", bytes, 12, &redactor);
        assert_eq!(preview["text"], "value: [REDA");
        assert_eq!(preview["truncated"], true);
    }

    #[test]
    fn failed_answer_record_exposes_finish_reason() {
        let stored = StoredRecord {
            record: Record {
                task_id: "0".into(),
                task_seq: 2,
                effect_id: Some(1),
                kind: RecordKind::Answer,
                payload: json!({"Chat":{"Err":{"kind":"empty_reply","message":"empty"}}}),
            },
            answer: Some(json!({"Err":{"code":"empty_reply","facts":{"finish_reason":"length"}}})),
        };
        let row = record_json(2, &stored, &Redactor::default(), 256);
        assert_eq!(row["finish_reason"], "length");
    }

    fn chat_record(task: &str, round: u32, detail: Option<Value>) -> StoredRecord {
        StoredRecord {
            record: Record {
                task_id: task.into(),
                task_seq: round,
                effect_id: Some(u64::from(round)),
                kind: RecordKind::Effect,
                payload: json!({"Chat": {"round": round, "alias": "fast", "tools": ["ask"],
                                       "messages": ["private conversation"]}}),
            },
            answer: detail,
        }
    }

    #[test]
    fn windowed_rounds_and_details_preserve_compact_fallback_and_redact_before_truncation() {
        let detail = json!({"Chat": {
            "binding": {"alias": "strong", "id": {"server": "local", "name": "m"}, "options": {"thinking": false}},
            "messages": ["private conversation"], "raw": {"request": "wire-body"},
            "tools": [{"name": "ask", "description": "secret-value"}],
            "frozen_tools": {"static_set": ["ask"], "dynamic_set": []}
        }});
        let answer = StoredRecord {
            record: Record {
                task_id: "0".into(),
                task_seq: 1,
                effect_id: Some(1),
                kind: RecordKind::Answer,
                payload: json!({"Chat": {"Ok": {"model": "m"}}}),
            },
            answer: Some(json!({"Ok": {"api_key": "sensitive", "reply": "secret-value"}})),
        };
        let mut records = [
            chat_record("0.1", 0, None),
            chat_record("0", 1, Some(detail)),
            answer,
            chat_record("0", 2, None),
        ];
        records[1].record.payload["Chat"]
            .as_object_mut()
            .unwrap()
            .remove("alias");
        let redactor = Redactor::new(["secret-value".into()]);
        let mut query = InspectQuery::summary(RunId::from_raw(1), None);
        query.task = Some("0".into());
        query.limit = Some(1);
        let views = [InspectKind::Rounds, InspectKind::Details];
        let page = query
            .render_archive(None, &records, &views, &redactor)
            .unwrap();
        assert_eq!(page["rounds"]["total_records"], 2);
        assert_eq!(page["rounds"]["next_from_seq"], 2);
        let round = &page["rounds"]["records"][0];
        assert_eq!(round["seq"], 1);
        assert_eq!(round["alias"], "strong");
        assert_eq!(round["request"]["binding"]["id"]["server"], "local");
        assert_eq!(round["request"]["tools"][0]["description"], "[REDACTED]");
        assert_eq!(round["request"]["frozen_tools"]["static_set"][0], "ask");
        assert!(!round.to_string().contains("private conversation"));
        assert!(!round.to_string().contains("wire-body"));
        assert_eq!(
            page["details"]["records"][0]["detail"]["Chat"]["raw"]["request"],
            "wire-body"
        );
        assert_eq!(
            page["details"]["records"][0]["payload"]["Chat"]["messages"][0],
            "private conversation"
        );

        query.from_seq = Some(2);
        query.at = Some(3);
        let next = query
            .render_archive(None, &records, &views, &redactor)
            .unwrap();
        assert_eq!(next["rounds"]["returned"], 0);
        let saved = &next["details"]["records"][0]["detail"]["Ok"];
        assert_eq!(saved["api_key"], "[REDACTED]");
        assert_eq!(saved["reply"], "[REDACTED]");
        query.at = None;
        query.tail = Some(1);
        query.max_bytes = Some(8);
        let tail = query
            .render_archive(None, &records, &views, &redactor)
            .unwrap();
        let fallback = &tail["rounds"]["records"][0];
        assert_eq!(fallback["seq"], 3);
        assert_eq!(fallback["request"], Value::Null);
        assert_eq!(fallback["alias"], "fast");
        assert_eq!(fallback["tools"], json!(["ask"]));
        assert_eq!(tail["details"]["records"][0]["payload"]["truncated"], true);
    }

    #[test]
    fn explicit_cutoffs_check_file_history_instead_of_silently_returning_empty_outputs() {
        let malformed = StoredRecord {
            record: Record {
                task_id: "0".into(),
                task_seq: 0,
                kind: RecordKind::Effect,
                effect_id: Some(1),
                payload: json!({"Vfs": {"store": "0"}}),
            },
            answer: None,
        };
        let info = RunInfo {
            id: RunId::from_raw(1),
            launch: runvil_harness_journal::Launch {
                prompt: "entry.md".into(),
                args: "{}".into(),
                model: None,
            },
            started_at: Timestamp::UNIX_EPOCH,
            ended_at: None,
            status: RunStatus::Running,
            result: None,
            parent_run_id: None,
            replayed_records: 0,
            paused_at_seq: None,
            record_count: 1,
        };
        let mut query = InspectQuery::summary(RunId::from_raw(1), None);
        query.at = Some(0);
        let opts = query.recording_options(&[], false);
        assert_eq!(opts.end, Some(0));
        assert!(!opts.outputs);
        let mut empty = runvil_harness_journal::RunRecording {
            info: info.clone(),
            records: vec![],
            manifest: None,
            outputs: None,
        };
        assert!(recording_files(&mut empty).unwrap().stores.is_empty());

        query.at = Some(1);
        let opts = query.recording_options(&[], false);
        assert_eq!(opts.end, Some(1));
        assert!(!opts.outputs);
        let mut one = runvil_harness_journal::RunRecording {
            info,
            records: vec![malformed],
            manifest: None,
            outputs: None,
        };
        let err = recording_files(&mut one).unwrap_err();
        assert_eq!(err.code(), "journal.read_failed");
    }

    struct StubCatalogBroker(runvil_types::ModelCatalog);

    impl runvil_context::InferenceBroker for StubCatalogBroker {
        fn catalog(&self) -> runvil_types::ModelCatalog {
            self.0.clone()
        }

        fn supports_streaming(&self) -> bool {
            false
        }

        fn infer(
            &self,
            _request: runvil_context::InferenceRequest,
            _on_event: Option<runvil_types::StreamEventSink>,
        ) -> runvil_types::BoxFuture<
            'static,
            Result<runvil_context::InferenceResponse, runvil_types::Error>,
        > {
            Box::pin(async { runvil_context::InferenceResponse::text("mock", "ok") })
        }
    }

    fn stub_broker() -> std::sync::Arc<dyn runvil_context::InferenceBroker> {
        let desc = runvil_types::ModelDescriptor::new(
            runvil_types::ModelId::new("mock", "gpt-test").unwrap(),
            "Mock",
            None,
            runvil_types::ThinkingSupport::Switchable,
        );
        let catalog = runvil_types::ModelCatalog::new(vec![desc]).unwrap();
        std::sync::Arc::new(StubCatalogBroker(catalog))
    }

    #[tokio::test]
    async fn handoff_refusal_after_caught_tool_error_attributes_child_and_suppresses_ambiguous_hints()
     {
        use std::sync::Arc;
        use tempfile::TempDir;

        let dir = TempDir::new().unwrap();
        let journal_path = dir.path().join("handoff.db");
        let journal = Journal::open(&journal_path).unwrap();
        let single_src = "---\nname: handoff\ndescription: Handoff test\nrunvil: 0\nuses: [std]\n---\n\n\
            ## Prepare\n\n```lua\n\
            local ok = pcall(tools.call, 'std/read', { path = 'missing.txt' })\n\
            assert(not ok)\n\
            local child = tasks.spawn('Infer')\n\
            tasks.join({ child })\n\
            return 'ok'\n\
            ```\n\n\
            ### Infer\n\n```lua\n\
            return models.infer('hello')\n\
            ```\n";
        let host = runvil_harness::Host::builder(runvil_harness::harness::FindTextPrompt::new(
            "handoff.md",
            single_src,
        ))
        .with_plugin(runvil_plugin_sdk::entry::<std_plugin::Std>)
        .build();
        let prompt = host.parse("handoff.md").unwrap();
        let launch = || runvil_harness_journal::Launch {
            prompt: "handoff.md".into(),
            args: "{}".into(),
            model: Some("mock/gpt-test".into()),
        };
        let parent = runvil_harness::Harness::new(
            host.clone(),
            prompt.clone(),
            journal
                .start(launch())
                .setup(stub_broker(), Arc::new(tokio::time::sleep)),
        )
        .run()
        .await
        .unwrap();
        assert_eq!(parent.result.unwrap(), "ok");

        let parent_chat_at = journal
            .records(parent.run_id)
            .unwrap()
            .iter()
            .position(|r| r.kind == RecordKind::Effect && r.payload.get("Chat").is_some())
            .unwrap();
        let fork = journal
            .fork(
                parent.run_id,
                runvil_harness_journal::ForkPoint::Record(parent_chat_at + 1),
                Some(launch()),
            )
            .unwrap();
        let failed = runvil_harness::Harness::new(
            host,
            prompt,
            fork.setup_offline(
                runvil_types::Error::unavailable(),
                Arc::new(tokio::time::sleep),
            ),
        )
        .run()
        .await
        .unwrap();
        assert!(failed.result.is_err());

        assert_single_handoff_digest(&journal, &journal_path, failed.run_id).await;
        assert_parallel_handoff_digest(&journal, &journal_path).await;
    }

    async fn assert_single_handoff_digest(journal: &Journal, journal_path: &Path, run_id: RunId) {
        let records = journal.records(run_id).unwrap();
        let (chat_seq, chat_rec) = records
            .iter()
            .enumerate()
            .find(|(_, r)| {
                r.kind == RecordKind::Effect
                    && (r.payload.get("Chat").is_some() || r.payload.get("Render").is_some())
            })
            .unwrap_or_else(|| panic!("records={records:#?}"));
        let child_task = chat_rec.task_id.clone();
        let tool_err_seq = records
            .iter()
            .position(|r| r.kind == RecordKind::Answer && is_error_answer(&r.payload))
            .unwrap();
        let tool_failed_seq = records
            .iter()
            .position(|r| {
                r.kind == RecordKind::Event
                    && r.payload.get("kind").and_then(Value::as_str) == Some("tool_call_failed")
            })
            .unwrap();
        let run_failed_seq = records
            .iter()
            .position(|r| {
                r.kind == RecordKind::Event
                    && r.payload.get("kind").and_then(Value::as_str) == Some("run_failed")
            })
            .unwrap();
        let _ = chat_seq;

        let q = InspectQuery::summary(run_id, Some(journal_path.to_path_buf()));
        let unfiltered = inspect_run_json(&q, &Redactor::default()).await.unwrap();
        assert_eq!(
            unfiltered["failure"]["failing_section"], "Infer",
            "{unfiltered}"
        );
        assert_eq!(
            unfiltered["failure"]["failing_task"], child_task,
            "{unfiltered}"
        );
        let hint = unfiltered["failure"]["replay_hint"].as_str().unwrap();
        assert!(hint.contains("until_before=\"Infer\""), "{hint}");
        assert!(
            hint.contains(&format!("until_task={child_task:?}")),
            "{hint}"
        );
        journal
            .fork(
                run_id,
                runvil_harness_journal::ForkPoint::BeforeSection {
                    section: "Infer".into(),
                    task_id: Some(child_task.clone()),
                    occurrence: 1,
                },
                None,
            )
            .unwrap();

        let mut child_q = q.clone();
        child_q.task = Some(child_task.clone());
        let child_doc = inspect_run_json(&child_q, &Redactor::default())
            .await
            .unwrap();
        assert_eq!(
            child_doc["failure"]["failing_section"], "Infer",
            "{child_doc}"
        );
        assert!(
            child_doc["failure"]["replay_hint"]
                .as_str()
                .unwrap()
                .contains("until_before=\"Infer\""),
            "{child_doc}"
        );

        let mut root_q = q.clone();
        root_q.task = Some("0".into());
        let root_doc = inspect_run_json(&root_q, &Redactor::default())
            .await
            .unwrap();
        assert_eq!(
            root_doc["failure"]["failing_section"],
            Value::Null,
            "{root_doc}"
        );
        assert_eq!(
            root_doc["failure"]["replay_hint"],
            Value::Null,
            "{root_doc}"
        );
        assert_single_handoff_slices(
            &q,
            &child_task,
            run_failed_seq,
            tool_err_seq,
            tool_failed_seq,
        )
        .await;
    }

    async fn assert_single_handoff_slices(
        q: &InspectQuery,
        child_task: &str,
        run_failed_seq: usize,
        tool_err_seq: usize,
        tool_failed_seq: usize,
    ) {
        let mut at_unanswered_q = q.clone();
        at_unanswered_q.at = Some(run_failed_seq + 1);
        let at_unanswered = inspect_run_json(&at_unanswered_q, &Redactor::default())
            .await
            .unwrap();
        assert_eq!(
            at_unanswered["failure"]["failing_section"], "Infer",
            "{at_unanswered}"
        );
        assert_eq!(
            at_unanswered["failure"]["failing_task"], child_task,
            "{at_unanswered}"
        );

        at_unanswered_q.task = Some("0".into());
        let at_unanswered_root = inspect_run_json(&at_unanswered_q, &Redactor::default())
            .await
            .unwrap();
        assert_eq!(
            at_unanswered_root["failure"]["failing_section"],
            Value::Null
        );
        assert_eq!(at_unanswered_root["failure"]["replay_hint"], Value::Null);

        for early_cutoff in [tool_err_seq + 1, tool_failed_seq + 1] {
            let mut at_early_q = q.clone();
            at_early_q.at = Some(early_cutoff);
            let at_early = inspect_run_json(&at_early_q, &Redactor::default())
                .await
                .unwrap();
            assert_eq!(
                at_early["failure"]["failing_section"],
                Value::Null,
                "{at_early}"
            );
            assert_eq!(
                at_early["failure"]["replay_hint"],
                Value::Null,
                "{at_early}"
            );
        }
    }

    async fn assert_parallel_handoff_digest(journal: &Journal, journal_path: &Path) {
        use std::sync::Arc;

        let par_src = "---\nname: parallel\ndescription: Parallel handoff\nrunvil: 0\nuses: [std]\n---\n\n\
            ## Prepare\n\n```lua\n\
            local ok = pcall(tools.call, 'std/read', { path = 'missing.txt' })\n\
            assert(not ok)\n\
            local a = tasks.spawn('InferA')\n\
            local b = tasks.spawn('InferB')\n\
            tasks.join({ a, b })\n\
            return 'ok:ok'\n\
            ```\n\n\
            ### InferA\n\n```lua\n\
            return models.infer('left')\n\
            ```\n\n\
            ### InferB\n\n```lua\n\
            return models.infer('right')\n\
            ```\n";
        let host = runvil_harness::Host::builder(runvil_harness::harness::FindTextPrompt::new(
            "parallel.md",
            par_src,
        ))
        .with_plugin(runvil_plugin_sdk::entry::<std_plugin::Std>)
        .build();
        let prompt = host.parse("parallel.md").unwrap();
        let launch = || runvil_harness_journal::Launch {
            prompt: "parallel.md".into(),
            args: "{}".into(),
            model: Some("mock/gpt-test".into()),
        };
        let parent = runvil_harness::Harness::new(
            host.clone(),
            prompt.clone(),
            journal
                .start(launch())
                .setup(stub_broker(), Arc::new(tokio::time::sleep)),
        )
        .run()
        .await
        .unwrap();
        assert_eq!(parent.result.unwrap(), "ok:ok");

        let second_chat_at = journal
            .records(parent.run_id)
            .unwrap()
            .iter()
            .enumerate()
            .filter(|(_, r)| r.kind == RecordKind::Effect && r.payload.get("Chat").is_some())
            .nth(1)
            .unwrap()
            .0;
        let fork = journal
            .fork(
                parent.run_id,
                runvil_harness_journal::ForkPoint::Record(second_chat_at + 1),
                Some(launch()),
            )
            .unwrap();
        let failed = runvil_harness::Harness::new(
            host,
            prompt,
            fork.setup_offline(
                runvil_types::Error::unavailable(),
                Arc::new(tokio::time::sleep),
            ),
        )
        .run()
        .await
        .unwrap();
        assert!(failed.result.is_err());

        let q = InspectQuery::summary(failed.run_id, Some(journal_path.to_path_buf()));
        let ambig = inspect_run_json(&q, &Redactor::default()).await.unwrap();
        assert_eq!(ambig["failure"]["failing_section"], Value::Null, "{ambig}");
        assert_eq!(ambig["failure"]["replay_hint"], Value::Null, "{ambig}");

        let first_child = journal
            .records(failed.run_id)
            .unwrap()
            .into_iter()
            .find(|r| {
                r.kind == RecordKind::Effect
                    && (r.payload.get("Chat").is_some() || r.payload.get("Render").is_some())
            })
            .unwrap()
            .task_id;
        let mut child_q = q;
        child_q.task = Some(first_child);
        let scoped = inspect_run_json(&child_q, &Redactor::default())
            .await
            .unwrap();
        assert!(
            matches!(
                scoped["failure"]["failing_section"].as_str(),
                Some("InferA" | "InferB")
            ),
            "{scoped}"
        );
        assert!(scoped["failure"]["replay_hint"].is_string(), "{scoped}");
        assert_eq!(ambig["failure"]["failing_task"], "0", "{ambig}");
    }

    #[test]
    fn render_failed_and_open_tool_cut_helpers_classify_correctly() {
        assert!(is_error_answer(
            &json!({"RenderFailed": {"kind": "unavailable", "message": "offline"}})
        ));
        let stored_with_open_tool = vec![StoredRecord {
            record: Record {
                task_id: "0.0".into(),
                task_seq: 1,
                effect_id: Some(9),
                kind: RecordKind::Effect,
                payload: json!({"ToolCall": {"tool": "std/read", "args": {}}}),
            },
            answer: None,
        }];
        assert!(!is_safe_section_cut(&stored_with_open_tool, 1, None));
        assert!(!is_safe_section_cut(&[], 2, Some(1)));
        assert!(is_safe_section_cut(&[], 1, Some(1)));
    }

    #[tokio::test]
    async fn caught_call_and_child_task_errors_do_not_mislead_digest() {
        use std::sync::Arc;
        use tempfile::TempDir;

        let dir = TempDir::new().unwrap();
        let journal_path = dir.path().join("caught_sub.db");
        let journal = Journal::open(&journal_path).unwrap();
        let src = "---\nname: caught\ndescription: Caught child and call\nrunvil: 0\n---\n\n\
            ## Prepare\n\n```lua\n\
            local ok_call = pcall(call, 'BadSub')\n\
            assert(not ok_call)\n\
            local bad = tasks.spawn('BadTask')\n\
            local joined = tasks.join({ bad })[1]\n\
            assert(not joined.ok)\n\
            local quick = tasks.spawn('Quick')\n\
            tasks.join_any({ quick }, { timeout = 5 })\n\
            local infer_child = tasks.spawn('Infer')\n\
            tasks.join({ infer_child })\n\
            return 'ok'\n\
            ```\n\n\
            ### BadSub\n\n```lua\n\
            error('caught call failure')\n\
            ```\n\n\
            ### BadTask\n\n```lua\n\
            error('caught child failure')\n\
            ```\n\n\
            ### Quick\n\n```lua\n\
            return 'fast'\n\
            ```\n\n\
            ### Infer\n\n```lua\n\
            return models.infer('hello')\n\
            ```\n";
        let host = runvil_harness::Host::builder(runvil_harness::harness::FindTextPrompt::new(
            "caught.md",
            src,
        ))
        .build();
        let prompt = host.parse("caught.md").unwrap();
        let launch = || runvil_harness_journal::Launch {
            prompt: "caught.md".into(),
            args: "{}".into(),
            model: Some("mock/gpt-test".into()),
        };
        let parent = runvil_harness::Harness::new(
            host.clone(),
            prompt.clone(),
            journal
                .start(launch())
                .setup(stub_broker(), Arc::new(tokio::time::sleep)),
        )
        .run()
        .await
        .unwrap();
        assert_eq!(parent.result.unwrap(), "ok");

        let chat_at = journal
            .records(parent.run_id)
            .unwrap()
            .iter()
            .position(|r| r.kind == RecordKind::Effect && r.payload.get("Chat").is_some())
            .unwrap();
        let fork = journal
            .fork(
                parent.run_id,
                runvil_harness_journal::ForkPoint::Record(chat_at + 1),
                Some(launch()),
            )
            .unwrap();
        let failed = runvil_harness::Harness::new(
            host,
            prompt,
            fork.setup_offline(
                runvil_types::Error::unavailable(),
                Arc::new(tokio::time::sleep),
            ),
        )
        .run()
        .await
        .unwrap();
        assert!(failed.result.is_err());

        let q = InspectQuery::summary(failed.run_id, Some(journal_path));
        let unfiltered = inspect_run_json(&q, &Redactor::default()).await.unwrap();
        assert_eq!(
            unfiltered["failure"]["failing_section"], "Infer",
            "{unfiltered}"
        );
        assert!(
            unfiltered["failure"]["replay_hint"].is_string(),
            "{unfiltered}"
        );

        let mut bad_q = q;
        bad_q.task = Some("0.0".into());
        let bad_doc = inspect_run_json(&bad_q, &Redactor::default())
            .await
            .unwrap();
        assert_eq!(
            bad_doc["failure"]["failing_section"],
            Value::Null,
            "{bad_doc}"
        );
        assert_eq!(bad_doc["failure"]["replay_hint"], Value::Null, "{bad_doc}");
    }

    #[tokio::test]
    async fn same_task_caught_call_and_uncaught_step2_attribute_accurately() {
        use std::sync::Arc;
        use tempfile::TempDir;

        let dir = TempDir::new().unwrap();
        let journal_path = dir.path().join("same_task.db");
        let journal = Journal::open(&journal_path).unwrap();

        // 1. Same-task `pcall(call, 'BadSub')` followed by handoff refusal on `"0"`
        // attributes `"Prepare"`, not `"BadSub"`.
        let same_src = "---\nname: same\ndescription: Same task\nrunvil: 0\n---\n\n\
            ## Prepare\n\n```lua\n\
            local ok = pcall(call, 'BadSub')\n\
            assert(not ok)\n\
            return models.infer('hello')\n\
            ```\n\n\
            ### BadSub\n\n```lua\n\
            error('caught sub')\n\
            ```\n";
        let host = runvil_harness::Host::builder(runvil_harness::harness::FindTextPrompt::new(
            "same.md", same_src,
        ))
        .build();
        let prompt = host.parse("same.md").unwrap();
        let launch = || runvil_harness_journal::Launch {
            prompt: "same.md".into(),
            args: "{}".into(),
            model: Some("mock/gpt-test".into()),
        };
        let parent = runvil_harness::Harness::new(
            host.clone(),
            prompt.clone(),
            journal
                .start(launch())
                .setup(stub_broker(), Arc::new(tokio::time::sleep)),
        )
        .run()
        .await
        .unwrap();
        let chat_at = journal
            .records(parent.run_id)
            .unwrap()
            .iter()
            .position(|r| r.kind == RecordKind::Effect && r.payload.get("Chat").is_some())
            .unwrap();
        let fork = journal
            .fork(
                parent.run_id,
                runvil_harness_journal::ForkPoint::Record(chat_at + 1),
                Some(launch()),
            )
            .unwrap();
        let failed = runvil_harness::Harness::new(
            host,
            prompt,
            fork.setup_offline(
                runvil_types::Error::unavailable(),
                Arc::new(tokio::time::sleep),
            ),
        )
        .run()
        .await
        .unwrap();
        let doc = inspect_run_json(
            &InspectQuery::summary(failed.run_id, Some(journal_path.clone())),
            &Redactor::default(),
        )
        .await
        .unwrap();
        assert_eq!(doc["failure"]["failing_section"], "Prepare", "{doc}");
        assert!(
            doc["failure"]["replay_hint"]
                .as_str()
                .unwrap()
                .contains("until_before=\"Prepare\""),
            "{doc}"
        );
        verify_step2_and_render_failed_digests(&journal, &journal_path).await;
    }

    async fn verify_step2_and_render_failed_digests(journal: &Journal, journal_path: &Path) {
        use std::sync::Arc;

        // 2. Uncaught root error in `Step2` after handled `BadTask` in `Step1`.
        let step2_src = "---\nname: step2\ndescription: Step2\nrunvil: 0\n---\n\n\
            ## Step1\n\n```lua\n\
            local bad = tasks.spawn('BadTask')\n\
            assert(not tasks.join({ bad })[1].ok)\n\
            ```\n\n\
            ### BadTask\n\n```lua\n\
            error('handled')\n\
            ```\n\n\
            ## Step2\n\n```lua\n\
            error('uncaught step2')\n\
            ```\n";
        let host = runvil_harness::Host::builder(runvil_harness::harness::FindTextPrompt::new(
            "step2.md", step2_src,
        ))
        .build();
        let prompt = host.parse("step2.md").unwrap();
        let step2_run = runvil_harness::Harness::new(
            host,
            prompt,
            journal
                .start(runvil_harness_journal::Launch {
                    prompt: "step2.md".into(),
                    args: "{}".into(),
                    model: None,
                })
                .setup_offline(
                    runvil_types::Error::unavailable(),
                    Arc::new(tokio::time::sleep),
                ),
        )
        .run()
        .await
        .unwrap();
        let step2_doc = inspect_run_json(
            &InspectQuery::summary(step2_run.run_id, Some(journal_path.to_path_buf())),
            &Redactor::default(),
        )
        .await
        .unwrap();
        assert_eq!(
            step2_doc["failure"]["failing_section"], "Step2",
            "{step2_doc}"
        );
        verify_render_failed_digest(&journal.run_info(step2_run.run_id).unwrap(), journal_path);
    }

    fn verify_render_failed_digest(info: &RunInfo, journal_path: &Path) {
        // 3. `RenderFailed` recording before `lua_teardown_succeeded` + `run_failed`.
        let ev = |task: &str, seq: u32, payload: Value| StoredRecord {
            record: Record {
                task_id: task.into(),
                task_seq: seq,
                effect_id: None,
                kind: RecordKind::Event,
                payload,
            },
            answer: None,
        };
        let render_records = vec![
            ev(
                "0",
                1,
                json!({"kind": "section_started", "section": "Prepare"}),
            ),
            ev(
                "0.0",
                1,
                json!({"kind": "section_started", "section": "Infer"}),
            ),
            StoredRecord {
                record: Record {
                    task_id: "0.0".into(),
                    task_seq: 2,
                    effect_id: Some(1),
                    kind: RecordKind::Effect,
                    payload: json!({"Render": {"pack": "echo"}}),
                },
                answer: None,
            },
            StoredRecord {
                record: Record {
                    task_id: "0.0".into(),
                    task_seq: 3,
                    effect_id: Some(1),
                    kind: RecordKind::Answer,
                    payload: json!({"RenderFailed": {"kind": "unavailable", "message": "offline"}}),
                },
                answer: None,
            },
            ev(
                "0.0",
                4,
                json!({"kind": "lua_teardown_succeeded", "section": "Infer"}),
            ),
            ev(
                "0",
                2,
                json!({"kind": "lua_teardown_succeeded", "section": "Prepare"}),
            ),
            ev("0", 3, json!({"kind": "run_failed", "section": "step2"})),
        ];
        let digest = build_failure_digest(
            info,
            &render_records,
            None,
            journal_path,
            &InspectQuery::summary(info.id, Some(journal_path.to_path_buf())),
            &Redactor::default(),
        );
        assert_eq!(digest["failing_section"], "Infer", "{digest}");
        assert_eq!(digest["failing_task"], "0.0", "{digest}");
        assert!(digest["replay_hint"].is_string(), "{digest}");

        let interrupted_digest = build_failure_digest(
            info,
            &render_records,
            Some(0),
            journal_path,
            &InspectQuery::summary(info.id, Some(journal_path.to_path_buf())),
            &Redactor::default(),
        );
        assert_eq!(interrupted_digest["failing_section"], "Infer");
        assert_eq!(interrupted_digest["replay_hint"], Value::Null);
    }

    #[tokio::test]
    async fn caught_call_before_teardown_and_recursive_same_name_call_attribute_accurately() {
        use std::sync::Arc;
        use tempfile::TempDir;

        let dir = TempDir::new().unwrap();
        let journal_path = dir.path().join("edge_calls.db");
        let journal = Journal::open(&journal_path).unwrap();

        // 1. Fresh offline refusal immediately after `pcall(call, 'BadSub')` attributes `Prepare`.
        let fresh_src = "---\nname: fresh\ndescription: Fresh\nrunvil: 0\n---\n\n\
            ## Prepare\n\n```lua\n\
            local ok = pcall(call, 'BadSub')\n\
            assert(not ok)\n\
            return models.infer('hello')\n\
            ```\n\n\
            ### BadSub\n\n```lua\n\
            error('caught')\n\
            ```\n";
        let host = runvil_harness::Host::builder(runvil_harness::harness::FindTextPrompt::new(
            "fresh.md", fresh_src,
        ))
        .build();
        let prompt = host.parse("fresh.md").unwrap();
        let fresh_failed = runvil_harness::Harness::new(
            host,
            prompt,
            journal
                .start(runvil_harness_journal::Launch {
                    prompt: "fresh.md".into(),
                    args: "{}".into(),
                    model: None,
                })
                .setup_offline(
                    runvil_types::Error::unavailable(),
                    Arc::new(tokio::time::sleep),
                ),
        )
        .run()
        .await
        .unwrap();
        let fresh_doc = inspect_run_json(
            &InspectQuery::summary(fresh_failed.run_id, Some(journal_path.clone())),
            &Redactor::default(),
        )
        .await
        .unwrap();
        assert_eq!(
            fresh_doc["failure"]["failing_section"], "Prepare",
            "{fresh_doc}"
        );

        // 2. Recursive same-named `call('Walk')` completing inner frame does not double-pop outer `Walk`.
        let rec_src = "---\nname: rec\ndescription: Rec\nrunvil: 0\n---\n\n\
            ## Walk\n\n```lua\n\
            if store.read('entered') == nil then\n\
              store.write('entered', '1')\n\
              call('Walk')\n\
              error('outer walk failed')\n\
            end\n\
            return 'inner ok'\n\
            ```\n";
        let rec_host = runvil_harness::Host::builder(runvil_harness::harness::FindTextPrompt::new(
            "rec.md", rec_src,
        ))
        .build();
        let rec_prompt = rec_host.parse("rec.md").unwrap();
        let rec_failed = runvil_harness::Harness::new(
            rec_host,
            rec_prompt,
            journal
                .start(runvil_harness_journal::Launch {
                    prompt: "rec.md".into(),
                    args: "{}".into(),
                    model: None,
                })
                .setup_offline(
                    runvil_types::Error::unavailable(),
                    Arc::new(tokio::time::sleep),
                ),
        )
        .run()
        .await
        .unwrap();
        let rec_doc = inspect_run_json(
            &InspectQuery::summary(rec_failed.run_id, Some(journal_path.clone())),
            &Redactor::default(),
        )
        .await
        .unwrap();
        assert_eq!(rec_doc["failure"]["failing_section"], "Walk", "{rec_doc}");
        assert_eq!(rec_doc["failure"]["occurrence"], 1, "{rec_doc}");
        verify_caught_call_after_child_spawn(&journal, &journal_path).await;
    }

    async fn verify_caught_call_after_child_spawn(journal: &Journal, journal_path: &Path) {
        use std::sync::Arc;

        // 3. Spawn child -> inline `store.write` -> `pcall(call, 'BadSub')` -> `tasks.join` handoff refusal.
        let src = "---\nname: post\ndescription: Post\nrunvil: 0\n---\n\n\
            ## Prepare\n\n```lua\n\
            local child = tasks.spawn('Infer')\n\
            store.write('k', 'v')\n\
            local ok = pcall(call, 'BadSub')\n\
            assert(not ok)\n\
            tasks.join({ child })\n\
            return 'ok'\n\
            ```\n\n\
            ### BadSub\n\n```lua\n\
            error('caught')\n\
            ```\n\n\
            ### Infer\n\n```lua\n\
            return models.infer('hello')\n\
            ```\n";
        let host = runvil_harness::Host::builder(runvil_harness::harness::FindTextPrompt::new(
            "post.md", src,
        ))
        .build();
        let prompt = host.parse("post.md").unwrap();
        let launch = || runvil_harness_journal::Launch {
            prompt: "post.md".into(),
            args: "{}".into(),
            model: Some("mock/gpt-test".into()),
        };
        let parent = runvil_harness::Harness::new(
            host.clone(),
            prompt.clone(),
            journal
                .start(launch())
                .setup(stub_broker(), Arc::new(tokio::time::sleep)),
        )
        .run()
        .await
        .unwrap();
        let chat_ans = journal
            .records(parent.run_id)
            .unwrap()
            .iter()
            .position(|r| r.kind == RecordKind::Answer && r.payload.get("Chat").is_some())
            .unwrap();
        let fork = journal
            .fork(
                parent.run_id,
                runvil_harness_journal::ForkPoint::Record(chat_ans),
                Some(launch()),
            )
            .unwrap();
        let failed = runvil_harness::Harness::new(
            host,
            prompt,
            fork.setup_offline(
                runvil_types::Error::unavailable(),
                Arc::new(tokio::time::sleep),
            ),
        )
        .run()
        .await
        .unwrap();
        let doc = inspect_run_json(
            &InspectQuery::summary(failed.run_id, Some(journal_path.to_path_buf())),
            &Redactor::default(),
        )
        .await
        .unwrap();
        assert_eq!(doc["failure"]["failing_section"], "Infer", "{doc}");
    }
}
