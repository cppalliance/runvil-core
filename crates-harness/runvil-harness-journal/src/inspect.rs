//! Run inspection, section timelines, token usage summaries, and store/VFS materialization from recorded logs.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};

use runvil_context::uncached_prompt_tokens;
use runvil_harness::harness::{Record, RecordKind, RunId};
use runvil_types::{InferenceMetrics, Timestamp, TokenUsage};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::JournalError;
use crate::journal::Launch;
use crate::vfs;

mod materialize;
pub(crate) use materialize::Materializer;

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
    /// Launch parameters (prompt, args, model label).
    pub launch: Launch,
    /// Wall-clock start of this execution, distinct from the parent's replay clock.
    pub started_at: Timestamp,
    /// Run completion timestamp, if ended.
    pub ended_at: Option<Timestamp>,
    /// Current or terminal status.
    pub status: RunStatus,
    /// Output text, error message, or breakpoint summary once ended.
    pub result: Option<String>,
    /// Parent run id if this run was created via [`crate::Journal::fork`].
    pub parent_run_id: Option<RunId>,
    /// Inherited record count. Stays zero until the entire prefix matches.
    pub replayed_records: u64,
    /// Clean prefix cutoff recorded when a breakpoint paused this run.
    pub paused_at_seq: Option<u64>,
    /// Total number of records visible in this run, including inherited records.
    pub record_count: usize,
}

/// Selects the history prefix and archives for [`crate::Journal::recording`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RecordingOptions {
    /// Exclusive record position, clipped to the run length. `None` reads all records.
    pub end: Option<usize>,
    /// Include the run's manifest and prompt sources.
    pub manifest: bool,
    /// Include the saved final files, independent of the record cutoff.
    pub outputs: bool,
}

/// Owned run data read from one journal snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunRecording {
    /// Metadata for the full run, even when reading a prefix.
    pub info: RunInfo,
    /// Selected records in logical order, starting at position zero.
    pub records: Vec<StoredRecord>,
    /// Archived setup and sources, if requested and available.
    pub manifest: Option<Value>,
    /// Saved final files, if requested and available. Pauses use the clean cutoff.
    pub outputs: Option<MaterializedFiles>,
}

impl RunRecording {
    /// Summarizes the selected records using this snapshot's replay boundary.
    #[must_use]
    pub fn usage_report(&self, task_filter: Option<&str>) -> RunUsageReport {
        summarize_usage(&self.records, None, task_filter)
            .with_replayed_records(self.info.replayed_records)
    }

    /// Reconstructs files from the selected records, including any pause cleanup.
    ///
    /// # Errors
    /// Returns an error for inconsistent file history.
    pub fn materialize(&self) -> Result<MaterializedFiles, JournalError> {
        MaterializedFiles::reconstruct(self.records.iter().map(|row| &row.record))
    }

    /// Builds the section timeline without copying record payloads.
    #[must_use]
    pub fn section_timeline(&self) -> Vec<SectionSpan> {
        timeline(self.records.iter().map(|row| &row.record))
    }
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

/// One compact journal record together with its full detail payload, if any.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredRecord {
    /// Recorded event, effect, or answer entry.
    pub record: Record,
    /// Request details for effects, serialized results for answers (including
    /// ordered output, reasoning and metrics), or additional event metadata.
    pub answer: Option<Value>,
}

impl StoredRecord {
    /// Extracts typed [`InferenceMetrics`] when this record is a completed `Chat` answer
    /// carrying persisted metrics.
    #[must_use]
    pub fn metrics(&self) -> Option<InferenceMetrics> {
        let raw = self.raw_chat_metrics()?;
        serde_json::from_value::<InferenceMetrics>(raw.clone()).ok()
    }

    /// Returns the raw non-empty `metrics` JSON object when this record is a completed
    /// `Chat` answer with recorded metrics.
    #[must_use]
    pub fn metrics_json(&self) -> Option<&Value> {
        self.raw_chat_metrics()
    }

    fn raw_chat_metrics(&self) -> Option<&Value> {
        if self.record.kind != RecordKind::Answer || self.record.payload.get("Chat").is_none() {
            return None;
        }
        let is_non_empty_object = |val: &&Value| val.as_object().is_some_and(|map| !map.is_empty());
        self.answer
            .as_ref()
            .and_then(|ans| ans.pointer("/Ok/metrics"))
            .filter(is_non_empty_object)
            .or_else(|| {
                self.record
                    .payload
                    .pointer("/Chat/Ok/metrics")
                    .filter(is_non_empty_object)
            })
    }
}

/// Aggregated model call counts, token counts, and client-side wall latencies.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TokenTotals {
    /// Number of completed `Chat` answers (`Ok`).
    pub calls: u64,
    /// Number of failed `Chat` answers (`Err`).
    pub failed_calls: u64,
    /// Total prompt tokens across completed calls (including cached tokens).
    pub prompt_tokens: u64,
    /// Prompt tokens served from prefix cache across completed calls.
    pub cached_tokens: u64,
    /// Uncached prompt tokens (`prompt_tokens.saturating_sub(cached_tokens)` summed per call).
    pub uncached_prompt_tokens: u64,
    /// Generated completion tokens across completed calls.
    pub completion_tokens: u64,
    /// Reasoning tokens reported across completed calls.
    pub reasoning_tokens: u64,
    /// Total tokens reported across completed calls (`usage.total_tokens`).
    pub total_tokens: u64,
    /// Sum of client end-to-end latencies in milliseconds (`client.e2e_ms`) across calls.
    pub model_ms: f64,
    /// Maximum single-call client end-to-end latency in milliseconds (`client.e2e_ms`).
    pub max_call_ms: f64,
}

impl TokenTotals {
    /// Returns cached prompt tokens as a percentage (`0.0..=100.0`) of `prompt_tokens`.
    #[must_use]
    pub fn cache_hit_pct(&self) -> f64 {
        runvil_context::cached_percent(self.prompt_tokens, self.cached_tokens)
    }
}

#[derive(Default)]
struct UsageAccum {
    calls: u64,
    failed_calls: u64,
    tokens: runvil_context::TokenTotals,
    model_ms: f64,
    max_call_ms: f64,
}

impl UsageAccum {
    fn record_call(&mut self, usage: Option<&TokenUsage>, e2e_ms: Option<f64>) {
        self.calls += 1;
        if let Some(usage) = usage {
            self.tokens.record(usage);
        }
        if let Some(ms) = e2e_ms {
            self.model_ms += ms;
            self.max_call_ms = self.max_call_ms.max(ms);
        }
    }

    fn finish(self) -> TokenTotals {
        TokenTotals {
            calls: self.calls,
            failed_calls: self.failed_calls,
            prompt_tokens: self.tokens.prompt_tokens(),
            cached_tokens: self.tokens.cached_tokens(),
            uncached_prompt_tokens: self.tokens.uncached_prompt_tokens(),
            completion_tokens: self.tokens.completion_tokens(),
            reasoning_tokens: self.tokens.reasoning_tokens(),
            total_tokens: self.tokens.total_tokens(),
            model_ms: self.model_ms,
            max_call_ms: self.max_call_ms,
        }
    }
}

/// Token accounting and client timing for one completed `Chat` answer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CallUsage {
    /// Record index (`seq`) of the `Chat` [`RecordKind::Answer`].
    pub seq: usize,
    /// Effect identifier linking this answer to its [`RecordKind::Effect`], if present.
    pub effect_id: Option<u64>,
    /// Task identifier (for example `"0"` or `"0.1"`).
    pub task_id: String,
    /// Active section heading when the `Chat` effect ran (empty for the preamble).
    pub section: String,
    /// Model identifier reported on the completion, if present.
    pub model: Option<String>,
    /// Prompt tokens (including cached tokens).
    pub prompt_tokens: u32,
    /// Prompt tokens served from prefix cache.
    pub cached_tokens: u32,
    /// Uncached prompt tokens (`prompt_tokens.saturating_sub(cached_tokens)`).
    pub uncached_prompt_tokens: u32,
    /// Generated completion tokens.
    pub completion_tokens: u32,
    /// Reasoning tokens reported by the backend.
    pub reasoning_tokens: u32,
    /// Total tokens reported by the backend (`usage.total_tokens`).
    pub total_tokens: u32,
    /// End-to-end client latency in milliseconds (`client.e2e_ms`).
    pub e2e_ms: Option<f64>,
    /// Time-to-first-token client latency in milliseconds (`client.ttft_ms`).
    pub ttft_ms: Option<f64>,
}

/// Aggregated token, tool-call, and latency usage for one section heading across tasks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SectionUsage {
    /// Section heading text (empty string `""` for the preamble).
    pub section: String,
    /// Number of distinct `task_id`s that entered or executed effects in this section.
    pub tasks: usize,
    /// Number of `section_started` events recorded for this section.
    pub spans: usize,
    /// Total `ToolCall` effects issued in this section across matching tasks.
    pub tool_calls: usize,
    /// Aggregated model call and token metrics for this section.
    pub usage: TokenTotals,
}

impl SectionUsage {
    /// Returns the section heading, or `"(preamble)"` when `section` is empty.
    #[must_use]
    pub fn display_name(&self) -> &str {
        if self.section.is_empty() {
            "(preamble)"
        } else {
            &self.section
        }
    }
}

/// Token, tool-call, and latency usage breakdown for a run or record prefix.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RunUsageReport {
    /// Number of distinct matching `task_id`s observed in the inspected slice.
    pub tasks: usize,
    /// Grand totals across all matching sections and tasks.
    pub totals: TokenTotals,
    /// Total `ToolCall` effects issued across matching tasks.
    pub tool_calls: usize,
    /// Completed `Chat` answers replayed from a parent prefix (`seq < replayed_records`).
    pub replayed_calls: u64,
    /// Completed `Chat` answers executed live in this run (`seq >= replayed_records`).
    pub live_calls: u64,
    /// Per-section usage aggregated in first-seen section execution order.
    pub sections: Vec<SectionUsage>,
    /// Individual completed `Chat` calls ordered by ascending answer `seq`.
    pub calls: Vec<CallUsage>,
}

impl RunUsageReport {
    /// Splits `totals.calls` into `replayed_calls` and `live_calls` using `replayed_records`
    /// from [`RunInfo`].
    #[must_use]
    pub fn with_replayed_records(mut self, replayed_records: u64) -> Self {
        let replayed = self
            .calls
            .iter()
            .filter(|call| u64::try_from(call.seq).is_ok_and(|seq| seq < replayed_records))
            .count();
        let replayed_u64 = u64::try_from(replayed).unwrap_or(u64::MAX);
        self.replayed_calls = replayed_u64;
        self.live_calls = self.totals.calls.saturating_sub(replayed_u64);
        self
    }
}

/// Reconstructed snapshot of every prompt store and virtual tool filesystem at a
/// point in a recorded run.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MaterializedFiles {
    /// Per-chain prompt stores: chain id (such as `"0"` or `"0.0"`) ->
    /// relative store path -> exact file bytes.
    pub stores: BTreeMap<String, BTreeMap<String, Vec<u8>>>,
    /// Tool output evidence: relative path -> exact bytes. A mutation with
    /// an unknown external baseline cannot establish a file's full contents.
    pub vfs: BTreeMap<String, Vec<u8>>,
}

impl MaterializedFiles {
    /// Reconstructs successful changes through the exclusive record cutoff.
    /// Pending, failed and dropped operations have no confirmed output.
    ///
    /// # Errors
    ///
    /// Returns an error for malformed file records or changes that could not
    /// have succeeded on the reconstructed private store.
    pub fn from_records(
        records: &[Record],
        up_to_seq: Option<usize>,
    ) -> Result<Self, JournalError> {
        Self::reconstruct(records.iter().take(up_to_seq.unwrap_or(records.len())))
    }

    fn reconstruct<'a>(records: impl Iterator<Item = &'a Record>) -> Result<Self, JournalError> {
        let mut builder = Materializer::default();
        for record in records {
            builder.push(record)?;
        }
        Ok(builder.finish()?.0)
    }

    /// Writes every reconstructed store file under `<dir>/store/<chain_id>/...`
    /// and every tool VFS file under `<dir>/vfs/...`.
    ///
    /// Returns all exported paths relative to `dir`, sorted, including existing
    /// regular files with identical bytes. Existing files and links are never
    /// overwritten. Use a trusted export directory.
    ///
    /// # Errors
    ///
    /// Returns [`JournalError::Io`] if a file conflicts or file I/O fails,
    /// or [`JournalError::Corrupt`] if a recorded path breaks the portable
    /// export rules, even if the original store accepted it.
    pub fn export(&self, dir: &Path) -> Result<Vec<PathBuf>, JournalError> {
        let mut entries = BTreeMap::new();
        for (chain_id, files) in &self.stores {
            let safe_chain = sanitize_relative(chain_id)?;
            if safe_chain.components().count() != 1 {
                return Err(JournalError::Corrupt("invalid store chain".to_owned()));
            }
            for (rel_path, bytes) in files {
                let safe_rel = sanitize_relative(rel_path)?;
                let rel_out = PathBuf::from("store").join(&safe_chain).join(&safe_rel);
                entries.insert(rel_out, bytes);
            }
        }
        for (rel_path, bytes) in &self.vfs {
            let safe_rel = sanitize_relative(rel_path)?;
            let rel_out = PathBuf::from("vfs").join(&safe_rel);
            entries.insert(rel_out, bytes);
        }
        if !entries.is_empty() {
            fs::create_dir_all(dir).map_err(|source| export_dir_error(dir, source))?;
            check_export_dir(dir)?;
            for (relative, bytes) in &entries {
                write_exported_file(dir, relative, bytes)?;
            }
        }
        Ok(entries.into_keys().collect())
    }
}

/// Reconstructs files up to `up_to_seq` (exclusive, or all records when `None`).
/// This compatibility helper returns an empty snapshot on inconsistent history.
/// Use [`MaterializedFiles::from_records`] to distinguish errors from empty output.
#[must_use]
pub fn materialize_records(records: &[Record], up_to_seq: Option<usize>) -> MaterializedFiles {
    MaterializedFiles::from_records(records, up_to_seq).unwrap_or_default()
}

/// Computes an ordered section timeline across all tasks in `records`.
#[must_use]
pub fn section_timeline(records: &[Record]) -> Vec<SectionSpan> {
    timeline(records.iter())
}

fn timeline<'a>(records: impl Iterator<Item = &'a Record>) -> Vec<SectionSpan> {
    let mut spans = Vec::<SectionSpan>::new();
    let mut active = HashMap::<String, Vec<usize>>::new();

    for (seq, record) in records.enumerate() {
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

struct SectionAccum {
    section: String,
    task_set: HashSet<String>,
    spans: usize,
    tool_calls: usize,
    usage: UsageAccum,
}

fn ensure_section_accum<'a>(
    section: &str,
    task_id: &str,
    indices: &mut HashMap<String, usize>,
    builders: &'a mut Vec<SectionAccum>,
) -> &'a mut SectionAccum {
    let idx = if let Some(&existing) = indices.get(section) {
        existing
    } else {
        let next = builders.len();
        indices.insert(section.to_owned(), next);
        builders.push(SectionAccum {
            section: section.to_owned(),
            task_set: HashSet::new(),
            spans: 0,
            tool_calls: 0,
            usage: UsageAccum::default(),
        });
        next
    };
    builders[idx].task_set.insert(task_id.to_owned());
    &mut builders[idx]
}

/// Summarizes model token counts, cache hit rates, reasoning tokens, tool calls,
/// and per-call client latencies across `records` up to `up_to_seq` (exclusive
/// record count, or all records when `None`), optionally restricted to `task_filter`.
#[must_use]
pub fn summarize_usage(
    records: &[StoredRecord],
    up_to_seq: Option<usize>,
    task_filter: Option<&str>,
) -> RunUsageReport {
    let limit = up_to_seq.map_or(records.len(), |n| n.min(records.len()));
    let slice = &records[..limit];

    let mut active = HashMap::<String, Vec<String>>::new();
    let mut chat_by_effect_id = HashMap::<(String, u64), String>::new();
    let mut chat_by_task_seq = HashMap::<(String, u32), String>::new();
    let mut section_indices = HashMap::<String, usize>::new();
    let mut section_builders = Vec::<SectionAccum>::new();
    let mut run_tasks = HashSet::<String>::new();

    let mut totals = UsageAccum::default();
    let mut total_tool_calls = 0usize;
    let mut calls = Vec::<CallUsage>::new();

    for (seq, stored) in slice.iter().enumerate() {
        let record = &stored.record;
        if task_filter.is_some_and(|expected| record.task_id != expected) {
            continue;
        }
        run_tasks.insert(record.task_id.clone());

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
                        active
                            .entry(record.task_id.clone())
                            .or_default()
                            .push(section.to_owned());
                        let acc = ensure_section_accum(
                            section,
                            &record.task_id,
                            &mut section_indices,
                            &mut section_builders,
                        );
                        acc.spans += 1;
                    }
                    Some("section_finished") => {
                        if let Some(stack) = active.get_mut(&record.task_id) {
                            stack.pop();
                        }
                    }
                    _ => {}
                }
            }
            RecordKind::Effect => {
                let cur_section = active
                    .get(&record.task_id)
                    .and_then(|stack| stack.last())
                    .map_or("", String::as_str)
                    .to_owned();
                if record.payload.get("Chat").is_some() {
                    ensure_section_accum(
                        &cur_section,
                        &record.task_id,
                        &mut section_indices,
                        &mut section_builders,
                    );
                    if let Some(eid) = record.effect_id {
                        chat_by_effect_id
                            .insert((record.task_id.clone(), eid), cur_section.clone());
                    }
                    chat_by_task_seq.insert((record.task_id.clone(), record.task_seq), cur_section);
                } else if record.payload.get("ToolCall").is_some() {
                    total_tool_calls += 1;
                    let acc = ensure_section_accum(
                        &cur_section,
                        &record.task_id,
                        &mut section_indices,
                        &mut section_builders,
                    );
                    acc.tool_calls += 1;
                }
            }
            RecordKind::Answer => {
                let Some(chat_payload) = record.payload.get("Chat") else {
                    continue;
                };
                let section = record
                    .effect_id
                    .and_then(|eid| {
                        chat_by_effect_id
                            .get(&(record.task_id.clone(), eid))
                            .cloned()
                    })
                    .or_else(|| {
                        chat_by_task_seq
                            .get(&(record.task_id.clone(), record.task_seq))
                            .cloned()
                    })
                    .or_else(|| {
                        active
                            .get(&record.task_id)
                            .and_then(|stack| stack.last())
                            .cloned()
                    })
                    .unwrap_or_default();

                let is_err = chat_payload.get("Err").is_some()
                    || (chat_payload.get("Ok").is_none()
                        && stored
                            .answer
                            .as_ref()
                            .and_then(|ans| ans.get("Err"))
                            .is_some());
                if is_err {
                    totals.failed_calls += 1;
                    let acc = ensure_section_accum(
                        &section,
                        &record.task_id,
                        &mut section_indices,
                        &mut section_builders,
                    );
                    acc.usage.failed_calls += 1;
                    continue;
                }

                let model = stored
                    .answer
                    .as_ref()
                    .and_then(|ans| ans.pointer("/Ok/model"))
                    .and_then(Value::as_str)
                    .or_else(|| chat_payload.pointer("/Ok/model").and_then(Value::as_str))
                    .map(str::to_owned);
                let metrics = stored.metrics();
                let usage = metrics.as_ref().and_then(|m| m.usage.as_ref());
                let client = metrics.as_ref().and_then(|m| m.client.as_ref());
                let e2e_ms = client.map(|c| c.e2e_ms).filter(|v| v.is_finite());
                let ttft_ms = client.and_then(|c| c.ttft_ms).filter(|v| v.is_finite());

                let call = CallUsage {
                    seq,
                    effect_id: record.effect_id,
                    task_id: record.task_id.clone(),
                    section: section.clone(),
                    model,
                    prompt_tokens: usage.map_or(0, |u| u.prompt_tokens),
                    cached_tokens: usage.and_then(|u| u.cached_tokens).unwrap_or(0),
                    uncached_prompt_tokens: usage.map_or(0, uncached_prompt_tokens),
                    completion_tokens: usage.map_or(0, |u| u.completion_tokens),
                    reasoning_tokens: usage.and_then(|u| u.reasoning_tokens).unwrap_or(0),
                    total_tokens: usage.map_or(0, |u| u.total_tokens),
                    e2e_ms,
                    ttft_ms,
                };

                totals.record_call(usage, e2e_ms);
                let acc = ensure_section_accum(
                    &section,
                    &record.task_id,
                    &mut section_indices,
                    &mut section_builders,
                );
                acc.usage.record_call(usage, e2e_ms);
                calls.push(call);
            }
        }
    }

    let sections = section_builders
        .into_iter()
        .map(|acc| SectionUsage {
            section: acc.section,
            tasks: acc.task_set.len(),
            spans: acc.spans,
            tool_calls: acc.tool_calls,
            usage: acc.usage.finish(),
        })
        .collect();

    let live_calls = totals.calls;
    RunUsageReport {
        tasks: run_tasks.len(),
        totals: totals.finish(),
        tool_calls: total_tool_calls,
        replayed_calls: 0,
        live_calls,
        sections,
        calls,
    }
}

fn sanitize_relative(raw: &str) -> Result<PathBuf, JournalError> {
    // Apply the same portable constraints even when exporting a database
    // created on a different OS. In particular, disallow Windows data streams.
    for part in raw.split('/') {
        let stem = part
            .split('.')
            .next()
            .unwrap_or(part)
            .trim_end()
            .to_ascii_uppercase();
        let numbered = stem
            .strip_prefix("COM")
            .or_else(|| stem.strip_prefix("LPT"));
        if part.is_empty()
            || part.ends_with(['.', ' '])
            || part.contains(['\\', ':'])
            || part.chars().any(char::is_control)
            || matches!(
                stem.as_str(),
                "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
            )
            || numbered.is_some_and(|n| n.chars().count() == 1 && "0123456789¹²³".contains(n))
        {
            return Err(JournalError::Corrupt(format!(
                "unsafe recorded path: {raw:?}"
            )));
        }
    }
    Ok(PathBuf::from(raw))
}

fn is_link(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    {
        metadata.is_symlink()
    }
}

fn export_dir_error(path: &Path, source: io::Error) -> JournalError {
    JournalError::Io {
        context: format!("create export directory {}", path.display()),
        source,
    }
}

fn check_export_dir(path: &Path) -> Result<(), JournalError> {
    let metadata = fs::symlink_metadata(path).map_err(|source| JournalError::Io {
        context: format!("check export directory {}", path.display()),
        source,
    })?;
    if !metadata.is_dir() || is_link(&metadata) {
        return Err(JournalError::Corrupt(format!(
            "unsafe export directory {}",
            path.display()
        )));
    }
    Ok(())
}

fn write_exported_file(root: &Path, rel: &Path, bytes: &[u8]) -> Result<(), JournalError> {
    let mut dir = root.to_path_buf();
    if let Some(parent) = rel.parent() {
        for part in parent {
            dir.push(part);
            match fs::create_dir(&dir) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    check_export_dir(&dir)?;
                }
                Err(error) => return Err(export_dir_error(&dir, error)),
            }
        }
    }
    let target = root.join(rel);
    let failed = |source| JournalError::Io {
        context: format!("write exported file {}", target.display()),
        source,
    };
    match fs::File::create_new(&target) {
        Ok(mut file) => file.write_all(bytes).map_err(failed),
        Err(error)
            if error.kind() == io::ErrorKind::AlreadyExists
                && identical_export(&target, bytes).map_err(failed)? =>
        {
            Ok(())
        }
        Err(error) => Err(failed(error)),
    }
}

fn identical_export(path: &Path, bytes: &[u8]) -> io::Result<bool> {
    let entry = fs::symlink_metadata(path)?;
    if !entry.is_file() || is_link(&entry) || u64::try_from(bytes.len()) != Ok(entry.len()) {
        return Ok(false);
    }
    let mut options = fs::File::options();
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        const FILE_SHARE_READ: u32 = 1;
        options
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .share_mode(FILE_SHARE_READ);
    }
    let mut file = options.read(true).open(path)?;
    let opened = file.metadata()?;
    if !opened.is_file() || is_link(&opened) || opened.len() != entry.len() {
        return Ok(false);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if opened.nlink() != 1 || (opened.dev(), opened.ino()) != (entry.dev(), entry.ino()) {
            return Ok(false);
        }
    }
    let mut buffer = [0; 8192];
    for chunk in bytes.chunks(buffer.len()) {
        file.read_exact(&mut buffer[..chunk.len()])?;
        if &buffer[..chunk.len()] != chunk {
            return Ok(false);
        }
    }
    Ok(file.read(&mut buffer[..1])? == 0)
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
    use runvil_context::InferenceResponse;
    use runvil_harness::effect::EffectAnswer;
    use runvil_harness::harness::{Record, RecordKind};
    use runvil_types::{ClientTimings, InferenceMetrics, TokenUsage};
    use serde_json::json;

    use super::{
        StoredRecord, TokenTotals, materialize_records, section_timeline, summarize_usage,
    };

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
            payload: json!({ "Vfs": { "Ok": "Unit" } }),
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

    fn stored_event(task: &str, task_seq: u32, kind: &str, section: &str) -> StoredRecord {
        StoredRecord {
            record: Record {
                task_id: task.to_owned(),
                task_seq,
                kind: RecordKind::Event,
                effect_id: None,
                payload: json!({ "kind": kind, "section": section }),
            },
            answer: None,
        }
    }

    fn stored_chat_effect(task: &str, task_seq: u32, effect_id: u64, round: u64) -> StoredRecord {
        StoredRecord {
            record: Record {
                task_id: task.to_owned(),
                task_seq,
                kind: RecordKind::Effect,
                effect_id: Some(effect_id),
                payload: json!({ "Chat": { "round": round } }),
            },
            answer: None,
        }
    }

    struct ChatFixture<'a> {
        task: &'a str,
        task_seq: u32,
        effect_id: u64,
        model: &'a str,
        prompt_tokens: u32,
        cached_tokens: Option<u32>,
        completion_tokens: u32,
        reasoning_tokens: Option<u32>,
        e2e_ms: f64,
        ttft_ms: Option<f64>,
    }

    fn stored_chat_ok(spec: &ChatFixture<'_>) -> StoredRecord {
        let total = spec.prompt_tokens + spec.completion_tokens;
        let usage = TokenUsage::new(spec.prompt_tokens, spec.completion_tokens, total)
            .with_cached_tokens(spec.cached_tokens)
            .with_reasoning_tokens(spec.reasoning_tokens);
        let client = ClientTimings::new(spec.e2e_ms).with_ttft_ms(spec.ttft_ms);
        let metrics = InferenceMetrics::new()
            .with_usage(Some(usage))
            .with_client(Some(client));
        let response = InferenceResponse::text(spec.model, "ok")
            .unwrap()
            .with_metrics(metrics);
        let model = Box::new(runvil_types::ModelDescriptor::new(
            runvil_types::ModelId::new("test", spec.model).unwrap(),
            "test",
            None,
            None,
        ));
        let result = EffectAnswer::Chat(Ok((Box::new(response), model)));
        StoredRecord {
            record: Record {
                task_id: spec.task.to_owned(),
                task_seq: spec.task_seq,
                kind: RecordKind::Answer,
                effect_id: Some(spec.effect_id),
                payload: result.record(),
            },
            answer: crate::history_codec::answer(&result, None).unwrap(),
        }
    }

    fn stored_tool_effect(task: &str, task_seq: u32, effect_id: u64, tool: &str) -> StoredRecord {
        StoredRecord {
            record: Record {
                task_id: task.to_owned(),
                task_seq,
                kind: RecordKind::Effect,
                effect_id: Some(effect_id),
                payload: json!({ "ToolCall": { "tool": tool, "args": {} } }),
            },
            answer: None,
        }
    }

    fn stored_tool_ok(task: &str, task_seq: u32, effect_id: u64) -> StoredRecord {
        StoredRecord {
            record: Record {
                task_id: task.to_owned(),
                task_seq,
                kind: RecordKind::Answer,
                effect_id: Some(effect_id),
                payload: json!({ "ToolCall": { "Ok": { "text": "done", "trust": "trusted" } } }),
            },
            answer: Some(json!({ "Ok": { "text": "done", "trust": "Trusted" } })),
        }
    }

    #[test]
    fn summarizes_preamble_fanout_sections_cutoffs_filters_and_replay_counts() {
        let records = vec![
            // Preamble on task 0 (explicit empty section heading)
            stored_event("0", 0, "section_started", ""),
            stored_chat_effect("0", 1, 1, 1),
            stored_chat_ok(&ChatFixture {
                task: "0",
                task_seq: 1,
                effect_id: 1,
                model: "gemini-2.5-pro",
                prompt_tokens: 1_000,
                cached_tokens: None,
                completion_tokens: 200,
                reasoning_tokens: Some(120),
                e2e_ms: 1_500.0,
                ttft_ms: Some(250.0),
            }),
            stored_event("0", 2, "section_finished", ""),
            // Fanout Worker across arms 0.0 and 0.1 with interleaved effects + tool call + failed + dropped
            stored_event("0.0", 0, "section_started", "Worker"),
            stored_event("0.1", 0, "section_started", "Worker"),
            stored_tool_effect("0.0", 1, 2, "web/search"),
            stored_tool_ok("0.0", 1, 2),
            stored_chat_effect("0.0", 2, 3, 2),
            stored_chat_effect("0.1", 1, 4, 3),
            stored_chat_ok(&ChatFixture {
                task: "0.1",
                task_seq: 1,
                effect_id: 4,
                model: "gemini-2.5-pro",
                prompt_tokens: 5_000,
                cached_tokens: Some(4_000),
                completion_tokens: 800,
                reasoning_tokens: Some(600),
                e2e_ms: 4_200.0,
                ttft_ms: Some(400.0),
            }),
            stored_chat_ok(&ChatFixture {
                task: "0.0",
                task_seq: 2,
                effect_id: 3,
                model: "gemini-2.5-pro",
                prompt_tokens: 4_000,
                cached_tokens: Some(3_000),
                completion_tokens: 500,
                reasoning_tokens: Some(300),
                e2e_ms: 2_800.0,
                ttft_ms: Some(310.0),
            }),
            // Failed Chat answer in Worker on 0.1
            stored_chat_effect("0.1", 2, 5, 4),
            StoredRecord {
                record: Record {
                    task_id: String::from("0.1"),
                    task_seq: 2,
                    kind: RecordKind::Answer,
                    effect_id: Some(5),
                    payload: json!({ "Chat": { "Err": { "kind": "timeout", "message": "timed out" } } }),
                },
                answer: Some(
                    json!({ "Err": { "code": "timeout", "message": "timed out", "prose": "timed out" } }),
                ),
            },
            // Dropped answer (should be ignored)
            stored_chat_effect("0.0", 3, 6, 5),
            StoredRecord {
                record: Record {
                    task_id: String::from("0.0"),
                    task_seq: 3,
                    kind: RecordKind::Answer,
                    effect_id: Some(6),
                    payload: json!("Dropped"),
                },
                answer: None,
            },
            stored_event("0.0", 4, "section_finished", "Worker"),
            stored_event("0.1", 3, "section_finished", "Worker"),
            // Final Synthesis on task 0
            stored_event("0", 3, "section_started", "Synthesis"),
            stored_chat_effect("0", 4, 7, 6),
            stored_chat_ok(&ChatFixture {
                task: "0",
                task_seq: 4,
                effect_id: 7,
                model: "gemini-2.5-pro",
                prompt_tokens: 10_000,
                cached_tokens: Some(8_000),
                completion_tokens: 1_500,
                reasoning_tokens: Some(1_000),
                e2e_ms: 6_500.0,
                ttft_ms: Some(520.0),
            }),
            stored_event("0", 5, "section_finished", "Synthesis"),
        ];

        assert!(records[2].metrics().is_some());
        assert!(records[2].metrics_json().is_some());
        // ToolCall answer has {"Ok": ...} in answer, must NOT return Chat metrics.
        assert!(records[7].metrics().is_none());
        assert!(records[7].metrics_json().is_none());

        let report = summarize_usage(&records, None, None).with_replayed_records(18);
        assert_eq!(report.tasks, 3);
        assert_eq!(report.tool_calls, 1);
        assert_eq!(report.totals.calls, 4);
        assert_eq!(report.totals.failed_calls, 1);
        assert_eq!(report.replayed_calls, 3);
        assert_eq!(report.live_calls, 1);
        assert_eq!(report.totals.prompt_tokens, 20_000);
        assert_eq!(report.totals.cached_tokens, 15_000);
        assert_eq!(report.totals.uncached_prompt_tokens, 5_000);
        assert!((report.totals.cache_hit_pct() - 75.0).abs() < 1e-9);
        assert_eq!(report.totals.completion_tokens, 3_000);
        assert_eq!(report.totals.reasoning_tokens, 2_020);
        assert_eq!(report.totals.total_tokens, 23_000);
        assert!((report.totals.model_ms - 15_000.0).abs() < 1e-9);
        assert!((report.totals.max_call_ms - 6_500.0).abs() < 1e-9);

        assert_eq!(report.sections.len(), 3);
        assert_eq!(report.sections[0].section, "");
        assert_eq!(report.sections[0].display_name(), "(preamble)");
        assert_eq!(report.sections[0].tasks, 1);
        assert_eq!(report.sections[0].spans, 1);
        assert_eq!(report.sections[0].usage.calls, 1);

        assert_eq!(report.sections[1].section, "Worker");
        assert_eq!(report.sections[1].display_name(), "Worker");
        assert_eq!(report.sections[1].tasks, 2);
        assert_eq!(report.sections[1].spans, 2);
        assert_eq!(report.sections[1].tool_calls, 1);
        assert_eq!(report.sections[1].usage.calls, 2);
        assert_eq!(report.sections[1].usage.failed_calls, 1);
        assert_eq!(report.sections[1].usage.uncached_prompt_tokens, 2_000);
        assert_eq!(report.sections[1].usage.cached_tokens, 7_000);
        assert!((report.sections[1].usage.max_call_ms - 4_200.0).abs() < 1e-9);

        assert_eq!(report.sections[2].section, "Synthesis");
        assert_eq!(report.sections[2].tasks, 1);
        assert_eq!(report.sections[2].usage.calls, 1);

        // Task filter: strictly arm 0.1
        let arm_only = summarize_usage(&records, None, Some("0.1"));
        assert_eq!(arm_only.tasks, 1);
        assert_eq!(arm_only.totals.calls, 1);
        assert_eq!(arm_only.totals.failed_calls, 1);
        assert_eq!(arm_only.totals.uncached_prompt_tokens, 1_000);
        assert_eq!(arm_only.sections.len(), 1);
        assert_eq!(arm_only.sections[0].section, "Worker");
        assert_eq!(arm_only.sections[0].tasks, 1);

        // Cutoff slice: up_to_seq = 11 includes preamble answer (seq 2) and 0.1's answer (seq 10),
        // excluding 0.0's answer at seq 11 and Synthesis.
        let prefix = summarize_usage(&records, Some(11), None);
        assert_eq!(prefix.totals.calls, 2);
        assert_eq!(prefix.totals.prompt_tokens, 6_000);
        assert_eq!(prefix.totals.cached_tokens, 4_000);
        assert_eq!(prefix.totals.uncached_prompt_tokens, 2_000);

        // Zero prompt tokens yields 0.0% cache hit without NaN, and cached > prompt clamps to 100.0%.
        assert!(TokenTotals::default().cache_hit_pct().abs() < 1e-9);
        let over_cached = TokenTotals {
            prompt_tokens: 1_000,
            cached_tokens: 1_250,
            ..TokenTotals::default()
        };
        assert!((over_cached.cache_hit_pct() - 100.0).abs() < 1e-9);
    }

    #[test]
    fn missing_usage_counts_as_a_call_and_excess_cache_stays_local_to_each_call() {
        let answer = |seq: u32, usage: Option<TokenUsage>| StoredRecord {
            record: Record {
                task_id: String::from("0"),
                task_seq: seq,
                kind: RecordKind::Answer,
                effect_id: Some(u64::from(seq)),
                payload: json!({ "Chat": { "Ok": {} } }),
            },
            answer: Some(json!({ "Ok": { "metrics": { "usage": usage } } })),
        };
        let records = [
            answer(
                1,
                Some(TokenUsage::new(10, 2, 13).with_cached_tokens(Some(20))),
            ),
            answer(2, None),
            answer(3, Some(TokenUsage::new(10, 1, 11))),
        ];
        let report = summarize_usage(&records, None, None);
        assert_eq!(report.totals.calls, 3);
        assert_eq!(report.totals.uncached_prompt_tokens, 10);
        assert_eq!(report.totals.total_tokens, 24);
        assert_eq!(report.sections[0].usage, report.totals);
        assert_eq!(report.calls[0].uncached_prompt_tokens, 0);
        assert_eq!(report.calls[1].total_tokens, 0);
        assert_eq!(report.calls[2].uncached_prompt_tokens, 10);
    }

    #[test]
    fn chat_metrics_falls_back_past_null_or_empty_sidecar_and_rejects_empty_objects() {
        let fallback_record = StoredRecord {
            record: Record {
                task_id: String::from("0"),
                task_seq: 1,
                kind: RecordKind::Answer,
                effect_id: Some(1),
                payload: json!({
                    "Chat": {
                        "Ok": {
                            "model": "gpt-5",
                            "metrics": {
                                "usage": {
                                    "prompt_tokens": 500,
                                    "completion_tokens": 100,
                                    "total_tokens": 600
                                }
                            }
                        }
                    }
                }),
            },
            answer: Some(json!({
                "Ok": {
                    "model": "gpt-5",
                    "metrics": null
                }
            })),
        };
        assert_eq!(
            fallback_record
                .metrics()
                .and_then(|m| m.usage)
                .map(|u| u.prompt_tokens),
            Some(500)
        );
        assert!(fallback_record.metrics_json().is_some());

        let empty_metrics = StoredRecord {
            record: Record {
                task_id: String::from("0"),
                task_seq: 2,
                kind: RecordKind::Answer,
                effect_id: Some(2),
                payload: json!({
                    "Chat": {
                        "Ok": {
                            "model": "gpt-5",
                            "metrics": {}
                        }
                    }
                }),
            },
            answer: Some(json!({
                "Ok": {
                    "model": "gpt-5",
                    "metrics": {}
                }
            })),
        };
        assert!(empty_metrics.metrics().is_none());
        assert!(empty_metrics.metrics_json().is_none());
    }
}
