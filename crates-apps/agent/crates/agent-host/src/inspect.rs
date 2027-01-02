//! Windowed journal inspection for the CLI and headless callers.
//!
//! ## Invariants
//!
//! - Replay files and extract details from the original records before compacting them.
//! - Redact before truncating. Only an explicit export writes original file bytes.

mod recording;
mod usage;

pub use recording::{export_recording, inspect_recording};

use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};

use runvil_harness::harness::{Record, RecordKind, RunId};
use runvil_harness_journal::{
    Journal, MaterializedFiles, RecordingOptions, RunInfo, RunStatus, RunUsageReport, SectionSpan,
    StoredRecord,
};
use runvil_host::providers::format_model_label;
use runvil_types::{InferenceOptions, ModelDescriptor, ModelId, Timestamp};
use serde::Deserialize as _;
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
                    let answer = row.answer.as_ref()?;
                    let target = answer.get("attribution")?;
                    Some((
                        (row.record.task_id.as_str(), row.record.effect_id?),
                        (target, answer.pointer("/Ok/dispatch_model")),
                    ))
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

fn dispatch_label(
    target: &Value,
    dispatch: Option<&Value>,
    chat: Option<&Value>,
) -> Option<String> {
    let options = target
        .get("effective")
        .and_then(|value| InferenceOptions::deserialize(value).ok());
    let slug = target.get("slug").and_then(Value::as_str);
    let info = dispatch
        .and_then(|value| ModelDescriptor::deserialize(value).ok())
        .or_else(|| {
            let info = ModelDescriptor::deserialize(chat?.pointer("/binding/render_info")?).ok()?;
            let id = info.id();
            (slug? == format!("{}/{}", id.server(), id.name())).then_some(info)
        })
        .or_else(|| {
            // A failed rebound call can have only its dispatch identity. Use
            // the shared formatter without borrowing the old context badge.
            let (server, model) = slug?.split_once('/')?;
            let id = ModelId::new(server, model).ok()?;
            let info = ModelDescriptor::new(id, "", None, None);
            Some(info.with_provider(target.get("provider")?.as_str()?))
        })?;
    Some(format_model_label(&info, options.as_ref()))
}

fn round_json(
    seq: usize,
    sr: &StoredRecord,
    attribution: Option<(&Value, Option<&Value>)>,
    redactor: &Redactor,
    max_bytes: usize,
) -> Value {
    let compact = &sr.record.payload["Chat"];
    let mut row = record_header(
        seq,
        &sr.record,
        redactor.redact_str(&sr.record.task_id).into_owned(),
    );
    let chat = sr.answer.as_ref().and_then(|request| request.get("Chat"));
    if let Some((target, dispatch)) = attribution {
        let mut enriched = target.clone();
        if let Some(label) = dispatch_label(target, dispatch, chat) {
            enriched["display_name"] = Value::String(label);
        }
        row.insert(
            "attribution".into(),
            bounded(redactor.redact_json(&enriched), max_bytes),
        );
    }
    // When request detail is absent, fall back to the compact record. Never
    // resolve a missing binding against a current catalog or invent schemas.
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
        drop(journal);
        let mut fields = self.render_archive(
            recording.manifest.take(),
            &recording.records,
            &views,
            redactor,
        )?;
        let files = recording_files(&mut recording)?;
        let mut timeline = recording.section_timeline();
        timeline.retain(|span| task_matches(task, &span.task_id));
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
                build_failure_digest(&info, &stored, &timeline, &path, self, redactor),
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

fn build_failure_digest(
    info: &RunInfo,
    stored: &[StoredRecord],
    timeline: &[SectionSpan],
    journal_path: &Path,
    query: &InspectQuery,
    redactor: &Redactor,
) -> Value {
    let mut terminal = None;
    let mut anomalies = VecDeque::with_capacity(MAX_FAILURE_ANOMALIES);

    for (seq, sr) in stored.iter().enumerate() {
        let rec = &sr.record;
        if !task_matches(query.task.as_deref(), &rec.task_id) {
            continue;
        }
        if rec.kind == RecordKind::Event
            && matches!(
                rec.payload.get("kind").and_then(Value::as_str),
                Some(
                    "run_failed"
                        | "section_failed"
                        | "lua_chunk_failed"
                        | "model_turn_failed"
                        | "tool_call_failed"
                )
            )
        {
            terminal = Some((seq, sr));
        } else if rec.kind != RecordKind::Answer || !is_error_answer(&rec.payload) {
            continue;
        }
        if anomalies.len() == MAX_FAILURE_ANOMALIES {
            anomalies.pop_front();
        }
        anomalies.push_back((seq, sr));
    }

    let failing = terminal.or_else(|| anomalies.back().copied());
    let span = failing.and_then(|(seq, sr)| {
        timeline
            .iter()
            .rev()
            .find(|span| span.start_seq <= seq && span.task_id == sr.record.task_id)
    });
    let occurrence = span.map(|span| {
        timeline
            .iter()
            .filter(|other| {
                other.start_seq <= span.start_seq
                    && other.section == span.section
                    && other.task_id == span.task_id
            })
            .count()
    });
    let replay_hint = span
        .zip(occurrence)
        .filter(|(span, _)| !span.section.is_empty())
        .map(|(span, n)| {
            format!(
                "To retry the edited section, call runvil_replay with journal={}, \
             run_id={}, prompt=\"path/to/edited.md\", until_before={:?}, until_task={:?}, \
             occurrence={n}. Replace the prompt path. Live work can repeat writes.",
                json!(journal_path.to_string_lossy()),
                info.id.get(),
                span.section,
                span.task_id,
            )
        });
    let render = |(seq, sr)| record_json(seq, sr, redactor, query.preview_limit());

    json!({
        "status": info.status.as_str(),
        "result": info.result,
        "failing_seq": failing.map(|(seq, _)| seq),
        "failing_task": failing.map(|(_, sr)| &sr.record.task_id),
        "failing_section": span.map(|span| &span.section),
        "occurrence": occurrence,
        "terminal_event": terminal.map(render),
        "recent_errors": anomalies.into_iter().map(render).collect::<Vec<_>>(),
        "replay_hint": replay_hint,
    })
}

fn is_error_answer(payload: &Value) -> bool {
    let Some(obj) = payload.as_object() else {
        return false;
    };
    obj.values().any(|inner| {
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
    fn badges_follow_the_answer_and_only_use_matching_request_metadata() {
        let descriptor = |name: &str| {
            ModelDescriptor::new(
                ModelId::new("local", "judge").unwrap(),
                "",
                std::num::NonZeroU32::new(1_048_576),
                None,
            )
            .with_display_name(name)
        };
        let dispatch = json!(descriptor("Live"));
        let chat = json!({"binding":{"render_info":descriptor("Saved")}});
        for (effort, badge) in [("low", "Low"), ("high", "High")] {
            let mut target = json!({"slug":"local/judge","provider":"local","requested_model":"judge","effective":{"effort":effort}});
            assert_eq!(
                dispatch_label(&target, Some(&dispatch), Some(&chat)).unwrap(),
                format!("Live 1M {badge}")
            );
            assert_eq!(
                dispatch_label(&target, None, Some(&chat)).unwrap(),
                format!("Saved 1M {badge}")
            );
            target["slug"] = json!("other/judge");
            assert_eq!(
                dispatch_label(&target, None, Some(&chat)).unwrap(),
                format!("Judge {badge}")
            );
        }
    }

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
}
