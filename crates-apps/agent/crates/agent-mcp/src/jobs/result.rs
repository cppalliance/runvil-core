//! One redacted result for inline answers, recovered jobs and native tasks.

use std::path::Path;
use std::time::Instant;

use agent_host::{Diagnostic, ExitKind, HostError, HostFailure, Redactor, RunOutcome, RunProgress};
use serde_json::{Value, json};

use super::{Job, JobRecord, JobSpec};
use crate::error::diagnostic_payload;

const MAX_OUTPUT_BYTES: usize = 256 * 1024;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum JobState {
    Completed,
    Paused,
    Failed,
    Canceled,
    Internal,
}

impl JobState {
    fn label(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Paused => "paused",
            Self::Failed | Self::Internal => "failed",
            Self::Canceled => "canceled",
        }
    }

    fn is_error(self) -> bool {
        matches!(self, Self::Failed | Self::Canceled | Self::Internal)
    }
}

pub(super) struct JobResult {
    pub(super) state: JobState,
    payload: Value,
}

impl JobResult {
    pub(super) fn success(
        outcome: RunOutcome,
        progress: &RunProgress,
        output_path: Option<&Path>,
    ) -> Self {
        let path = |p: &Path| progress.redact_label(&p.to_string_lossy());
        let clean = |text: String| progress.redact_label(&text);
        let (state, mut payload) = match outcome {
            RunOutcome::Completed {
                output,
                run_id,
                usage,
                dumped_dir,
                dumped_files,
                warnings,
            } => {
                let mut body = json!({
                    "run_id": run_id.map(runvil_harness::harness::RunId::get),
                    "usage": usage,
                    "dumped_dir": dumped_dir.as_deref().map(path),
                    "dumped_files": dumped_files,
                    "warnings": warnings.into_iter().map(clean).collect::<Vec<_>>(),
                });
                if let Some(mut text) = output.map(clean) {
                    // Scrub before cutting so a key crossing the boundary
                    // cannot turn into a partially disclosed prefix.
                    if text.len() > MAX_OUTPUT_BYTES {
                        body["output_truncated"] = Value::Bool(true);
                        body["output_bytes"] = Value::from(text.len());
                        text.truncate(text.floor_char_boundary(MAX_OUTPUT_BYTES));
                        text.shrink_to_fit();
                    }
                    body["output"] = Value::String(text);
                } else if let Some(destination) = output_path {
                    body["output_path"] = Value::String(path(destination));
                }
                (JobState::Completed, body)
            }
            RunOutcome::Paused {
                run_id,
                parent_run_id,
                replayed_records,
                hit,
                dumped_dir,
                dumped_files,
                warnings,
            } => (
                JobState::Paused,
                json!({
                    "run_id": run_id.get(),
                    "parent_run_id": parent_run_id.map(runvil_harness::harness::RunId::get),
                    "replayed_records": replayed_records,
                    "pause_seq": hit.pause_seq,
                    // This is the Engine's task path within the recording.
                    "task_id": clean(hit.task_id),
                    "section": hit.section.map(clean),
                    "reason": clean(hit.reason),
                    "dumped_dir": dumped_dir.as_deref().map(path),
                    "dumped_files": dumped_files,
                    "warnings": warnings.into_iter().map(clean).collect::<Vec<_>>(),
                }),
            ),
            RunOutcome::CheckPassed {
                included_prompts,
                plugins_loaded,
                warnings,
                ..
            } => (
                JobState::Completed,
                json!({
                    "ok": true,
                    "included_prompts": included_prompts,
                    "plugins_loaded": plugins_loaded,
                    "warnings": warnings.into_iter().map(clean).collect::<Vec<_>>(),
                }),
            ),
        };
        payload["exit_code"] = Value::from(0);
        Self { state, payload }
    }

    pub(super) fn failure(failure: &HostFailure, cancel_requested: bool) -> Self {
        let diagnostic = Diagnostic::from_host_failure(failure);
        // Timeout shares CLI exit code 4 with interruption but is a
        // completed tool error, including in a race with a late cancel.
        let state = if cancel_requested
            && diagnostic.exit_kind() == ExitKind::Canceled
            && !matches!(failure.kind(), HostError::TimedOut { .. })
        {
            JobState::Canceled
        } else {
            JobState::Failed
        };
        let redactor = failure.redactor();
        let mut result = Self::diagnostic(state, &diagnostic, redactor);
        if let Some((id, path)) = failure.recording() {
            result.payload["run_id"] = Value::from(id.get());
            result.payload["journal"] =
                Value::String(redactor.redact_str(&path.to_string_lossy()).into_owned());
        }
        result
    }

    pub(super) fn queued_cancel() -> Self {
        Self::diagnostic(
            JobState::Canceled,
            &Diagnostic::new(
                ExitKind::Canceled,
                "run.canceled",
                "Job canceled while queued.",
                "Execution had not started.",
                "To run the prompt, submit a new job with a fresh retry_key.",
            ),
            &Redactor::default(),
        )
    }

    pub(super) fn internal() -> Self {
        Self::diagnostic(
            JobState::Internal,
            &Diagnostic::new(
                ExitKind::Runtime,
                "mcp.internal",
                "The job worker stopped unexpectedly.",
                "The prompt may have performed part of its work.",
                "Check the journal and any output files before repeating the operation.",
            ),
            &Redactor::default(),
        )
    }

    fn diagnostic(state: JobState, diagnostic: &Diagnostic, redactor: &Redactor) -> Self {
        Self {
            state,
            payload: diagnostic_payload(diagnostic, redactor),
        }
    }
}

impl JobSpec {
    fn redacted(&self, progress: &RunProgress) -> Self {
        let clean = |text: &str| progress.redact_label(text);
        Self {
            label: clean(&self.label),
            journal_path: self.journal_path.as_deref().map(clean),
            no_journal_note: self.no_journal_note.as_deref().map(clean),
            scope: self.scope.clone(),
        }
    }
}

impl JobRecord {
    pub(super) fn finish_progress(&mut self, telemetry: RunProgress) {
        // Lazy service activation may have added credentials during the run.
        // Retain the cleaned labels and telemetry, not the live redactor.
        self.spec = self.spec.redacted(&self.progress);
        self.progress = telemetry;
    }

    pub(super) fn snapshot(&self, job: &Job) -> (Value, bool) {
        let finished = self.finished.as_ref();
        let end = finished.map_or_else(Instant::now, |f| f.at);
        let state = finished.map(|f| f.result.state);
        let mut body = finished.map_or_else(|| json!({}), |f| f.result.payload.clone());
        let spec = self.spec.redacted(&self.progress);
        body["job_id"] = Value::String(job.id.clone());
        let pending = if self.queued { "queued" } else { "running" };
        body["status"] = Value::from(state.map_or(pending, JobState::label));
        body["cancel_requested"] = Value::Bool(self.cancel_requested_at.is_some());
        body["prompt"] = Value::String(spec.label);
        body["elapsed_secs"] = Value::from(end.saturating_duration_since(job.started_at).as_secs());
        body["progress"] = json!(self.progress.snapshot());
        if let Some(path) = spec.journal_path
            && body["journal"].is_null()
        {
            body["journal"] = Value::String(path);
        }
        if let Some(note) = spec.no_journal_note {
            body["note"] = Value::String(note);
        }
        if state.is_none() {
            let poll = json!({"job_id": job.id, "wait_seconds": 25});
            let hint = if self.cancel_requested_at.is_some() {
                format!("Cancellation requested. Confirm the outcome with runvil_get_job {poll}.")
            } else {
                let cancel = json!({"job_id": job.id});
                format!(
                    "Poll with runvil_get_job {poll} or request cancellation with runvil_cancel {cancel}."
                )
            };
            body["next_step"] = Value::String(hint);
        } else if state == Some(JobState::Paused) {
            body["next_step"] = Value::String(recording_hint(&body));
        }
        if let Some(task) = job.task.get() {
            body = task.redact(&body);
        }
        (body, state.is_some_and(JobState::is_error))
    }
}

fn recording_hint(body: &Value) -> String {
    let Some(journal) = body["journal"].as_str().filter(|s| *s != ":memory:") else {
        return "This pause used an in-memory journal. Future replays need a journal file.".into();
    };
    let args = json!({"journal": journal, "run_id": body["run_id"]});
    format!("Continue with runvil_replay {args}. Repeat workdir if the prompt needs disk access.")
}
