//! Detached jobs. Admission, retry binding, task reservations and eviction
//! share one lock. A waiter holds its own job reference, never the index.

mod result;
mod tasks;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, VecDeque};
use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use agent_host::{RunCancel, RunProgress, RunRequest, SharedRuntime, execute_shared};
use futures_util::FutureExt as _;
use serde_json::{Map, Value};
use sha2::{Digest as _, Sha256};
use time::OffsetDateTime;
use tokio::sync::{Notify, Semaphore, mpsc};

use self::result::JobResult;

const MAX_RETAINED_COMPLETED: usize = 256;
const COMPLETED_RETENTION: Duration = Duration::from_hours(24);
const DEFAULT_WORKER_CONCURRENCY: usize = 16;
const MAX_ACTIVE: usize = 64;
// A task must still have a slot after it finishes, even if ordinary jobs
// complete during its lifetime. Leave room for ordinary receipts too.
const MAX_TASKS: usize = MAX_RETAINED_COMPLETED / 2;
const PROGRESS_EMIT_MIN_GAP: Duration = Duration::from_secs(2);

/// Live progress for one request that supplied a progress token.
#[derive(Debug, Clone)]
pub(crate) struct ProgressFrame {
    pub(crate) progress: u64,
    pub(crate) message: String,
}

/// Fingerprints only. Construct after argument validation and before
/// resolving a workspace, opening a file or attaching credentials.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Retry {
    key: [u8; 32],
    execution: [u8; 32],
}

impl Retry {
    pub(crate) fn new(name: &str, args: &Map<String, Value>) -> Option<Self> {
        let key = args.get("retry_key")?.as_str()?;
        let mut fields = args.clone();
        fields.retain(|k, v| match k.as_str() {
            "wait_seconds" | "retry_key" | "_meta" => false,
            "offline" => v != false,
            "roles" => !v.as_object().is_some_and(Map::is_empty),
            "include_dirs" => !v.as_array().is_some_and(Vec::is_empty),
            _ => true,
        });
        // Also canonicalize nested input objects when another dependency
        // enables serde_json's preserve_order feature. Array order matters.
        let mut execution = Value::Object(fields);
        execution.sort_all_objects();
        Some(Self {
            key: Sha256::digest(key).into(),
            execution: Sha256::new()
                .chain_update(name)
                .chain_update([0])
                .chain_update(execution.to_string())
                .finalize()
                .into(),
        })
    }
}

/// Owner boundary for private MCP task handles so catalog endpoints and
/// `/mcp` never observe or cancel each other's tasks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TaskScope {
    Authoring,
    Catalog(String),
}

pub(crate) struct JobSpec {
    pub(crate) label: String,
    pub(crate) journal_path: Option<String>,
    pub(crate) no_journal_note: Option<String>,
    pub(crate) scope: TaskScope,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum AdmissionError {
    Conflict,
    Capacity,
}

struct Job {
    id: String,
    started_at: Instant,
    retry: Option<Retry>,
    task: OnceLock<tasks::Lease>,
    cancel: RunCancel,
    done: Notify,
    record: Mutex<JobRecord>,
}

struct JobRecord {
    spec: JobSpec,
    progress: RunProgress,
    queued: bool,
    cancel_requested_at: Option<OffsetDateTime>,
    finished: Option<Finished>,
}

struct Finished {
    at: Instant,
    wall_time: OffsetDateTime,
    result: JobResult,
}

impl Job {
    fn record(&self) -> MutexGuard<'_, JobRecord> {
        self.record.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn request_cancel(&self) {
        let mut record = self.record();
        if record.finished.is_none() && record.cancel_requested_at.is_none() {
            record.cancel_requested_at = Some(OffsetDateTime::now_utc());
            self.cancel.cancel();
            record.progress.note("cancel requested");
        }
    }

    async fn execute(
        &self,
        workers: &Semaphore,
        request: RunRequest,
        runtime: SharedRuntime,
        progress: RunProgress,
    ) -> JobResult {
        let permit = tokio::select! {
            biased;
            () = self.cancel.canceled() => return JobResult::queued_cancel(),
            permit = workers.acquire() => permit,
        };
        let Ok(_permit) = permit else {
            return JobResult::internal();
        };
        if self.cancel.is_canceled() {
            return JobResult::queued_cancel();
        }
        self.record().queued = false;
        let output = request.output.clone();
        match execute_shared(
            request,
            &runtime,
            self.cancel.clone(),
            Some(progress.clone()),
        )
        .await
        {
            Ok(outcome) => JobResult::success(outcome, &progress, output.as_deref()),
            Err(failure) => JobResult::failure(&failure, self.cancel.is_canceled()),
        }
    }
}

#[derive(Default)]
struct Index {
    jobs: BTreeMap<String, Arc<Job>>,
    retries: BTreeMap<[u8; 32], String>,
    tasks: BTreeMap<String, String>,
    completed: VecDeque<(Instant, String)>,
    last_finished: Option<Instant>,
}

impl Index {
    fn recover(&self, retry: &Retry) -> Result<Option<String>, AdmissionError> {
        let Some(id) = self.retries.get(&retry.key) else {
            return Ok(None);
        };
        if self.jobs[id].retry.as_ref() != Some(retry) {
            return Err(AdmissionError::Conflict);
        }
        Ok(Some(id.clone()))
    }

    fn active_count(&self) -> usize {
        self.jobs.len() - self.completed.len()
    }

    fn insert(&mut self, spec: JobSpec, retry: Option<Retry>, progress: RunProgress) -> Arc<Job> {
        let job = Arc::new(Job {
            id: format!("job-{:032x}", rand::random::<u128>()),
            started_at: Instant::now(),
            retry,
            task: OnceLock::new(),
            cancel: RunCancel::new(),
            done: Notify::new(),
            record: Mutex::new(JobRecord {
                spec,
                progress,
                queued: true,
                cancel_requested_at: None,
                finished: None,
            }),
        });
        if let Some(retry) = &job.retry {
            self.retries.insert(retry.key, job.id.clone());
        }
        self.jobs.insert(job.id.clone(), Arc::clone(&job));
        job
    }

    fn prune(&mut self, now: Instant) {
        while let Some((expires, _)) = self.completed.front() {
            let oldest = if now >= *expires {
                0
            } else if self.completed.len() > MAX_RETAINED_COMPLETED {
                // At most MAX_TASKS entries can be reserved, so there is
                // always an ordinary job to evict when over capacity.
                let Some(pos) = self
                    .completed
                    .iter()
                    .position(|(_, id)| self.jobs[id].task.get().is_none())
                else {
                    break;
                };
                pos
            } else {
                break;
            };
            if let Some((_, id)) = self.completed.remove(oldest)
                && let Some(job) = self.jobs.remove(&id)
            {
                if let Some(retry) = &job.retry {
                    self.retries.remove(&retry.key);
                }
                if let Some(task) = job.task.get() {
                    self.tasks.remove(&task.id);
                }
            }
        }
    }
}

/// Process-wide detached job manager owned by the MCP daemon.
pub(crate) struct JobRegistry {
    index: Mutex<Index>,
    workers: Semaphore,
}

impl std::fmt::Debug for JobRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JobRegistry")
            .field("active_jobs", &self.active_count())
            .field("completed_jobs", &self.completed_count())
            .finish()
    }
}

impl JobRegistry {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            index: Mutex::new(Index::default()),
            workers: Semaphore::new(DEFAULT_WORKER_CONCURRENCY),
        })
    }

    // Lock order is index, then job. Reads clone the job reference before
    // formatting a result or waiting. Nothing holds either lock across await.
    fn index(&self) -> MutexGuard<'_, Index> {
        let mut index = self.index.lock().unwrap_or_else(PoisonError::into_inner);
        index.prune(Instant::now());
        index
    }

    pub(crate) fn active_count(&self) -> u64 {
        self.index().active_count() as u64
    }

    pub(crate) fn completed_count(&self) -> u64 {
        self.index().completed.len() as u64
    }

    /// Take the active count and completion time under the same lock.
    pub(crate) fn idle_secs(&self, last_request: Instant) -> u64 {
        let index = self.index();
        if index.active_count() != 0 {
            return 0;
        }
        let last = index
            .last_finished
            .map_or(last_request, |at| at.max(last_request));
        last.elapsed().as_secs()
    }

    /// Check a submission before resolving any external resources. A hit
    /// remains usable after the original workspace is closed.
    pub(crate) fn recover(&self, retry: &Retry) -> Result<Option<String>, AdmissionError> {
        self.index().recover(retry)
    }

    /// Lookup only. A miss after eviction or restart is inconclusive.
    pub(crate) fn lookup_key(&self, key: &str) -> Option<String> {
        let digest: [u8; 32] = Sha256::digest(key).into();
        self.index().retries.get(&digest).cloned()
    }

    /// Only the winner of admission starts a worker, even if two callers
    /// both missed the preflight lookup.
    pub(crate) fn spawn_run(
        self: &Arc<Self>,
        request: RunRequest,
        runtime: SharedRuntime,
        spec: JobSpec,
        retry: Option<Retry>,
    ) -> Result<String, AdmissionError> {
        let telemetry = RunProgress::new();
        let progress = telemetry.with_redactor(runtime.redactor_for(&request));
        let mut index = self.index();
        if let Some(key) = &retry
            && let Some(id) = index.recover(key)?
        {
            return Ok(id);
        }
        if index.active_count() >= MAX_ACTIVE {
            return Err(AdmissionError::Capacity);
        }
        let job = index.insert(spec, retry, progress.clone());
        drop(index);
        let id = job.id.clone();
        let registry = Arc::clone(self);
        tokio::spawn(async move {
            let work = job.execute(&registry.workers, request, runtime, progress);
            let result = AssertUnwindSafe(work)
                .catch_unwind()
                .await
                .unwrap_or_else(|_| JobResult::internal());
            registry.finish(&job, telemetry, result);
        });
        Ok(id)
    }

    fn finish(&self, job: &Job, telemetry: RunProgress, result: JobResult) {
        let mut index = self.index();
        let mut record = job.record();
        record.finish_progress(telemetry);
        let now = Instant::now();
        index.last_finished = Some(now);
        record.finished = Some(Finished {
            at: now,
            wall_time: OffsetDateTime::now_utc(),
            result,
        });
        index
            .completed
            .push_back((now + COMPLETED_RETENTION, job.id.clone()));
        index.prune(now);
        drop(record);
        drop(index);
        job.done.notify_waiters();
    }

    /// Waits up to `wait` (or until completion when `wait` is `None`) for
    /// `job_id` to reach a terminal state while forwarding live progress
    /// updates onto `progress_tx`. Returns `(snapshot_json, is_error)` or
    /// `None` if `job_id` is unknown.
    pub(crate) async fn wait_job(
        &self,
        job_id: &str,
        wait: Option<Duration>,
        progress_tx: Option<&mpsc::Sender<ProgressFrame>>,
    ) -> Option<(Value, bool)> {
        let job = self.index().jobs.get(job_id).cloned()?;
        // Register before checking completion. notify_waiters wakes every
        // enabled Notified, even one that hasn't yet been polled.
        let done = job.done.notified();
        tokio::pin!(done);
        done.as_mut().enable();
        let progress = {
            let record = job.record();
            if record.finished.is_some() || wait.is_some_and(|d| d.is_zero()) {
                return Some(record.snapshot(&job));
            }
            record.progress.clone()
        };
        let updates = async {
            let Some(tx) = progress_tx else {
                return std::future::pending::<()>().await;
            };
            let mut sequence = 0;
            loop {
                let snap = progress.wait_after(sequence).await;
                if job.record().finished.is_some() {
                    return;
                }
                sequence = snap.sequence;
                let _ = tx.try_send(ProgressFrame {
                    progress: sequence,
                    message: progress.redact_label(&snap.last_message),
                });
                tokio::time::sleep(PROGRESS_EMIT_MIN_GAP).await;
            }
        };
        let timeout = async {
            match wait {
                Some(limit) => tokio::time::sleep(limit).await,
                None => std::future::pending::<()>().await,
            }
        };
        tokio::select! {
            biased;
            () = &mut done => {},
            () = timeout => {},
            () = updates => {},
        }
        Some(job.record().snapshot(&job))
    }

    /// Request cancellation. The worker alone confirms how the job ended.
    pub(crate) fn cancel_job(&self, job_id: &str) -> Option<Value> {
        let job = self.index().jobs.get(job_id).cloned()?;
        job.request_cancel();
        Some(job.record().snapshot(&job).0)
    }
}
