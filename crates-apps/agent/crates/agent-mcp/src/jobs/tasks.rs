//! A reserved task is a private handle to an existing job. The task ID
//! belongs only to the protocol envelope, never to the tool result.

use std::sync::Arc;
use std::time::Instant;

use agent_host::Redactor;
use rmcp::ErrorData;
use rmcp::model::{CreateTaskResult, DetailedTask, GetTaskResult, Task, TaskPayload, TaskStatus};
use serde_json::{Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use super::result::JobState;
use super::{COMPLETED_RETENTION, Job, JobRecord, JobRegistry, MAX_TASKS, TaskScope};
use crate::catalog::format_catalog_result;
use crate::protocol::format_result;

pub(super) struct Lease {
    pub(super) id: String,
    registered: Instant,
    created_at: OffsetDateTime,
}

impl Lease {
    fn metadata(&self, record: &JobRecord, status: TaskStatus) -> Option<Task> {
        let updated = record
            .finished
            .as_ref()
            .map(|finished| finished.wall_time)
            .or(record.cancel_requested_at)
            .unwrap_or(self.created_at)
            .max(self.created_at);
        let end = record.finished.as_ref().map_or_else(Instant::now, |f| f.at);
        let elapsed = end.saturating_duration_since(self.registered);
        // MCP measures TTL from creation. Retention starts at completion,
        // so even while working the reservation extends at least a day.
        let ttl = elapsed.saturating_add(COMPLETED_RETENTION).as_millis();
        let mut task = Task::new(
            self.id.clone(),
            status,
            self.created_at.format(&Rfc3339).ok()?,
            updated.format(&Rfc3339).ok()?,
        )
        .with_ttl_ms(u64::try_from(ttl).unwrap_or(u64::MAX));
        if status == TaskStatus::Working {
            if record.cancel_requested_at.is_some() {
                task = task.with_status_message("Cancellation requested.");
            }
            task = task.with_poll_interval_ms(match elapsed.as_secs() {
                0..60 => 1_000,
                60..3600 => 5_000,
                _ => 30_000,
            });
        }
        Some(task)
    }

    // A running prompt can observe data written externally after submission.
    // Mask even a private ID deliberately echoed through that channel.
    pub(super) fn redact(&self, body: &Value) -> Value {
        Redactor::new([self.id.clone()]).redact_json(body)
    }
}

impl JobRegistry {
    /// Reserve retention before returning a task. A finished job or a full
    /// reservation pool uses the ordinary job response instead.
    pub(crate) fn create_task(&self, job_id: &str) -> Option<CreateTaskResult> {
        let mut index = self.index();
        let job = index.jobs.get(job_id).cloned()?;
        let record = job.record();
        if record.finished.is_some() {
            return None;
        }
        if job.task.get().is_none() && index.tasks.len() >= MAX_TASKS {
            return None;
        }
        let lease = job.task.get_or_init(|| {
            let id = format!("task-{:032x}", rand::random::<u128>());
            index.tasks.insert(id.clone(), job.id.clone());
            Lease {
                id,
                registered: Instant::now(),
                created_at: OffsetDateTime::now_utc(),
            }
        });
        lease
            .metadata(&record, TaskStatus::Working)
            .map(CreateTaskResult::new)
    }

    fn task_job(&self, task_id: &str, scope: &TaskScope) -> Option<Arc<Job>> {
        let job = {
            let index = self.index();
            index.jobs.get(index.tasks.get(task_id)?).cloned()?
        };
        let matches = job.record().spec.scope == *scope;
        matches.then_some(job)
    }

    pub(crate) fn has_task(&self, task_id: &str, scope: &TaskScope) -> bool {
        self.task_job(task_id, scope).is_some()
    }

    pub(crate) fn get_task(
        &self,
        task_id: &str,
        scope: &TaskScope,
        redactor: &Redactor,
    ) -> Option<GetTaskResult> {
        let job = self.task_job(task_id, scope)?;
        let lease = job.task.get()?;
        let record = job.record();
        let payload = match record.finished.as_ref().map(|f| f.result.state) {
            None => TaskPayload::Working,
            Some(JobState::Canceled) => TaskPayload::Cancelled,
            Some(JobState::Internal) => internal_error(),
            Some(JobState::Completed | JobState::Paused | JobState::Failed) => {
                let (body, is_error) = record.snapshot(&job);
                let redacted = redactor.redact_json(&body);
                let call_result = match scope {
                    TaskScope::Authoring => format_result(redacted, is_error),
                    TaskScope::Catalog(_) => format_catalog_result(&redacted, is_error),
                };
                match serde_json::to_value(call_result) {
                    Ok(Value::Object(result)) => TaskPayload::Completed { result },
                    _ => internal_error(),
                }
            }
        };
        let task = lease.metadata(&record, payload.status())?;
        Some(GetTaskResult::new(DetailedTask::new(task, payload)))
    }

    /// Acknowledge a known task even if completion won the race.
    pub(crate) fn cancel_task(&self, task_id: &str, scope: &TaskScope) -> bool {
        let Some(job) = self.task_job(task_id, scope) else {
            return false;
        };
        job.request_cancel();
        true
    }
}

fn internal_error() -> TaskPayload {
    let error = ErrorData::internal_error("Unable to produce a tool result.", None);
    let Value::Object(error) = json!(error) else {
        unreachable!("rmcp serializes an ErrorData as a JSON object")
    };
    TaskPayload::Failed { error }
}
