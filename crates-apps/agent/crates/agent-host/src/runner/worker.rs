//! Thread placement and cancellation for prompt execution.

use std::time::Duration;

use runvil_harness::RunControl;
use runvil_types::{Error, ErrorCode, ErrorFact, make_failure_error, with_fact};
use tokio::sync::oneshot;
use tokio::time::Instant;

use super::{
    CANCEL_GRACE_WINDOW, CancelCause, HostError, HostFailure, Redactor, RunCancel, RunOutcome,
    RunRequest, SharedHooks, execute_local, sys,
};

pub(super) async fn execute(
    request: RunRequest,
    hooks: SharedHooks,
    redactor: Redactor,
) -> Result<RunOutcome, HostFailure> {
    let offline = request.model.offline;
    let prompt = request
        .prompt
        .as_ref()
        .map_or_else(String::new, |p| p.to_string_lossy().into_owned());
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
) -> Result<T, (CancelCause, Option<T>)> {
    let mut canceled = monitor(control, timeout, external);
    let mut run = Box::pin(run);
    tokio::select! {
        biased;
        result = &mut run => {
            canceled.close();
            match canceled.try_recv() {
                Ok((cause, _)) => Err((cause, Some(result))),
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
}
