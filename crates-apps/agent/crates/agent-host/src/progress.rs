//! External run cancellation (`RunCancel`) and live progress telemetry
//! (`RunProgress`, `ProgressSnapshot`) shared by CLI and daemon hosts.

use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};

use runvil_harness::event::Event;
use runvil_harness::harness::{Record, RecordKind, RecordObserver, RunId, RunMeta, StopAt};
use runvil_types::Error;
use serde::Serialize;
use serde_json::Value;
use tokio::sync::{Notify, watch};

use crate::redact::Redactor;

const MAX_RECENT_LOGS: usize = 10;
const MAX_LOG_CHARS: usize = 240;
const MAX_PREVIEW_BYTES: usize = 4096;

/// Cloneable external cancellation handle passed to [`crate::execute_shared`].
#[derive(Clone)]
pub struct RunCancel {
    tx: Arc<watch::Sender<bool>>,
    rx: watch::Receiver<bool>,
}

impl fmt::Debug for RunCancel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RunCancel")
            .field("canceled", &self.is_canceled())
            .finish()
    }
}

impl Default for RunCancel {
    fn default() -> Self {
        Self::new()
    }
}

impl RunCancel {
    /// Creates an uncanceled [`RunCancel`] token.
    #[must_use]
    pub fn new() -> Self {
        let (tx, rx) = watch::channel(false);
        Self {
            tx: Arc::new(tx),
            rx,
        }
    }

    /// Triggers cancellation for every clone sharing this handle.
    pub fn cancel(&self) {
        let _ = self.tx.send(true);
    }

    /// Returns `true` if [`Self::cancel`] has been called.
    #[must_use]
    pub fn is_canceled(&self) -> bool {
        *self.rx.borrow()
    }

    /// Order a short, synchronous swap against `cancel`. The read lock
    /// keeps cancellation from completing between the check and the swap.
    /// The closure must not block or call back into this token.
    pub(crate) fn while_active<T>(&self, swap: impl FnOnce() -> T) -> Result<T, Error> {
        let canceled = self.rx.borrow();
        if *canceled {
            return Err(Error::canceled());
        }
        Ok(swap())
    }

    /// Resolves once [`Self::cancel`] has been triggered.
    pub async fn canceled(&self) {
        let mut rx = self.rx.clone();
        if *rx.borrow_and_update() {
            return;
        }
        while rx.changed().await.is_ok() {
            if *rx.borrow() {
                return;
            }
        }
        std::future::pending::<()>().await;
    }
}

/// Point-in-time live telemetry for a running or completed prompt job.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ProgressSnapshot {
    /// Name of the currently executing prompt section, if known.
    pub current_section: Option<String>,
    /// Number of sections finished so far.
    pub completed_sections: u64,
    /// Number of completed model inference rounds.
    pub rounds: u64,
    /// Number of tool calls issued so far.
    pub tool_calls: u64,
    /// Cumulative prompt tokens reported by model completions.
    pub prompt_tokens: u64,
    /// Cumulative completion tokens reported by model completions.
    pub completion_tokens: u64,
    /// Cumulative cached prompt tokens reported by model completions.
    pub cached_tokens: u64,
    /// Most recent redacted log/milestone lines (capped at 10).
    pub recent_logs: Vec<String>,
    /// Strictly increasing update counter (suitable for MCP progress tokens).
    pub sequence: u64,
    /// Concise human-readable status line.
    pub last_message: String,
}

struct ProgressInner {
    state: Mutex<ProgressSnapshot>,
    notify: Notify,
}

/// Thread-safe live progress tracker updated during [`crate::execute_shared`].
#[derive(Clone)]
pub struct RunProgress {
    inner: Arc<ProgressInner>,
    pub(crate) redactor: Option<Redactor>,
}

impl fmt::Debug for RunProgress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RunProgress")
            .field("snapshot", &self.snapshot())
            .finish()
    }
}

impl Default for RunProgress {
    fn default() -> Self {
        Self::new()
    }
}

impl RunProgress {
    /// Creates an empty [`RunProgress`] tracker.
    #[must_use]
    pub fn new() -> Self {
        Self {
            redactor: None,
            inner: Arc::new(ProgressInner {
                state: Mutex::new(ProgressSnapshot::default()),
                notify: Notify::new(),
            }),
        }
    }

    /// Share one job's redaction rules while execution is active. Keep the
    /// original tracker for the completed job so it retains only telemetry.
    #[must_use]
    pub fn with_redactor(&self, redactor: Redactor) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
            redactor: Some(redactor),
        }
    }

    /// Scrub job metadata again after lazy service activation.
    #[must_use]
    pub fn redact_label(&self, label: &str) -> String {
        self.redactor.as_ref().map_or_else(
            || label.to_owned(),
            |redactor| redactor.redact_str(label).into_owned(),
        )
    }

    /// Returns a cloned snapshot of the current telemetry state.
    #[must_use]
    pub fn snapshot(&self) -> ProgressSnapshot {
        self.inner
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Waits until [`ProgressSnapshot::sequence`] advances past `after_seq`.
    pub async fn wait_after(&self, after_seq: u64) -> ProgressSnapshot {
        loop {
            let notified = self.inner.notify.notified();
            let snap = self.snapshot();
            if snap.sequence > after_seq {
                return snap;
            }
            notified.await;
        }
    }

    /// Records a custom milestone message (such as `"starting"` or `"done"`).
    pub fn note(&self, message: impl Into<String>) {
        let mut guard = self
            .inner
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        guard.sequence = guard.sequence.saturating_add(1);
        guard.last_message = message.into();
        drop(guard);
        self.inner.notify.notify_waiters();
    }

    /// A preview is disposable. Drop oversized chunks whole so the input
    /// limit cannot cut a credential in half before redaction.
    pub(crate) fn tool_output(&self, id: u64, text: &str, redactor: &Redactor) {
        if text.len() > MAX_PREVIEW_BYTES {
            return;
        }
        let Some(clean) = redactor.try_redact_str(text) else {
            return;
        };
        let clean = clean.trim();
        if clean.is_empty() {
            return;
        }
        let label = format!("Tool {id} (untrusted): ");
        let preview: String = label
            .chars()
            .chain(clean.escape_debug())
            .take(MAX_LOG_CHARS)
            .collect();
        let Ok(mut state) = self.inner.state.try_lock() else {
            return;
        };
        state.sequence = state.sequence.saturating_add(1);
        state.last_message.clone_from(&preview);
        remember_log(&mut state, preview);
        drop(state);
        self.inner.notify.notify_waiters();
    }

    fn observe_record(&self, record: &Record, redactor: &Redactor) {
        let mut guard = self
            .inner
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);

        let changed = match record.kind {
            // The Harness already serialized the event into this record.
            RecordKind::Event => apply_payload_event(&mut guard, &record.payload, redactor),
            RecordKind::Effect => {
                if record.payload.get("ToolCall").is_none() {
                    return;
                }
                guard.tool_calls = guard.tool_calls.saturating_add(1);
                true
            }
            RecordKind::Answer => {
                if record.payload.pointer("/Chat/Ok").is_none() {
                    return;
                }
                guard.rounds = guard.rounds.saturating_add(1);
                true
            }
        };

        if changed {
            guard.sequence = guard.sequence.saturating_add(1);
            guard.last_message = format_summary_line(&guard);
            drop(guard);
            self.inner.notify.notify_waiters();
        }
    }
}

fn apply_payload_event(snap: &mut ProgressSnapshot, payload: &Value, redactor: &Redactor) -> bool {
    let Some(kind) = payload.get("kind").and_then(Value::as_str) else {
        return false;
    };
    match kind {
        "section_started" => {
            if let Some(name) = payload.get("section").and_then(Value::as_str) {
                snap.current_section = Some(redactor.redact_str(name).into_owned());
                push_log(snap, &format!("section started: {name}"), redactor);
                return true;
            }
            false
        }
        "section_finished" => {
            snap.completed_sections = snap.completed_sections.saturating_add(1);
            true
        }
        // The compact Chat answer identifies the completed round. The
        // assistant reply event contains its provider's measurements.
        "assistant_reply" => {
            let Some(usage) = payload.pointer("/metrics/usage") else {
                return false;
            };
            accumulate_chat_tokens(snap, usage);
            true
        }
        "lua" | "log" => {
            if let Some(msg) = payload
                .get("message")
                .or_else(|| payload.get("text"))
                .and_then(Value::as_str)
            {
                push_log(snap, msg, redactor);
                return true;
            }
            false
        }
        "tool_call_failed" | "model_turn_failed" | "run_failed" => {
            let msg = payload
                .get("message")
                .or_else(|| payload.get("error").and_then(|e| e.get("message")))
                .and_then(Value::as_str)
                .unwrap_or(kind);
            push_log(snap, &format!("{kind}: {msg}"), redactor);
            true
        }
        _ => false,
    }
}

fn accumulate_chat_tokens(snap: &mut ProgressSnapshot, usage: &Value) {
    if let Some(pt) = usage.get("prompt_tokens").and_then(Value::as_u64) {
        snap.prompt_tokens = snap.prompt_tokens.saturating_add(pt);
    }
    if let Some(ct) = usage.get("completion_tokens").and_then(Value::as_u64) {
        snap.completion_tokens = snap.completion_tokens.saturating_add(ct);
    }
    if let Some(cached) = usage.get("cached_tokens").and_then(Value::as_u64) {
        snap.cached_tokens = snap.cached_tokens.saturating_add(cached);
    }
}

fn push_log(snap: &mut ProgressSnapshot, raw: &str, redactor: &Redactor) {
    let clean = redactor.redact_str(raw);
    remember_log(snap, clean.chars().take(MAX_LOG_CHARS).collect());
}

fn remember_log(snap: &mut ProgressSnapshot, message: String) {
    if snap.recent_logs.len() >= MAX_RECENT_LOGS {
        snap.recent_logs.remove(0);
    }
    snap.recent_logs.push(message);
}

fn format_summary_line(snap: &ProgressSnapshot) -> String {
    let section = snap.current_section.as_deref().unwrap_or("running");
    format!(
        "{section} (sections={}, rounds={}, tools={}, tokens={}+{})",
        snap.completed_sections,
        snap.rounds,
        snap.tool_calls,
        snap.prompt_tokens,
        snap.completion_tokens
    )
}

/// [`RecordObserver`] fanning out accepted events to an optional secondary
/// observer (e.g. `TraceRecorder`) and a [`RunProgress`] handle.
pub(crate) struct ProgressObserver {
    secondary: Option<Arc<dyn RecordObserver>>,
    progress: RunProgress,
    redactor: Redactor,
}

impl ProgressObserver {
    pub(crate) fn new(
        secondary: Option<Arc<dyn RecordObserver>>,
        progress: RunProgress,
        redactor: Redactor,
    ) -> Self {
        Self {
            secondary,
            progress,
            redactor,
        }
    }
}

impl RecordObserver for ProgressObserver {
    fn on_run_start(&self, run: RunId, meta: &RunMeta) {
        self.progress.note("run started");
        if let Some(ref obs) = self.secondary {
            obs.on_run_start(run, meta);
        }
    }

    fn on_record(
        &self,
        run: RunId,
        seq: u64,
        record: &Record,
        event: Option<&Event>,
        replayed: bool,
    ) {
        if !replayed {
            self.progress.observe_record(record, &self.redactor);
        }
        if let Some(ref obs) = self.secondary {
            obs.on_record(run, seq, record, event, replayed);
        }
    }

    fn on_stop(&self, run: RunId, stop: StopAt) {
        if let Some(obs) = &self.secondary {
            obs.on_stop(run, stop);
        }
    }

    fn on_run_end(&self, run: RunId, result: &Result<String, Error>) {
        if let Some(ref obs) = self.secondary {
            obs.on_run_end(run, result);
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn tool_previews_are_bounded_redacted_and_disposable() {
        let progress = RunProgress::new();
        let mut redactor = Redactor::default();
        let shared = redactor.clone();
        redactor.add_secret("private-key");
        let held = progress.inner.state.lock().unwrap();
        progress.tool_output(1, "busy", &shared);
        drop(held);
        progress.tool_output(2, &"x".repeat(MAX_PREVIEW_BYTES + 1), &shared);
        progress.tool_output(3, "\n", &shared);
        assert_eq!(progress.snapshot(), ProgressSnapshot::default());

        progress.tool_output(4, "private-key\r\n\u{1b}[2J\u{202e}done", &shared);
        let snap = progress.snapshot();
        assert_eq!(snap.sequence, 1);
        assert_eq!(snap.tool_calls, 0);
        assert_eq!(snap.recent_logs, std::slice::from_ref(&snap.last_message));
        assert_eq!(
            snap.last_message,
            r"Tool 4 (untrusted): [REDACTED]\r\n\u{1b}[2J\u{202e}done"
        );
        for id in 5..20 {
            progress.tool_output(id, &"界".repeat(MAX_LOG_CHARS), &shared);
        }
        let snap = progress.snapshot();
        assert_eq!(snap.recent_logs.len(), MAX_RECENT_LOGS);
        assert_eq!(snap.last_message.chars().count(), MAX_LOG_CHARS);
        assert!(snap.last_message.starts_with("Tool 19 (untrusted): "));
    }

    #[test]
    fn counts_live_core_records_once_and_excludes_failed_rounds() {
        let progress = RunProgress::new();
        let observer = ProgressObserver::new(None, progress.clone(), Redactor::default());
        let mut record = Record {
            task_id: "0".into(),
            task_seq: 1,
            kind: RecordKind::Event,
            effect_id: None,
            payload: Value::Null,
        };
        for kind in ["section_started", "section_finished"] {
            let event: Event = serde_json::from_value(json!({
                "kind": kind, "section": "Solve", "provenance": {"task": "0", "seq": 1}
            }))
            .unwrap();
            record.payload = serde_json::to_value(&event).unwrap();
            for replayed in [true, false] {
                observer.on_record(RunId::from_raw(1), 1, &record, Some(&event), replayed);
            }
        }
        let reply: Event = serde_json::from_value(json!({
            "kind":"assistant_reply", "section":"Solve", "provenance":{"task":"0","seq":2},
            "round":1, "turn":1, "text":"answer", "model":"example", "origin":"infer",
            "finish_reason":"stop", "metrics":{"usage":{
                "prompt_tokens":12, "completion_tokens":4, "total_tokens":16, "cached_tokens":8
            }}
        }))
        .unwrap();
        for (kind, payload) in [
            (RecordKind::Effect, json!({"ToolCall": {}})),
            (RecordKind::Answer, json!({"ToolCall": {"Ok": {}}})),
            (RecordKind::Answer, json!({"Chat": {"Err": {}}})),
            (
                RecordKind::Answer,
                json!({"Chat":{"Ok":{"reply":"answer"}}}),
            ),
            (RecordKind::Event, serde_json::to_value(reply).unwrap()),
        ] {
            record.kind = kind;
            record.payload = payload;
            observer.on_record(RunId::from_raw(1), 2, &record, None, false);
        }
        let snap = progress.snapshot();
        assert_eq!(snap.current_section.as_deref(), Some("Solve"));
        assert_eq!(snap.completed_sections, 1);
        assert_eq!(snap.rounds, 1);
        assert_eq!(snap.tool_calls, 1);
        assert_eq!(snap.prompt_tokens, 12);
        assert_eq!(snap.completion_tokens, 4);
        assert_eq!(snap.cached_tokens, 8);
        assert_eq!(snap.sequence, 5);
    }
}
