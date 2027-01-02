//! Registry tests keep workers parked when the timing of admission matters.

use agent_host::{HostError, HostFailure, Redactor, RunOutcome};
use rmcp::model::{TaskPayload, TaskStatus};
use runvil_harness::harness::RunId;
use runvil_harness_journal::{BreakpointHit, StopCondition};
use serde_json::json;
use tokio::sync::Barrier;

use super::*;

const KEY: &str = "caller-private-f470cccda43d487f";
const WAIT: Duration = Duration::from_secs(5);

fn spec() -> JobSpec {
    JobSpec {
        label: "work.md".into(),
        journal_path: Some("state.db".into()),
        no_journal_note: None,
        scope: TaskScope::Authoring,
    }
}

fn retry(name: &str, args: &Value) -> Retry {
    Retry::new(name, args.as_object().unwrap()).unwrap()
}

#[test]
fn retry_identity_preserves_role_shape_and_empty_overrides() {
    let roles = [
        json!({}),
        json!({"clerks":[]}),
        json!({"clerks":"a/m"}),
        json!({"clerks":["a/m"]}),
        json!({"clerks":["a/m","b/m"]}),
        json!({"clerks":["b/m","a/m"]}),
    ];
    for operation in ["runvil_run", "runvil_replay"] {
        let keys = roles
            .each_ref()
            .map(|value| retry(operation, &json!({"retry_key": KEY, "roles":value})));
        for (i, key) in keys.iter().enumerate() {
            assert!(!keys[..i].contains(key), "{operation}: {}", roles[i]);
        }
    }
}

fn parked() -> Arc<JobRegistry> {
    Arc::new(JobRegistry {
        index: Mutex::default(),
        workers: Semaphore::new(0),
    })
}

fn submit(registry: &Arc<JobRegistry>, key: Option<Retry>) -> Result<String, AdmissionError> {
    registry.spawn_run(RunRequest::default(), SharedRuntime::new(), spec(), key)
}

fn task_result(registry: &JobRegistry, id: &str) -> Value {
    let detail = registry
        .get_task(id, &TaskScope::Authoring, &Redactor::default())
        .unwrap();
    assert!(detail.result_type.is_complete());
    assert_eq!(detail.task.task.task_id, id);
    assert_eq!(detail.task.status(), TaskStatus::Completed);
    let TaskPayload::Completed { result } = detail.task.payload else {
        panic!("expected a completed tool result");
    };
    Value::Object(result)
}

#[tokio::test]
async fn offline_worker_scrubs_output_and_updates_progress() {
    let registry = JobRegistry::new();
    let mut request = RunRequest::source(
        "---\nname: work\ndescription: Local work\nrunvil: 0\n---\n\n\
         ## Prepare\n\n```lua\nlog('ready')\n```\n\n\
         ## Answer\n\n```lua\nreturn 'done: private-from-request'\n```\n",
    );
    request.plugins.no_default = true;
    request.model.offline = true;
    request.model.brave_key = Some("private-from-request".into());
    let mut labels = spec();
    labels.journal_path = None;
    let id = registry
        .spawn_run(request, SharedRuntime::new(), labels, None)
        .unwrap();
    let (body, error) = registry.wait_job(&id, Some(WAIT), None).await.unwrap();
    assert!(!error, "{body}");
    assert_eq!(body["status"], "completed");
    assert_eq!(body["output"], "done: [REDACTED]");
    assert_eq!(body["exit_code"], 0);
    assert!(body["progress"]["completed_sections"].as_u64().unwrap() >= 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn simultaneous_preflight_misses_start_one_job_and_reject_conflicts() {
    let registry = parked();
    let barrier = Arc::new(Barrier::new(16));
    let mut callers = Vec::new();
    for wait in 0..16 {
        let registry = Arc::clone(&registry);
        let barrier = Arc::clone(&barrier);
        callers.push(tokio::spawn(async move {
            let key = retry(
                "runvil_run",
                &json!({
                    "retry_key": KEY, "workspace_id": "original", "prompt": "work.md",
                    "input": {"a": [1, 2], "b": true}, "wait_seconds": wait,
                    "_meta": {"progressToken": wait}
                }),
            );
            assert_eq!(registry.recover(&key), Ok(None));
            barrier.wait().await;
            submit(&registry, Some(key)).unwrap()
        }));
    }
    let id = callers.pop().unwrap().await.unwrap();
    for caller in callers {
        assert_eq!(caller.await.unwrap(), id);
    }
    assert_eq!(registry.active_count(), 1);
    assert_eq!(registry.lookup_key(KEY).as_deref(), Some(id.as_str()));
    let mut args = json!({
        "prompt": "work.md", "input": {"b": true, "a": [1, 2]},
        "workspace_id": "original", "retry_key": KEY, "offline": false
    });
    let same = retry("runvil_run", &args);
    assert_eq!(registry.recover(&same), Ok(Some(id.clone())));
    assert!(registry.recover(&retry("runvil_replay", &args)).is_err());
    args["input"]["a"] = json!([2, 1]);
    let conflict = retry("runvil_run", &args);
    assert!(registry.recover(&conflict).is_err());
    assert_eq!(
        submit(&registry, Some(conflict)),
        Err(AdmissionError::Conflict)
    );
    registry.cancel_job(&id).unwrap();
    let (body, error) = registry.wait_job(&id, Some(WAIT), None).await.unwrap();
    assert!(error);
    assert!(!body.to_string().contains(KEY));
    assert_eq!(registry.active_count(), 0);
    assert_eq!(registry.completed_count(), 1);
    assert_eq!(submit(&registry, Some(same)), Ok(id));
}

#[tokio::test]
async fn full_queue_allows_recovery_and_refuses_unbound_submissions() {
    let registry = parked();
    let key = retry("runvil_run", &json!({"retry_key": KEY}));
    let id = submit(&registry, Some(key.clone())).unwrap();
    let mut jobs = vec![id.clone()];
    for _ in 1..MAX_ACTIVE {
        jobs.push(submit(&registry, None).unwrap());
    }
    let other = retry("runvil_run", &json!({"retry_key": "different-key"}));
    assert_eq!(
        submit(&registry, Some(other)),
        Err(AdmissionError::Capacity)
    );
    assert!(registry.lookup_key("different-key").is_none());
    assert_eq!(submit(&registry, Some(key)), Ok(id));
    for job in &jobs {
        registry.cancel_job(job).unwrap();
    }
    for job in &jobs {
        assert!(registry.wait_job(job, Some(WAIT), None).await.unwrap().1);
    }
    assert_eq!(registry.active_count(), 0);
}

#[tokio::test]
async fn dropping_a_wait_stops_progress_and_only_explicit_cancel_stops_queued_work() {
    let registry = parked();
    let id = submit(&registry, None).unwrap();
    let task = registry.create_task(&id).unwrap().task;
    assert_ne!(task.task_id, id);
    assert!(!registry.has_task(&id, &TaskScope::Authoring));
    assert!(
        registry
            .get_task(&id, &TaskScope::Authoring, &Redactor::default())
            .is_none()
    );
    assert!(!registry.cancel_task(&id, &TaskScope::Authoring));
    assert!(registry.cancel_job(&task.task_id).is_none());
    assert!(
        registry
            .wait_job(&task.task_id, Some(Duration::ZERO), None)
            .await
            .is_none()
    );
    let progress = registry.index().jobs[&id].record().progress.clone();
    let (tx, mut rx) = mpsc::channel(2);
    progress.note("waiting");
    tokio::select! {
        _ = registry.wait_job(&id, Some(WAIT), Some(&tx)) => panic!("expected live progress"),
        Some(frame) = rx.recv() => {
            assert_eq!(frame.progress, 1);
            assert_eq!(frame.message, "waiting");
        }
    }
    progress.note("still running");
    let (body, error) = registry
        .wait_job(&id, Some(Duration::ZERO), Some(&tx))
        .await
        .unwrap();
    assert!(!error);
    assert_eq!(body["status"], "queued");
    assert_eq!(body["cancel_requested"], false);
    assert!(!body.to_string().contains(&task.task_id));
    assert!(rx.try_recv().is_err());
    assert!(registry.cancel_task(&task.task_id, &TaskScope::Authoring));
    let pending = registry.cancel_job(&id).unwrap();
    assert_eq!(pending["status"], "queued");
    assert_eq!(pending["cancel_requested"], true);
    assert_eq!(
        registry
            .get_task(&task.task_id, &TaskScope::Authoring, &Redactor::default())
            .unwrap()
            .task
            .status(),
        TaskStatus::Working
    );
    let (body, error) = registry.wait_job(&id, Some(WAIT), None).await.unwrap();
    assert!(error);
    assert_eq!(body["status"], "canceled");
    assert_eq!(body["diagnostic"]["code"], "run.canceled");
    assert_eq!(body["exit_code"], 4);
    assert_eq!(registry.workers.available_permits(), 0);
    assert!(registry.create_task(&id).is_none());
    assert!(matches!(
        registry
            .get_task(&task.task_id, &TaskScope::Authoring, &Redactor::default())
            .unwrap()
            .task
            .payload,
        TaskPayload::Cancelled
    ));
}

#[tokio::test]
async fn ordinary_and_embedded_answers_share_redaction_and_recovery_handles() {
    let registry = JobRegistry::new();
    let mut request = RunRequest::default();
    let secret = "unprefixed-test-credential";
    request.model.brave_key = Some(secret.into());
    let telemetry = RunProgress::new();
    let progress = telemetry.with_redactor(SharedRuntime::new().redactor_for(&request));
    let mut labels = spec();
    labels.label = format!("{secret}.md");
    let job = registry.index().insert(labels, None, progress.clone());
    let task = registry.create_task(&job.id).unwrap().task;
    assert!(task.created_at.ends_with('Z'));
    assert_eq!(task.created_at, task.last_updated_at);
    assert!(task.ttl_ms.unwrap() >= 86_400_000);
    assert!(task.poll_interval_ms.unwrap() > 0);
    assert_eq!(
        registry.create_task(&job.id).unwrap().task.task_id,
        task.task_id
    );
    let outcome = RunOutcome::Completed {
        output: Some(format!("ok {secret} {}", task.task_id)),
        run_id: Some(RunId::from_raw(37)),
        usage: None,
        dumped_dir: None,
        dumped_files: 0,
        warnings: vec![format!("warning: {secret}")],
    };
    registry.finish(
        &job,
        telemetry,
        JobResult::success(outcome, &progress, None),
    );
    let (body, error) = registry
        .wait_job(&job.id, Some(Duration::ZERO), None)
        .await
        .unwrap();
    assert!(!error);
    assert_eq!(body["job_id"], job.id);
    assert_eq!(body["run_id"], 37);
    assert_eq!(body["journal"], "state.db");
    assert_eq!(body["output"], "ok [REDACTED] [REDACTED]");
    assert_eq!(body["warnings"][0], "warning: [REDACTED]");
    assert_eq!(
        registry.cancel_job(&job.id).unwrap()["cancel_requested"],
        false
    );
    assert!(registry.cancel_task(&task.task_id, &TaskScope::Authoring));
    let result = task_result(&registry, &task.task_id);
    assert_eq!(result["structuredContent"], body);
    assert!(!result.to_string().contains(&task.task_id));
    assert!(!result.to_string().contains(secret));
    let final_task = registry
        .get_task(&task.task_id, &TaskScope::Authoring, &Redactor::default())
        .unwrap()
        .task
        .task;
    assert_eq!(final_task.created_at, task.created_at);
    assert!(final_task.poll_interval_ms.is_none());
}

#[test]
fn breakpoints_and_timeouts_complete_but_protocol_failures_fail() {
    let registry = JobRegistry::new();
    let project = |result| {
        let job = registry.index().insert(spec(), None, RunProgress::new());
        let id = registry.create_task(&job.id).unwrap().task.task_id;
        registry.finish(&job, RunProgress::new(), result);
        id
    };
    let paused = RunOutcome::Paused {
        run_id: RunId::from_raw(17),
        parent_run_id: Some(RunId::from_raw(3)),
        replayed_records: 12,
        hit: BreakpointHit {
            condition: StopCondition::NextEffect { task_id: None },
            pause_seq: 18,
            task_id: "0.2".into(),
            section: Some("Prepare".into()),
            reason: "next effect".into(),
        },
        dumped_dir: None,
        dumped_files: 0,
        warnings: Vec::new(),
    };
    let id = project(JobResult::success(paused, &RunProgress::new(), None));
    let result = task_result(&registry, &id);
    let body = &result["structuredContent"];
    assert_eq!(body["status"], "paused");
    assert_eq!(body["pause_seq"], 18);
    assert_eq!(body["parent_run_id"], 3);
    assert!(
        body["next_step"]
            .as_str()
            .unwrap()
            .contains("runvil_replay")
    );
    assert!(!result.to_string().contains(&id));

    let timeout = HostFailure::new(
        HostError::TimedOut { seconds: 9 },
        Redactor::default(),
        "work.md".into(),
        true,
    );
    for late_cancel in [false, true] {
        let id = project(JobResult::failure(&timeout, late_cancel));
        let result = task_result(&registry, &id);
        assert_eq!(result["isError"], true);
        let body = &result["structuredContent"];
        assert_eq!(body["exit_code"], 4);
        assert_eq!(body["status"], "failed");
        assert_eq!(body["diagnostic"]["code"], "run.timeout");
        assert_eq!(body["diagnostic"]["facts"]["timeout_seconds"], 9);
    }
    let id = project(JobResult::internal());
    assert!(matches!(
        registry
            .get_task(&id, &TaskScope::Authoring, &Redactor::default())
            .unwrap()
            .task
            .payload,
        TaskPayload::Failed { .. }
    ));
}

#[test]
fn reservations_survive_count_pressure_and_expiry_releases_every_handle() {
    let registry = JobRegistry::new();
    let key = retry("runvil_run", &json!({"retry_key": KEY}));
    let mut first = String::new();
    for i in 0..MAX_TASKS {
        let retry = (i == 0).then(|| key.clone());
        let job = registry.index().insert(spec(), retry, RunProgress::new());
        let task = registry.create_task(&job.id).unwrap().task;
        if i == 0 {
            first = task.task_id;
        }
        registry.finish(&job, RunProgress::new(), JobResult::queued_cancel());
    }
    let other = retry("runvil_run", &json!({"retry_key": "evict-me"}));
    for i in MAX_TASKS..=MAX_RETAINED_COMPLETED {
        let retry = (i == MAX_TASKS).then(|| other.clone());
        let job = registry.index().insert(spec(), retry, RunProgress::new());
        assert!(registry.create_task(&job.id).is_none());
        registry.finish(&job, RunProgress::new(), JobResult::queued_cancel());
    }
    assert_eq!(registry.completed_count(), MAX_RETAINED_COMPLETED as u64);
    assert_eq!(registry.active_count(), 0);
    assert_eq!(registry.recover(&other), Ok(None));
    assert!(registry.has_task(&first, &TaskScope::Authoring));
    let original = registry.lookup_key(KEY).unwrap();
    registry.index().completed.front_mut().unwrap().0 = Instant::now();
    assert_eq!(registry.recover(&key), Ok(None));
    assert!(registry.cancel_job(&original).is_none());
    assert!(!registry.has_task(&first, &TaskScope::Authoring));
    assert!(registry.lookup_key(KEY).is_none());
    let replacement = registry
        .index()
        .insert(spec(), Some(key), RunProgress::new());
    assert!(registry.create_task(&replacement.id).is_some());
}
