//! Breakpoint conditions and live record observation for debugging runs.

use std::collections::HashMap;

use runvil_harness::event::Event;
use runvil_harness::harness::{Record, RecordKind, RunId, RunMeta, StopAt};
use runvil_harness::vfs::VfsOp;
use runvil_types::Error;
use serde::Deserialize;
use serde_json::Value;

use crate::vfs;

/// A call can ask for more files until its own answer lands. Counting
/// receipts alone would let a breakpoint split that call and repeat a write.
#[derive(Default)]
pub(crate) struct SafePause {
    pending: HashMap<u64, Pending>,
    drops: u32,
    invalid: Option<&'static str>,
}

struct Pending {
    task: String,
    seq: u32,
    kind: PendingKind,
}

enum PendingKind {
    Tool,
    File { parent: Option<u64>, writing: bool },
}

impl SafePause {
    /// A stop and the drops it reaches must replay together.
    pub(crate) fn stop(&mut self, stop: StopAt) {
        if self.drops != 0 {
            self.invalid = Some("overlapping stop groups");
        }
        self.drops = stop.reached;
    }

    pub(crate) fn observe(&mut self, record: &Record) -> bool {
        if self.invalid.is_none() {
            self.invalid = self.track(record).err();
        }
        self.blocked().is_none()
    }

    pub(crate) fn blocked(&self) -> Option<&'static str> {
        if self.invalid.is_some() {
            self.invalid
        } else if self.drops != 0 {
            Some("incomplete stop and drop group")
        } else if self.pending.is_empty() {
            None
        } else {
            Some("unanswered tool call or file operation")
        }
    }

    fn track(&mut self, record: &Record) -> Result<(), &'static str> {
        if self.drops != 0 {
            if record.kind != RecordKind::Answer || record.payload != "Dropped" {
                return Err("expected a dropped answer after a stop");
            }
            self.drops -= 1;
        }
        match record.kind {
            RecordKind::Event => Ok(()),
            RecordKind::Effect => self.issued(record),
            RecordKind::Answer => self.answered(record),
        }
    }

    fn issued(&mut self, record: &Record) -> Result<(), &'static str> {
        let kind = if let Some(file) = record.payload.get("Vfs") {
            let parent = match (file.get("call"), file.get("store")) {
                (Some(call), None) => {
                    let id = call.as_u64().ok_or("invalid file parent id")?;
                    let tool = self.pending.get(&id).ok_or("missing file parent")?;
                    if !matches!(tool.kind, PendingKind::Tool) || tool.task != record.task_id {
                        return Err("file request belongs to a different call");
                    }
                    Some(id)
                }
                (None, Some(Value::String(store))) if !store.is_empty() => None,
                _ => return Err("invalid file owner"),
            };
            let op = file.get("op").ok_or("missing file operation")?;
            if VfsOp::deserialize(op).is_err() {
                return Err("unrecognized file operation");
            }
            PendingKind::File {
                parent,
                writing: !vfs::is_read(op),
            }
        } else if record.payload.get("ToolCall").is_some() {
            PendingKind::Tool
        } else {
            // In particular, an unanswered inference round may be retried.
            return Ok(());
        };
        let id = record.effect_id.ok_or("missing tool or file effect id")?;
        let pending = Pending {
            task: record.task_id.clone(),
            seq: record.task_seq,
            kind,
        };
        if self.pending.insert(id, pending).is_some() {
            return Err("duplicate tool or file effect id");
        }
        Ok(())
    }

    fn answered(&mut self, record: &Record) -> Result<(), &'static str> {
        let payload = &record.payload;
        let Some(request) = record.effect_id.and_then(|id| self.pending.remove(&id)) else {
            if ["ToolCall", "Vfs", "VfsReceipt"]
                .into_iter()
                .any(|kind| payload.get(kind).is_some())
            {
                return Err("tool or file answer without a request");
            }
            return Ok(());
        };
        if request.task != record.task_id || request.seq != record.task_seq {
            return Err("tool or file answer has different task provenance");
        }
        let PendingKind::File { parent, writing } = request.kind else {
            return if payload == "Dropped" || payload.get("ToolCall").is_some() {
                Ok(())
            } else {
                Err("expected a tool answer")
            };
        };
        if let Some(id) = parent
            && !self.pending.contains_key(&id)
        {
            return Err("file answer after its parent closed");
        }
        if payload == "Dropped" {
            return if parent.is_some() && writing {
                Err("uncertain file mutation")
            } else {
                Ok(())
            };
        }
        let (kind, success) = if parent.is_some() {
            ("VfsReceipt", "Done")
        } else {
            ("Vfs", "Unit")
        };
        let result = payload.get(kind).ok_or("wrong file answer kind")?;
        match (result.get("Ok"), result.get("Err")) {
            (None, Some(_)) => Ok(()),
            (Some(_), None) if !writing => Ok(()),
            (Some(tag), None) if tag == success => Ok(()),
            _ => Err("invalid file operation result"),
        }
    }
}

/// Condition that pauses a live run once matched.
///
/// Breakpoints only fire on live records after any recorded prefix has finished
/// replaying. A match during a tool call or file operation waits for the
/// first safe boundary across all tasks. The session persists the clean
/// prefix length (`pause_seq`) so the run can be stepped or forked later.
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
/// the journal for [`runvil_harness::harness::RunRecorder`].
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
