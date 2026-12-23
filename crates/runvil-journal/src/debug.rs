//! Breakpoint conditions and live record observation for debugging runs.

use runvil::Error;
use runvil::event::Event;
use runvil::harness::{Record, RecordKind, RunId, RunMeta};

/// Condition that pauses a live run once matched.
///
/// Breakpoints only fire on live records after any recorded prefix has finished
/// replaying. When a condition fires, the session cancels the underlying
/// Harness before the step's pending effects start, and persists the exact
/// clean prefix length (`pause_seq`) so the run can be stepped or forked later.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum StopCondition {
    /// Pause when a live `SectionStarted` event enters `section` (optionally
    /// restricted to one `task_id`, such as `"0.1"` for a fanout arm).
    BeforeSection {
        /// Section heading name to match.
        section: String,
        /// Optional task id filter; `None` matches any task.
        task_id: Option<String>,
    },
    /// Pause when a live `SectionFinished` event exits `section` (optionally
    /// restricted to one `task_id`).
    AfterSection {
        /// Section heading name to match.
        section: String,
        /// Optional task id filter; `None` matches any task.
        task_id: Option<String>,
    },
    /// Pause on the first live `SectionFinished` event (optionally restricted
    /// to one `task_id`). Used for single-section stepping.
    NextSection {
        /// Optional task id filter; `None` matches any task.
        task_id: Option<String>,
    },
    /// Pause right after the first live non-render effect answer completes
    /// (model round, tool call, timer, or VFS operation). Used for single-effect
    /// stepping.
    NextEffect {
        /// Optional task id filter; `None` matches any task.
        task_id: Option<String>,
    },
    /// Pause after `count` live records have been appended.
    AfterRecords(usize),
}

/// Details recorded when a [`StopCondition`] pauses a run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BreakpointHit {
    /// The condition that matched.
    pub condition: StopCondition,
    /// Number of records in the clean prefix at the pause boundary
    /// (`0..pause_seq`), excluding any cancellation tail.
    pub pause_seq: u64,
    /// Task id of the record that matched.
    pub task_id: String,
    /// Section heading of the matching event, when the match was an event.
    pub section: Option<String>,
    /// Human-readable description of why the run paused.
    pub reason: String,
}

impl StopCondition {
    pub(crate) fn evaluate(
        &self,
        seq: u64,
        live_records: usize,
        record: &Record,
        event: Option<&Event>,
    ) -> Option<BreakpointHit> {
        match self {
            Self::BeforeSection { section, task_id } => {
                if !task_matches(task_id.as_deref(), &record.task_id) {
                    return None;
                }
                let matched = matches!(
                    event,
                    Some(Event::SectionStarted { section: name, .. }) if name == section
                ) || (event.is_none()
                    && record.kind == RecordKind::Event
                    && record.payload.get("kind").and_then(|v| v.as_str())
                        == Some("section_started")
                    && record.payload.get("section").and_then(|v| v.as_str())
                        == Some(section.as_str()));
                matched.then(|| BreakpointHit {
                    condition: self.clone(),
                    pause_seq: seq,
                    task_id: record.task_id.clone(),
                    section: Some(section.clone()),
                    reason: format!(
                        "paused before section {section:?} on task {} (at record {seq})",
                        record.task_id
                    ),
                })
            }
            Self::AfterSection { section, task_id } => {
                if !task_matches(task_id.as_deref(), &record.task_id) {
                    return None;
                }
                let matched = matches!(
                    event,
                    Some(Event::SectionFinished { section: name, .. }) if name == section
                ) || (event.is_none()
                    && record.kind == RecordKind::Event
                    && record.payload.get("kind").and_then(|v| v.as_str())
                        == Some("section_finished")
                    && record.payload.get("section").and_then(|v| v.as_str())
                        == Some(section.as_str()));
                matched.then(|| BreakpointHit {
                    condition: self.clone(),
                    pause_seq: seq.saturating_add(1),
                    task_id: record.task_id.clone(),
                    section: Some(section.clone()),
                    reason: format!(
                        "paused after section {section:?} on task {} (at record {})",
                        record.task_id,
                        seq.saturating_add(1)
                    ),
                })
            }
            Self::NextSection { task_id } => {
                if !task_matches(task_id.as_deref(), &record.task_id) {
                    return None;
                }
                let section_name = match event {
                    Some(Event::SectionFinished { section, .. }) => Some(section.clone()),
                    None if record.kind == RecordKind::Event
                        && record.payload.get("kind").and_then(|v| v.as_str())
                            == Some("section_finished") =>
                    {
                        record
                            .payload
                            .get("section")
                            .and_then(|v| v.as_str())
                            .map(str::to_owned)
                    }
                    _ => None,
                }?;
                Some(BreakpointHit {
                    condition: self.clone(),
                    pause_seq: seq.saturating_add(1),
                    task_id: record.task_id.clone(),
                    section: Some(section_name.clone()),
                    reason: format!(
                        "stepped section {section_name:?} on task {} (at record {})",
                        record.task_id,
                        seq.saturating_add(1)
                    ),
                })
            }
            Self::NextEffect { task_id } => {
                if !task_matches(task_id.as_deref(), &record.task_id)
                    || record.kind != RecordKind::Answer
                {
                    return None;
                }
                if record.payload == "Dropped" || record.payload.get("Render").is_some() {
                    return None;
                }
                let label = effect_answer_label(&record.payload);
                Some(BreakpointHit {
                    condition: self.clone(),
                    pause_seq: seq.saturating_add(1),
                    task_id: record.task_id.clone(),
                    section: None,
                    reason: format!(
                        "stepped {label} on task {} (at record {})",
                        record.task_id,
                        seq.saturating_add(1)
                    ),
                })
            }
            Self::AfterRecords(count) => {
                (*count > 0 && live_records >= *count).then(|| BreakpointHit {
                    condition: self.clone(),
                    pause_seq: seq.saturating_add(1),
                    task_id: record.task_id.clone(),
                    section: event.map(|ev| ev.section().to_owned()),
                    reason: format!(
                        "paused after {live_records} live records (at record {})",
                        seq.saturating_add(1)
                    ),
                })
            }
        }
    }
}

fn task_matches(filter: Option<&str>, actual: &str) -> bool {
    filter.is_none_or(|expected| expected == actual)
}

fn effect_answer_label(payload: &serde_json::Value) -> &'static str {
    if payload.get("Chat").is_some() {
        "chat effect"
    } else if payload.get("ToolCall").is_some() {
        "tool_call effect"
    } else if payload.get("Vfs").is_some() || payload.get("VfsReceipt").is_some() {
        "vfs effect"
    } else if payload == "Timer" {
        "timer effect"
    } else {
        "effect"
    }
}

/// Callback invoked for each recorded entry during a journaled run.
///
/// Hosts use this to stream live or replayed trace logs without competing with
/// the journal for [`runvil::harness::RunRecorder`].
pub trait RecordObserver: Send + Sync {
    /// Called once when the run opens at the journal.
    fn on_run_start(&self, _run: RunId, _meta: &RunMeta) {}

    /// Called for each record observed by the journal, whether replayed from a
    /// prior log (`replayed == true`) or newly produced (`replayed == false`).
    fn on_record(
        &self,
        run: RunId,
        seq: u64,
        record: &Record,
        event: Option<&Event>,
        replayed: bool,
    );

    /// Called once when the run finishes at the journal.
    fn on_run_end(&self, _run: RunId, _result: &Result<String, Error>) {}
}
