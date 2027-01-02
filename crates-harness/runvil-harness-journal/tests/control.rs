//! Replay the input the driver took, even when its event followed other records.

#[path = "control/wake.rs"]
mod wake;

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use runvil_context::{InferenceBroker, InferenceRequest, InferenceResponse, SharedItem};
use runvil_harness::event::Event;
use runvil_harness::harness::{FindTextPrompt, Record, RecordKind, RunId, Timer};
use runvil_harness::{Harness, Host, RunControl, RunReport, RunSetup};
use runvil_harness_journal::{ForkPoint, Journal, Launch, RecordObserver, Session};
use runvil_types::{
    BoxFuture, Error, ModelCatalog, ModelDescriptor, ModelId, StreamEventSink, ThinkingSupport,
};
use tokio::sync::Notify;
use tokio::time::timeout;

type TestResult<T> = Result<T, Box<dyn std::error::Error>>;

#[derive(Default)]
struct Gate {
    catalog: ModelCatalog,
    started: Notify,
    release: Arc<Notify>,
    calls: AtomicUsize,
    catalogs: AtomicUsize,
}

impl Gate {
    fn new() -> Result<Self, Error> {
        Ok(Self {
            catalog: ModelCatalog::new([ModelDescriptor::new(
                ModelId::new("test", "stub")?,
                "stub",
                None,
                ThinkingSupport::Never,
            )])?,
            ..Self::default()
        })
    }
}

impl Timer for Gate {
    fn sleep(&self, duration: Duration) -> BoxFuture<'static, ()> {
        Box::pin(tokio::time::sleep(duration))
    }
}

impl RecordObserver for Gate {
    fn on_record(&self, _: RunId, _: u64, record: &Record, _: Option<&Event>, replayed: bool) {
        if !replayed && record.task_id == "0" && record.payload["kind"] == "inbox_waiting" {
            self.started.notify_one();
        }
    }
}

impl InferenceBroker for Gate {
    fn model_selection(&self) -> runvil_types::ModelSelection {
        runvil_types::ModelSelection {
            selected_model: self.catalog.models().first().map(|m| m.id().clone()),
            ..Default::default()
        }
    }

    fn catalog(&self) -> ModelCatalog {
        self.catalogs.fetch_add(1, Ordering::SeqCst);

        self.catalog.clone()
    }

    fn supports_streaming(&self) -> bool {
        false
    }

    fn infer(
        &self,
        request: InferenceRequest,
        _: Option<StreamEventSink>,
    ) -> BoxFuture<'static, Result<InferenceResponse, Error>> {
        let first = self.calls.fetch_add(1, Ordering::SeqCst) == 0;
        let release = Arc::clone(&self.release);
        self.started.notify_one();
        Box::pin(async move {
            let reply = if first {
                release.notified().await;
                "first".to_owned()
            } else {
                format!(
                    "re: {}",
                    request.messages().last().map_or("", SharedItem::content)
                )
            };
            InferenceResponse::text("stub", reply)
        })
    }
}

fn harness(session: &Session, gate: &Arc<Gate>, script: &str) -> Result<Harness, Error> {
    let source = format!(
        "---\nname: input\ndescription: input\nrunvil: 0\nuses: [user]\n---\n\n\
         ## Only\n\n```lua\n{script}\n```\n"
    );
    let host = Host::builder(FindTextPrompt::new("input.md", source)).build();
    let prompt = host.parse("input.md")?;
    let setup = session
        .setup(gate.clone(), gate.clone())
        .has_user(true)
        .observe(gate.clone());
    Ok(Harness::new(host, prompt, setup))
}

enum Input<'a> {
    Send(&'a [&'a str]),
    Cancel,
    StopThenCancel,
}

async fn recorded(script: &str, action: Input<'_>) -> TestResult<(Journal, RunReport, Arc<Gate>)> {
    let journal = Journal::open(Path::new(":memory:"))?;
    let session = journal.start(Launch {
        prompt: "input.md".to_owned(),
        args: "{}".to_owned(),
        model: None,
    });
    let gate = Arc::new(Gate::new()?);
    let run = harness(&session, &gate, script)?;
    let control = run.control();
    let input = async {
        gate.started.notified().await;
        match action {
            Input::Send(batch) => {
                // Both become ready before the driver polls either one.
                gate.release.notify_one();
                for &text in batch {
                    assert!(control.send(text.to_owned()));
                }
            }
            Input::Cancel => control.cancel(),
            Input::StopThenCancel => {
                control.stop_round();
                gate.started.notified().await;
                control.cancel();
            }
        }
    };
    let (result, ()) = timeout(Duration::from_secs(5), async {
        tokio::join!(run.run(), input)
    })
    .await?;
    Ok((journal, result?, gate))
}

async fn replay_twice(
    journal: &Journal,
    original: &RunReport,
    gate: &Arc<Gate>,
    script: &str,
) -> TestResult<()> {
    let calls = gate.calls.load(Ordering::SeqCst);
    assert_eq!(gate.catalogs.load(Ordering::SeqCst), 1);
    let records = journal.stored_records(original.run_id)?;
    let mut parent = original.run_id;
    for i in 0..2 {
        let fork = journal.fork(parent, ForkPoint::PauseOrEnd, None)?;
        let replay = timeout(Duration::from_secs(5), harness(&fork, gate, script)?.run()).await??;
        assert_eq!(replay.result, original.result);
        assert_eq!(replay.unread, original.unread);
        assert_eq!(gate.calls.load(Ordering::SeqCst), calls);
        assert_eq!(gate.catalogs.load(Ordering::SeqCst), 2 + i);
        assert_eq!(journal.stored_records(replay.run_id)?, records);
        parent = replay.run_id;
    }
    Ok(())
}

const CHAT: &str = "context:user('hi')\nreturn models.loop()";

#[tokio::test]
async fn steering_an_inherited_pending_round_reuses_the_prepared_broker() -> TestResult<()> {
    let (journal, parent, _) = recorded(CHAT, Input::Send(&["parent"])).await?;
    let rows = journal.records(parent.run_id)?;
    let cut = rows
        .iter()
        .position(|row| row.payload.pointer("/Chat/Ok").is_some())
        .ok_or("missing parent completion")?;
    let child = journal.fork(parent.run_id, ForkPoint::Record(cut), None)?;
    let gate = Arc::new(Gate::new()?);
    let run = harness(&child, &gate, CHAT)?;
    let control = run.control();
    let steer = async {
        gate.started.notified().await;
        // Keep the original request pending. Only its replacement can finish.
        assert!(control.send("instead".into()));
    };
    let (report, ()) = timeout(Duration::from_secs(5), async {
        tokio::join!(run.run(), steer)
    })
    .await?;
    let report = report?;
    assert_eq!(
        report.result?,
        "re: hi\n\nThis message arrived while you were working:\n\ninstead"
    );
    assert_eq!(gate.catalogs.load(Ordering::SeqCst), 1);
    assert_eq!(gate.calls.load(Ordering::SeqCst), 2);
    let continued = journal.records(report.run_id)?;
    assert_eq!(continued[..cut], rows[..cut]);
    let requests = continued
        .iter()
        .filter(|row| row.kind == RecordKind::Effect && row.payload.get("Chat").is_some())
        .collect::<Vec<_>>();
    let [first, second] = requests.as_slice() else {
        panic!("expected one reissue")
    };
    // The same task retries the turn. The Engine numbers each attempt.
    assert_eq!(first.task_id, second.task_id);
    assert_ne!(first.effect_id, second.effect_id);
    assert_eq!(first.payload["Chat"]["round"], 0);
    assert_eq!(second.payload["Chat"]["round"], 1);
    assert!(
        continued[cut..]
            .iter()
            .any(|row| row.effect_id == first.effect_id && row.payload == "Dropped")
    );
    Ok(())
}

#[tokio::test]
async fn a_send_taken_beside_a_ready_reply_steers_the_next_round_on_replay() -> TestResult<()> {
    let (journal, report, gate) = recorded(CHAT, Input::Send(&["more"])).await?;
    assert_eq!(gate.calls.load(Ordering::SeqCst), 2);
    assert_eq!(
        report.result,
        Ok("re: This message arrived while you were working:\n\nmore".to_owned())
    );
    let rows = journal.stored_records(report.run_id)?;
    let answer = rows
        .iter()
        .position(|row| {
            row.answer
                .as_ref()
                .is_some_and(|answer| answer["Ok"]["output"][0]["blocks"][0]["text"] == "first")
        })
        .ok_or("missing first completion")?;
    let inbox = rows
        .iter()
        .position(|row| row.record.payload["kind"] == "inbox_message")
        .ok_or("missing inbox input")?;
    assert!(answer < inbox);
    assert_eq!(
        rows[inbox].answer,
        Some(serde_json::json!({"send_after":answer}))
    );
    replay_twice(&journal, &report, &gate, CHAT).await
}

#[tokio::test]
async fn a_batch_is_released_together_before_the_inbox_reader_runs() -> TestResult<()> {
    let script = "local first = tasks.receive()\nreturn first .. '|' .. tasks.receive()";
    let (journal, report, gate) = recorded(script, Input::Send(&["one", "two"])).await?;
    assert_eq!(report.result, Ok("one|two".to_owned()));
    let rows = journal.stored_records(report.run_id)?;
    let inputs: Vec<_> = rows
        .iter()
        .filter(|row| row.record.payload["kind"] == "inbox_message")
        .collect();
    assert_eq!(inputs.len(), 2);
    assert!(inputs[0].answer.is_some());
    assert_eq!(inputs[0].answer, inputs[1].answer);
    replay_twice(&journal, &report, &gate, script).await
}

#[tokio::test]
async fn cancellation_replays_while_waiting_on_an_empty_inbox_or_a_model() -> TestResult<()> {
    for script in ["return tasks.receive()", CHAT] {
        let (journal, report, gate) = recorded(script, Input::Cancel).await?;
        assert!(report.result.as_ref().is_err_and(Error::is_canceled));
        assert_eq!(
            gate.calls.load(Ordering::SeqCst),
            usize::from(script == CHAT)
        );
        replay_twice(&journal, &report, &gate, script).await?;
    }
    Ok(())
}

#[tokio::test]
async fn a_stop_drops_the_round_before_cancellation_ends_the_inbox_wait() -> TestResult<()> {
    let script =
        "context:user('hi')\nlocal ok = pcall(models.loop)\nassert(not ok)\nreturn tasks.receive()";
    let (journal, report, gate) = recorded(script, Input::StopThenCancel).await?;
    assert!(report.result.as_ref().is_err_and(Error::is_canceled));
    assert_eq!(gate.calls.load(Ordering::SeqCst), 1);
    let records = journal.stored_records(report.run_id)?;
    let drop = records
        .iter()
        .position(|row| row.record.payload == "Dropped")
        .ok_or("missing stop drop")?;
    let manifest = journal.manifest(report.run_id)?.ok_or("missing manifest")?;
    assert_eq!(manifest["cancel"]["at"], "waiting");
    assert!(
        u64::try_from(drop)?
            < manifest["cancel"]["after"]
                .as_u64()
                .ok_or("missing cancellation")?
    );
    replay_twice(&journal, &report, &gate, script).await
}

const INTERRUPTED_ENV: &str = "RUNVIL_INTERRUPTED_STEP_WATCHDOG";

#[test]
fn interrupted_lua_step_rejects_crossing_cuts_and_keeps_earlier_cuts_usable() -> TestResult<()> {
    if std::env::var_os(INTERRUPTED_ENV).is_none() {
        let exe = std::env::current_exe().map_err(|e| format!("locate test executable: {e}"))?;
        let mut child = std::process::Command::new(&exe)
            .arg("--exact")
            .arg("interrupted_lua_step_rejects_crossing_cuts_and_keeps_earlier_cuts_usable")
            .arg("--nocapture")
            .env(INTERRUPTED_ENV, "1")
            .spawn()
            .map_err(|e| format!("spawn watchdog {}: {e}", exe.display()))?;
        let deadline = std::time::Instant::now() + Duration::from_secs(8);
        loop {
            if let Some(status) = child
                .try_wait()
                .map_err(|e| format!("poll watchdog {}: {e}", exe.display()))?
            {
                assert!(status.success(), "watchdog child failed with {status}");
                return Ok(());
            }
            if std::time::Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("child process hung replaying an interrupted Lua step");
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|e| format!("build tokio runtime for watchdog test: {e}"))?;
    rt.block_on(run_interrupted_step_cases())
}

async fn run_interrupted_step_cases() -> TestResult<()> {
    let done_source = "---\nname: spin\ndescription: spin\nrunvil: 0\n---\n\n\
        ## Prepare\n\n```lua\nstore.write('prepared', 'yes')\n```\n\n\
        ## Work\n\n```lua\nstore.write('worked', 'yes')\n```\n\n\
        ## Spin\n\n```lua\nwhile true do end\n```\n";
    let done_fixed = "---\nname: spin\ndescription: spin\nrunvil: 0\n---\n\n\
        ## Prepare\n\n```lua\nstore.write('prepared', 'yes')\n```\n\n\
        ## Work\n\n```lua\nstore.write('worked', 'yes')\n```\n\n\
        ## Spin\n\n```lua\nreturn store.read('prepared') .. ':' .. store.read('worked')\n```\n";
    verify_interrupted_case(done_source, done_fixed, false).await?;

    let pending_source = "---\nname: spin\ndescription: spin\nrunvil: 0\n---\n\n\
        ## Prepare\n\n```lua\nstore.write('prepared', 'yes')\n```\n\n\
        ## Work\n\n```lua\nlocal child = tasks.spawn('Worker')\nstore.write('worked', 'yes')\nwhile true do end\n```\n\n\
        ### Worker\n\n```lua\nreturn models.infer('hold')\n```\n";
    let pending_fixed = "---\nname: spin\ndescription: spin\nrunvil: 0\n---\n\n\
        ## Prepare\n\n```lua\nstore.write('prepared', 'yes')\n```\n\n\
        ## Work\n\n```lua\nlocal child = tasks.spawn('Worker')\nstore.write('worked', 'yes')\ntasks.cancel(child)\nreturn store.read('prepared') .. ':' .. store.read('worked')\n```\n\n\
        ### Worker\n\n```lua\nreturn models.infer('hold')\n```\n";
    verify_interrupted_case(pending_source, pending_fixed, true).await?;

    // Uncaught stop-induced cancellation has no interrupted step and still replays.
    let journal = Journal::open(Path::new(":memory:"))?;
    let gate = Arc::new(Gate::new()?);
    let session = journal.start(Launch {
        prompt: "input.md".to_owned(),
        args: "{}".to_owned(),
        model: None,
    });
    let run = harness(&session, &gate, CHAT)?;
    let control = run.control();
    let stop = async {
        gate.started.notified().await;
        control.stop_round();
    };
    let (report, ()) = tokio::join!(run.run(), stop);
    let report = report?;
    assert!(report.result.as_ref().is_err_and(Error::is_canceled));
    replay_twice(&journal, &report, &gate, CHAT).await
}

struct SpinSignal {
    with_child: bool,
    writes: AtomicUsize,
    ready: std::sync::Mutex<Option<std::sync::mpsc::Sender<()>>>,
}

impl RecordObserver for SpinSignal {
    fn on_record(&self, _: RunId, _: u64, record: &Record, _: Option<&Event>, replayed: bool) {
        if replayed {
            return;
        }
        let trigger = if self.with_child {
            record.kind == RecordKind::Effect && record.payload.get("Chat").is_some()
        } else {
            record.kind == RecordKind::Answer
                && record.payload.get("Vfs").is_some()
                && self.writes.fetch_add(1, Ordering::SeqCst) + 1 == 2
        };
        if trigger
            && let Ok(mut guard) = self.ready.lock()
            && let Some(tx) = guard.take()
        {
            let _ = tx.send(());
        }
    }
}

async fn verify_interrupted_case(source: &str, fixed: &str, with_child: bool) -> TestResult<()> {
    let build =
        |text: &str, session: &Session, gate: &Arc<Gate>, obs: Option<Arc<dyn RecordObserver>>| {
            let host = Host::builder(FindTextPrompt::new("spin.md", text.to_owned())).build();
            let prompt = host.parse("spin.md")?;
            let mut setup = session.setup(gate.clone(), gate.clone());
            if let Some(obs) = obs {
                setup = setup.observe(obs);
            }
            Ok::<_, Error>(Harness::new(host, prompt, setup))
        };

    let mut attempts = 0;
    let (journal, parent, gate, safe_cut, all) = loop {
        attempts += 1;
        let journal = Journal::open(Path::new(":memory:"))?;
        let gate = Arc::new(Gate::new()?);
        let session = journal.start(Launch {
            prompt: "spin.md".to_owned(),
            args: "{}".to_owned(),
            model: None,
        });
        // A breakpoint matching inside an interrupted step must never promote
        // the canceled run into RunStatus::Paused.
        if !with_child {
            session.set_stop_condition(runvil_harness_journal::StopCondition::BeforeSection {
                section: "Spin".to_owned(),
                task_id: None,
            });
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let signal = Arc::new(SpinSignal {
            with_child,
            writes: AtomicUsize::new(0),
            ready: std::sync::Mutex::new(Some(tx)),
        });
        let run = build(source, &session, &gate, Some(signal))?;
        let control = run.control();
        let canceller = std::thread::spawn(move || {
            if rx.recv_timeout(Duration::from_secs(2)).is_ok() {
                std::thread::sleep(Duration::from_millis(20));
                control.cancel();
            }
        });
        let report = std::thread::spawn(move || -> Result<_, String> {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|err| err.to_string())?;
            rt.block_on(run.run()).map_err(|err| err.to_string())
        })
        .join()
        .map_err(|_| "run thread panicked")??;
        canceller.join().map_err(|_| "canceller thread panicked")?;
        assert!(report.result.as_ref().is_err_and(Error::is_canceled));
        let all = journal.records(report.run_id)?;
        let safe_cut = if with_child {
            all.iter()
                .position(|r| r.kind == RecordKind::Effect && r.payload.get("Chat").is_some())
                .ok_or("missing Worker Chat effect")?
                + 1
        } else {
            all.iter()
                .rposition(|r| r.kind == RecordKind::Answer && r.payload.get("Vfs").is_some())
                .ok_or("missing last Vfs answer")?
                + 1
        };
        let manifest = journal.manifest(report.run_id)?.ok_or("missing manifest")?;
        if manifest["cancel"]["after"].as_u64() != Some(safe_cut as u64) || attempts >= 3 {
            assert_eq!(
                journal.run_info(report.run_id)?.status,
                runvil_harness_journal::RunStatus::Canceled
            );
            assert_eq!(manifest["interrupted_at"], serde_json::json!(safe_cut));
            assert!(manifest.get("cancel").is_none());
            break (journal, report, gate, safe_cut, all);
        }
    };

    // Inspection remains available across the full recorded history.
    assert!(all.iter().any(|r| r.payload["kind"] == "lua_chunk_failed"));
    assert!(all.iter().any(|r| r.payload["kind"] == "run_failed"));

    // Replaying through the interrupted step must be rejected before Lua runs.
    match journal.fork(parent.run_id, ForkPoint::PauseOrEnd, None) {
        Ok(fork) => {
            let _ = build(source, &fork, &gate, None)?.run().await?;
            panic!("PauseOrEnd across an interrupted step unexpectedly succeeded");
        }
        Err(runvil_harness_journal::JournalError::ForkPointNotFound { detail, .. }) => {
            assert!(
                detail.contains(&format!("nearest safe position: {safe_cut}")),
                "unexpected detail: {detail}"
            );
        }
        Err(other) => panic!("expected ForkPointNotFound, got {other:?}"),
    }

    let crossing = if with_child {
        vec![
            ForkPoint::Record(safe_cut + 1),
            ForkPoint::Record(all.len()),
        ]
    } else {
        vec![
            ForkPoint::BeforeSection {
                section: "Spin".to_owned(),
                task_id: None,
                occurrence: 1,
            },
            ForkPoint::AfterSection {
                section: "Work".to_owned(),
                task_id: None,
                occurrence: 1,
            },
            ForkPoint::Record(safe_cut + 1),
        ]
    };
    for point in crossing {
        match journal.fork(parent.run_id, point.clone(), None) {
            Err(runvil_harness_journal::JournalError::ForkPointNotFound { detail, .. }) => {
                assert!(
                    detail.contains(&format!("nearest safe position: {safe_cut}")),
                    "point {point:?}: {detail}"
                );
            }
            other => panic!("expected ForkPointNotFound for {point:?}, got {other:?}"),
        }
    }

    // Earlier section and numeric cuts discard the marker and stay usable.
    if !with_child {
        struct Published {
            at: u64,
            ready: std::sync::Mutex<Option<std::sync::mpsc::Sender<()>>>,
        }
        impl RecordObserver for Published {
            fn on_record(&self, _: RunId, seq: u64, _: &Record, _: Option<&Event>, _: bool) {
                if seq + 1 == self.at
                    && let Ok(mut guard) = self.ready.lock()
                    && let Some(tx) = guard.take()
                {
                    let _ = tx.send(());
                }
            }
        }
        let mut rerun_attempts = 0;
        loop {
            rerun_attempts += 1;
            let unchanged_fork = journal.fork(parent.run_id, ForkPoint::Record(safe_cut), None)?;
            let (tx, rx) = std::sync::mpsc::channel();
            let obs = Arc::new(Published {
                at: safe_cut as u64,
                ready: std::sync::Mutex::new(Some(tx)),
            });
            let rerun = build(source, &unchanged_fork, &gate, Some(obs))?;
            let rerun_cancel = rerun.control();
            let stopper = std::thread::spawn(move || {
                if rx.recv_timeout(Duration::from_secs(2)).is_ok() {
                    std::thread::sleep(Duration::from_millis(20));
                    rerun_cancel.cancel();
                }
            });
            let rerun_report = std::thread::spawn(move || -> Result<_, String> {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|err| err.to_string())?;
                rt.block_on(rerun.run()).map_err(|err| err.to_string())
            })
            .join()
            .map_err(|_| "rerun thread panicked")??;
            stopper.join().map_err(|_| "stopper thread panicked")?;
            assert!(rerun_report.result.as_ref().is_err_and(Error::is_canceled));
            let rerun_manifest = journal
                .manifest(rerun_report.run_id)?
                .ok_or("missing rerun manifest")?;
            if rerun_manifest["cancel"]["after"].as_u64() != Some(safe_cut as u64)
                || rerun_attempts >= 3
            {
                assert_eq!(
                    rerun_manifest["interrupted_at"],
                    serde_json::json!(safe_cut)
                );
                break;
            }
        }
    }

    let section_fork = journal.fork(
        parent.run_id,
        ForkPoint::AfterSection {
            section: "Prepare".to_owned(),
            task_id: None,
            occurrence: 1,
        },
        None,
    )?;
    let section_child = build(fixed, &section_fork, &gate, None)?.run().await?;
    assert_eq!(section_child.result, Ok("yes:yes".to_owned()));

    let numeric_fork = journal.fork(parent.run_id, ForkPoint::Record(safe_cut), None)?;
    let numeric_child = build(fixed, &numeric_fork, &gate, None)?.run().await?;
    assert_eq!(numeric_child.result, Ok("yes:yes".to_owned()));
    let child_manifest = journal
        .manifest(numeric_child.run_id)?
        .ok_or("missing child manifest")?;
    assert!(child_manifest.get("interrupted_at").is_none());

    // The fixed child itself replays cleanly through PauseOrEnd.
    let grandchild = journal.fork(numeric_child.run_id, ForkPoint::PauseOrEnd, None)?;
    let replayed = build(fixed, &grandchild, &gate, None)?.run().await?;
    assert_eq!(replayed.result, Ok("yes:yes".to_owned()));
    Ok(())
}

#[tokio::test]
async fn inbox_release_between_adjacent_answers_replays_in_order() -> TestResult<()> {
    adjacent_answers(false).await
}

#[tokio::test]
async fn cancel_wake_between_adjacent_answers_replays_the_undelivered_send() -> TestResult<()> {
    adjacent_answers(true).await
}

async fn adjacent_answers(cancel_after_chat: bool) -> TestResult<()> {
    struct ManualTimer {
        started: Notify,
        fire: Arc<Notify>,
    }
    impl Timer for ManualTimer {
        fn sleep(&self, _: Duration) -> BoxFuture<'static, ()> {
            self.started.notify_one();
            let fire = Arc::clone(&self.fire);
            Box::pin(async move {
                fire.notified().await;
            })
        }
    }
    struct TimerObserver {
        answered: Notify,
        cancel: OnceLock<RunControl>,
    }
    impl RecordObserver for TimerObserver {
        fn on_record(&self, _: RunId, _: u64, record: &Record, _: Option<&Event>, replayed: bool) {
            if replayed || record.kind != RecordKind::Answer {
                return;
            }
            if record.payload == "Timer" {
                self.answered.notify_one();
            } else if record.payload.get("Chat").is_some()
                && let Some(control) = self.cancel.get()
            {
                // The answer is committed, but the send's BeforeStep check is still ahead.
                control.cancel();
            }
        }
    }

    let source = "---\nname: adjacent\ndescription: adjacent\nrunvil: 0\nuses: [user]\n---\n\n\
        ## Only\n\n```lua\n\
        local t = tasks.spawn('Child')\n\
        assert(tasks.join_any({ t }, { timeout = 0.05 }) == nil)\n\
        local done, ok, reply = tasks.join_any({ t })\n\
        assert(done and ok)\n\
        return reply .. '|' .. tasks.receive()\n\
        ```\n\n\
        ### Child\n\n```lua\nreturn models.infer('hello')\n```\n";
    let build = |setup: RunSetup| {
        let host = Host::builder(FindTextPrompt::new("adjacent.md", source.to_owned())).build();
        let prompt = host.parse("adjacent.md")?;
        Ok::<_, Error>(Harness::new(host, prompt, setup.has_user(true)))
    };

    let journal = Journal::open(Path::new(":memory:"))?;
    let gate = Arc::new(Gate::new()?);
    let timer = Arc::new(ManualTimer {
        started: Notify::new(),
        fire: Arc::new(Notify::new()),
    });
    let observer = Arc::new(TimerObserver {
        answered: Notify::new(),
        cancel: OnceLock::new(),
    });
    let session = journal.start(Launch {
        prompt: "adjacent.md".to_owned(),
        args: "{}".to_owned(),
        model: None,
    });
    let setup = session
        .setup(gate.clone(), timer.clone())
        .observe(observer.clone());
    let run = build(setup)?;
    let control = run.control();
    if cancel_after_chat {
        assert!(observer.cancel.set(control.clone()).is_ok());
    }
    let driver = async {
        // Wait for both Child's Chat and Only's join timer to be in flight.
        gate.started.notified().await;
        timer.started.notified().await;
        // Fire only the timer so Only silently reparks on tasks.join_any({ t }).
        timer.fire.notify_one();
        observer.answered.notified().await;
        // Both branches share one task. The timer drain and silent repark finish
        // before this branch can make the send and Child's reply ready together.
        gate.release.notify_one();
        assert!(control.send("arrived".to_owned()));
    };
    let (report, ()) = timeout(Duration::from_secs(5), async {
        tokio::join!(run.run(), driver)
    })
    .await?;
    let report = report?;
    assert_eq!(gate.calls.load(Ordering::SeqCst), 1);

    let rows = journal.stored_records(report.run_id)?;
    let timer_ans = rows
        .iter()
        .position(|r| r.record.kind == RecordKind::Answer && r.record.payload == "Timer")
        .ok_or("missing Timer answer")?;
    let chat_ans = rows
        .iter()
        .position(|r| {
            r.record.kind == RecordKind::Answer
                && r.answer
                    .as_ref()
                    .is_some_and(|a| a["Ok"]["output"][0]["blocks"][0]["text"] == "first")
        })
        .ok_or("missing Child Chat answer")?;
    let inbox = rows
        .iter()
        .position(|r| r.record.payload["kind"] == "inbox_message");
    assert_eq!(
        chat_ans,
        timer_ans + 1,
        "Timer and Chat answers must be adjacent"
    );
    if cancel_after_chat {
        assert!(report.result.as_ref().is_err_and(Error::is_canceled));
        assert_eq!(report.unread, ["arrived"]);
        assert!(inbox.is_none());
        assert!(rows.iter().all(|r| r.record.payload != "Dropped"));
    } else {
        assert_eq!(report.result, Ok("first|arrived".to_owned()));
        let inbox = inbox.ok_or("missing inbox_message")?;
        assert_eq!(
            rows[inbox].answer,
            Some(serde_json::json!({"send_after": chat_ans})),
            "inbox batch must release right between the two adjacent answers"
        );
    }

    // Replay twice through PauseOrEnd; both must preserve result and records.
    let manifest = journal.manifest(report.run_id)?.ok_or("missing manifest")?;
    let mut parent = report.run_id;
    for _ in 0..2 {
        let fork = journal.fork(parent, ForkPoint::PauseOrEnd, None)?;
        let setup = if cancel_after_chat {
            fork.setup_offline(Error::unavailable(), timer.clone())
        } else {
            fork.setup(gate.clone(), gate.clone())
        };
        let replay = timeout(Duration::from_secs(5), build(setup)?.run()).await??;
        assert_eq!(replay.result, report.result);
        assert_eq!(replay.unread, report.unread);
        assert_eq!(gate.calls.load(Ordering::SeqCst), 1);
        assert_eq!(journal.stored_records(replay.run_id)?, rows);
        let usage = journal.usage_report(replay.run_id, None, None)?;
        assert_eq!((usage.replayed_calls, usage.live_calls), (1, 0));
        let copy = journal.manifest(replay.run_id)?.ok_or("missing manifest")?;
        assert_eq!(copy["cancel"], manifest["cancel"]);
        parent = replay.run_id;
    }
    if cancel_after_chat {
        // The silent repark checks BeforeStep, AfterStep and Waiting. Appending
        // the ready Chat answer resets the check count before cancellation.
        let cancel = &manifest["cancel"];
        assert_eq!(cancel["at"], "before_step");
        assert_eq!(cancel["after"], chat_ans + 1);
        assert_eq!(cancel["checks_done"], 0);
        assert_eq!(
            cancel["wake"],
            serde_json::json!({
                "kind": "send", "released_after": timer_ans + 1, "check": 3, "texts": ["arrived"]
            })
        );
    }
    Ok(())
}
