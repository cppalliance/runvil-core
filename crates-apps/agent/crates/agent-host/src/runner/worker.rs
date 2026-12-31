//! Thread placement and cancellation for prompt execution.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use runvil_harness::RunControl;
use runvil_types::{Error, ErrorCode, ErrorFact, make_failure_error, with_fact};
use tokio::sync::oneshot;
use tokio::time::Instant;

use super::{
    CANCEL_GRACE_WINDOW, CancelCause, HostError, HostFailure, Redactor, RunCancel, RunOutcome,
    RunRequest, SharedHooks, execute_local, sys,
};

#[derive(Clone, Default)]
pub(super) struct CallerDrop(Arc<Mutex<(bool, Option<RunControl>)>>);

impl CallerDrop {
    pub(super) fn is_canceled(&self) -> bool {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).0
    }

    fn cancel_now(&self) {
        let control = {
            let mut guard = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            guard.0 = true;
            guard.1.take()
        };
        if let Some(control) = control {
            control.cancel();
        }
    }

    fn bind(&self, control: &RunControl) {
        let already_dropped = {
            let mut guard = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            if !guard.0 {
                guard.1 = Some(control.clone());
            }
            guard.0
        };
        if already_dropped {
            control.cancel();
        }
    }
}

struct CancelOnDrop(CallerDrop);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel_now();
    }
}

pub(super) async fn execute(
    request: RunRequest,
    mut hooks: SharedHooks,
    redactor: Redactor,
) -> Result<RunOutcome, HostFailure> {
    let offline = request.model.offline;
    let prompt = request
        .prompt
        .as_ref()
        .map_or_else(String::new, |p| p.to_string_lossy().into_owned());
    let caller_drop = CallerDrop::default();
    let _drop_guard = CancelOnDrop(caller_drop.clone());
    hooks.caller_drop = Some(caller_drop);
    let work = Box::pin(execute_local(request, hooks, redactor.clone()));
    on_thread(work).await.map_err(|error| {
        HostFailure::new(
            HostError::Runtime {
                error: Box::new(with_fact(error, ErrorFact::Reason, "run_worker")),
                notes: Vec::new(),
                extra_facts: Vec::new(),
            },
            redactor,
            prompt,
            offline,
        )
    })?
}

// A run may itself await blocking Plugin or credential work. Do not occupy
// a slot in that same pool. The caller keeps driving Tokio's I/O and timers,
// including on the single-thread CLI. The worker owns the entire run future
// so the journal guard outlives every write, even if the caller goes away.
async fn on_thread<T: Send + 'static>(
    work: impl Future<Output = T> + Send + 'static,
) -> Result<T, Error> {
    let runtime = tokio::runtime::Handle::current();
    let (mut done, result) = oneshot::channel();
    std::thread::Builder::new()
        .name("agent-recording".into())
        .spawn(move || {
            let output = runtime.block_on(async {
                tokio::select! {
                    biased;
                    () = done.closed() => None,
                    output = work => Some(output),
                }
            });
            if let Some(output) = output {
                let _ = done.send(output);
            }
        })
        .map_err(|err| {
            make_failure_error(
                ErrorCode::Internal,
                format!("cannot start run worker: {err}"),
            )
        })?;
    result.await.map_err(|_| {
        make_failure_error(
            ErrorCode::Internal,
            "run worker stopped before returning a result",
        )
    })
}

// The control task must be able to interrupt the Engine while the run
// worker is inside a synchronous commit. Publish the reason before raising
// the flag so even a run finishing in that same poll reports cancellation.
fn monitor(
    control: RunControl,
    timeout: Option<Duration>,
    external: Option<RunCancel>,
) -> oneshot::Receiver<(CancelCause, Instant)> {
    let (mut notify, canceled) = oneshot::channel();
    let timer = timeout.map(|duration| (tokio::time::sleep(duration), duration.as_secs()));
    tokio::spawn(async move {
        let deadline = async {
            let Some((timer, seconds)) = timer else {
                return std::future::pending().await;
            };
            timer.await;
            CancelCause::Timeout(seconds)
        };
        let cause = if let Some(cancel) = external {
            tokio::select! {
                biased;
                () = notify.closed() => return,
                () = cancel.canceled() => CancelCause::Signal("CANCEL"),
                cause = deadline => cause,
            }
        } else {
            tokio::select! {
                biased;
                () = notify.closed() => return,
                cause = deadline => cause,
                signal = sys::shutdown_signal() => CancelCause::Signal(signal),
            }
        };
        if notify
            .send((cause, Instant::now() + CANCEL_GRACE_WINDOW))
            .is_ok()
        {
            control.cancel();
        }
    });
    canceled
}

pub(super) async fn drive<T>(
    run: impl Future<Output = T>,
    control: RunControl,
    timeout: Option<Duration>,
    external: Option<RunCancel>,
    caller_drop: Option<CallerDrop>,
) -> Result<T, (CancelCause, Option<T>)> {
    if let Some(slot) = &caller_drop {
        slot.bind(&control);
    }
    let mut canceled = monitor(control, timeout, external);
    let mut run = Box::pin(run);
    tokio::select! {
        biased;
        result = &mut run => {
            canceled.close();
            match canceled.try_recv() {
                Ok((cause, _)) => Err((cause, Some(result))),
                Err(_) if caller_drop.as_ref().is_some_and(CallerDrop::is_canceled) => {
                    Err((CancelCause::Signal("CANCEL"), Some(result)))
                }
                Err(_) => Ok(result),
            }
        }
        Ok((cause, until)) = &mut canceled => {
            let grace = tokio::time::timeout_at(until, run).await.ok();
            Err((cause, grace))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex, mpsc};

    use runvil_context::OfflineBroker;
    use runvil_harness::event::Event;
    use runvil_harness::harness::{FindTextPrompt, Record, RecordObserver, RunId, RunMeta};
    use runvil_harness::{Harness, Host};
    use runvil_harness_journal::{Journal, Launch, RunStatus};

    use super::*;

    // Stall the same poll as the initial durable write, before the first step.
    struct HoldStart(Mutex<Option<oneshot::Sender<mpsc::Sender<()>>>>);

    impl RecordObserver for HoldStart {
        fn on_run_start(&self, _: RunId, _: &RunMeta) {
            let (release, wait) = mpsc::channel();
            self.0
                .lock()
                .unwrap()
                .take()
                .unwrap()
                .send(release)
                .unwrap();
            wait.recv_timeout(Duration::from_secs(5)).unwrap();
        }

        fn on_record(&self, _: RunId, _: u64, _: &Record, _: Option<&Event>, _: bool) {}
    }

    #[tokio::test(flavor = "current_thread")]
    async fn blocked_recording_allows_messages_and_real_cancellation() {
        let source = "---\nname: test\ndescription: Test\nrunvil: 0\n---\n\n## Run\n\n```lua\nreturn 'finished'\n```\n";
        let host = Host::builder(FindTextPrompt::new("test.md", source)).build();
        let prompt = host.parse("test.md").unwrap();
        let journal = Journal::open(std::path::Path::new(":memory:")).unwrap();
        let session = journal.start(Launch {
            prompt: "test.md".into(),
            args: "{}".into(),
            model: None,
        });
        let (started, blocked) = oneshot::channel();
        let setup = session
            .setup(Arc::new(OfflineBroker), Arc::new(tokio::time::sleep))
            .observe(Arc::new(HoldStart(Mutex::new(Some(started)))));
        let harness = Harness::new(host, prompt, setup);
        let control = harness.control();
        let cancel = RunCancel::new();
        let canceled = monitor(control.clone(), None, Some(cancel.clone()));
        let work = on_thread(harness.run());
        let steer = async {
            let release = blocked.await.unwrap();
            assert!(control.send("arrived during commit".into()));
            cancel.cancel();
            let (cause, _) = canceled.await.unwrap();
            assert_eq!(cause, CancelCause::Signal("CANCEL"));
            release.send(()).unwrap();
        };
        let (result, ()) = tokio::join!(work, steer);
        let report = result.unwrap().unwrap();
        assert!(report.result.unwrap_err().is_canceled());
        assert_eq!(report.unread, ["arrived during commit"]);
        assert_eq!(
            journal.run_info(report.run_id).unwrap().status,
            RunStatus::Canceled
        );
        assert!(!control.send("too late".into()));
    }

    #[tokio::test]
    async fn dropping_the_caller_keeps_the_guard_until_the_worker_stops() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("busy.db");
        let runtime = super::super::SharedRuntime::new();
        let guard = runtime.acquire_journal_path(&path).unwrap();
        let (entered, blocked) = oneshot::channel();
        let (release, waiting) = mpsc::channel();
        let (alive, stopped) = oneshot::channel::<()>();
        let mut work = Box::pin(on_thread(async move {
            let _alive = alive;
            let _guard = guard;
            entered.send(()).unwrap();
            waiting.recv_timeout(Duration::from_secs(5)).unwrap();
            std::future::pending::<()>().await;
        }));
        tokio::select! {
            result = &mut work => panic!("worker stopped early: {result:?}"),
            result = blocked => result.unwrap(),
        }
        drop(work);
        assert!(runtime.acquire_journal_path(&path).is_err());
        release.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), stopped)
            .await
            .unwrap()
            .unwrap_err();
        assert!(runtime.acquire_journal_path(&path).is_ok());
    }

    #[test]
    fn dropping_the_execution_future_cancels_a_synchronous_store_loop() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let dir = tempfile::TempDir::new().unwrap();
        let prompt = dir.path().join("spin.md");
        std::fs::write(
            &prompt,
            "---\nname: spin\ndescription: Spin\nrunvil: 0\n---\n\n## Run\n\n```lua\n\
             local i = 0\n\
             while true do\n\
               i = i + 1\n\
               store.write('n', tostring(i))\n\
             end\n\
             ```\n",
        )
        .unwrap();
        let journal = dir.path().join("spin.db");
        let dump_dir = dir.path().join("post_drop_dump");
        let runtime = super::super::SharedRuntime::new();
        let mut request = RunRequest {
            prompt: Some(prompt),
            plugins: crate::plugins::PluginOptions {
                no_user: true,
                no_system: true,
                no_default: true,
                ..crate::plugins::PluginOptions::default()
            },
            ..RunRequest::default()
        };
        request.model.offline = true;
        request.journal.journal = Some(journal.clone());
        request.journal.dump_store = Some(dump_dir.clone());
        request.timeout = std::num::NonZeroU64::new(5);

        let mut work = Box::pin(runtime.execute(request));
        let mut spinning = false;
        rt.block_on(async {
            let started = tokio::time::Instant::now() + Duration::from_secs(3);
            while tokio::time::Instant::now() < started {
                tokio::select! {
                    res = &mut work => panic!("looping prompt finished unexpectedly: {res:?}"),
                    () = tokio::time::sleep(Duration::from_millis(10)) => {}
                }
                if runtime.acquire_journal_path(&journal).is_err()
                    && Journal::open_read_only(&journal)
                        .ok()
                        .flatten()
                        .and_then(|j| j.runs().ok())
                        .is_some_and(|runs| runs.first().is_some_and(|r| r.record_count >= 5))
                {
                    spinning = true;
                    break;
                }
            }
        });
        assert!(
            spinning,
            "worker did not enter synchronous store loop in time"
        );
        assert!(
            runtime.acquire_journal_path(&journal).is_err(),
            "worker should hold the journal guard while running"
        );

        // Drop `work` outside `block_on` so zero spawned tasks on the
        // `current_thread` runtime are polled afterward.
        drop(work);

        let deadline = std::time::Instant::now() + Duration::from_secs(1);
        let mut reacquired = false;
        while std::time::Instant::now() < deadline {
            if runtime.acquire_journal_path(&journal).is_ok() {
                reacquired = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            reacquired,
            "worker stayed stranded in synchronous store loop after caller dropped"
        );
        assert!(
            !dump_dir.exists(),
            "post-drop cancellation must skip finalize_report store export"
        );
        drop(rt);
        let opened = Journal::open_read_only(&journal).unwrap().unwrap();
        let runs = opened.runs().unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(
            runs[0].status,
            RunStatus::Canceled,
            "run should be canceled, not failed early: {:?}",
            runs[0]
        );
    }

    #[tokio::test]
    async fn caller_drop_before_bind_reports_cancel_in_hooks_and_drive() {
        use runvil_harness::harness::{DiscardRecorder, FindTextPrompt};
        use runvil_harness::{Harness, Host, RunSetup};

        let caller_drop = CallerDrop::default();
        let guard = CancelOnDrop(caller_drop.clone());
        let hooks = SharedHooks {
            runtime: super::super::SharedRuntime::new(),
            cancel: None,
            caller_drop: Some(caller_drop.clone()),
            progress: None,
        };
        assert!(hooks.check_cancel().is_ok());
        drop(guard);
        assert!(matches!(
            hooks.check_cancel(),
            Err(HostError::Interrupted { signal: "CANCEL" })
        ));

        let host = Host::builder(FindTextPrompt::new(
            "s.md",
            "---\nname: s\ndescription: s\nrunvil: 0\n---\n\n## Run\n\n```lua\nwhile true do end\n```\n",
        ))
        .build();
        let prompt = host.parse("s.md").unwrap();
        let harness = Harness::new(
            host,
            prompt,
            RunSetup::new(
                Arc::new(DiscardRecorder::default()),
                Arc::new(OfflineBroker),
                Arc::new(tokio::time::sleep),
            ),
        );
        let control = harness.control();
        let outcome = drive(harness.run(), control, None, None, Some(caller_drop)).await;
        let Err((CancelCause::Signal("CANCEL"), Some(Ok(report)))) = outcome else {
            panic!("expected pre-bind drop cancellation, got {outcome:?}");
        };
        assert!(report.result.as_ref().is_err_and(Error::is_canceled));
    }
}
