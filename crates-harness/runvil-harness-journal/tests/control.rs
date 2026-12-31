//! Replay the input the driver took, even when its event followed other records.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use runvil_context::{InferenceBroker, InferenceRequest, InferenceResponse, SharedItem};
use runvil_harness::event::Event;
use runvil_harness::harness::{FindTextPrompt, Record, RecordKind, RunId, Timer};
use runvil_harness::{Harness, Host, RunReport};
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
        let mut child = std::process::Command::new(std::env::current_exe()?)
            .arg("--exact")
            .arg("interrupted_lua_step_rejects_crossing_cuts_and_keeps_earlier_cuts_usable")
            .arg("--nocapture")
            .env(INTERRUPTED_ENV, "1")
            .spawn()?;
        let deadline = std::time::Instant::now() + Duration::from_secs(8);
        loop {
            if let Some(status) = child.try_wait()? {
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
        .build()?;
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
    }
    impl RecordObserver for TimerObserver {
        fn on_record(&self, _: RunId, _: u64, record: &Record, _: Option<&Event>, replayed: bool) {
            if !replayed && record.kind == RecordKind::Answer && record.payload == "Timer" {
                self.answered.notify_one();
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
    let build = |session: &Session,
                 gate: &Arc<Gate>,
                 timer: Arc<dyn Timer>,
                 obs: Option<Arc<dyn RecordObserver>>| {
        let host = Host::builder(FindTextPrompt::new("adjacent.md", source.to_owned())).build();
        let prompt = host.parse("adjacent.md")?;
        let mut setup = session.setup(gate.clone(), timer).has_user(true);
        if let Some(obs) = obs {
            setup = setup.observe(obs);
        }
        Ok::<_, Error>(Harness::new(host, prompt, setup))
    };

    let journal = Journal::open(Path::new(":memory:"))?;
    let gate = Arc::new(Gate::new()?);
    let timer = Arc::new(ManualTimer {
        started: Notify::new(),
        fire: Arc::new(Notify::new()),
    });
    let observer = Arc::new(TimerObserver {
        answered: Notify::new(),
    });
    let session = journal.start(Launch {
        prompt: "adjacent.md".to_owned(),
        args: "{}".to_owned(),
        model: None,
    });
    let run = build(&session, &gate, timer.clone(), Some(observer.clone()))?;
    let control = run.control();
    let driver = async {
        // Wait for both Child's Chat and Only's join timer to be in flight.
        gate.started.notified().await;
        timer.started.notified().await;
        // Fire only the timer so Only silently reparks on tasks.join_any({ t }).
        timer.fire.notify_one();
        observer.answered.notified().await;
        tokio::task::yield_now().await;
        // Release Child's reply and external input together at the exact next position.
        gate.release.notify_one();
        assert!(control.send("arrived".to_owned()));
    };
    let (report, ()) = timeout(Duration::from_secs(5), async {
        tokio::join!(run.run(), driver)
    })
    .await?;
    let report = report?;
    assert_eq!(report.result, Ok("first|arrived".to_owned()));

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
        .position(|r| r.record.payload["kind"] == "inbox_message")
        .ok_or("missing inbox_message")?;
    assert_eq!(
        chat_ans,
        timer_ans + 1,
        "Timer and Chat answers must be adjacent"
    );
    assert_eq!(
        rows[inbox].answer,
        Some(serde_json::json!({"send_after": chat_ans})),
        "inbox batch must release right between the two adjacent answers"
    );

    // Replay twice through PauseOrEnd; both must preserve result and records.
    let calls = gate.calls.load(Ordering::SeqCst);
    let mut parent = report.run_id;
    for _ in 0..2 {
        let fork = journal.fork(parent, ForkPoint::PauseOrEnd, None)?;
        let replay = timeout(
            Duration::from_secs(5),
            build(&fork, &gate, gate.clone(), None)?.run(),
        )
        .await??;
        assert_eq!(replay.result, report.result);
        assert_eq!(replay.unread, report.unread);
        assert_eq!(gate.calls.load(Ordering::SeqCst), calls);
        assert_eq!(journal.stored_records(replay.run_id)?, rows);
        parent = replay.run_id;
    }
    Ok(())
}

#[derive(Default)]
struct StopObserver {
    waiting: Notify,
    stopped: Notify,
    cancel_on_stop: std::sync::OnceLock<runvil_harness::RunControl>,
    stop_on_stop: std::sync::OnceLock<runvil_harness::RunControl>,
}

impl RecordObserver for StopObserver {
    fn on_record(&self, _: RunId, _: u64, record: &Record, _: Option<&Event>, replayed: bool) {
        if !replayed && record.task_id == "0" && record.payload["kind"] == "inbox_waiting" {
            self.waiting.notify_one();
        }
    }
    fn on_stop(&self, _: RunId, _: runvil_harness::harness::StopAt) {
        if let Some(control) = self.cancel_on_stop.get() {
            control.cancel();
        }
        if let Some(control) = self.stop_on_stop.get() {
            control.stop_round();
        }
        self.stopped.notify_one();
    }
}

struct CancelOnLastInherited {
    target: u64,
    control: std::sync::OnceLock<runvil_harness::RunControl>,
}

impl RecordObserver for CancelOnLastInherited {
    fn on_record(&self, _: RunId, seq: u64, _: &Record, _: Option<&Event>, replayed: bool) {
        if replayed
            && seq + 1 == self.target
            && let Some(control) = self.control.get()
        {
            control.cancel();
        }
    }
}

struct CrashAfterCancel {
    inner: runvil_journal::SqliteJournal,
    armed: Arc<std::sync::atomic::AtomicBool>,
}

struct CrashWriter {
    inner: Box<dyn runvil_journal::ArchiveWriter>,
    armed: Arc<std::sync::atomic::AtomicBool>,
    saw_cancel: bool,
}

impl runvil_journal::Journal for CrashAfterCancel {
    fn start(&self, input: &str) -> runvil_journal::Result<Box<dyn runvil_journal::RunWriter>> {
        self.inner.start(input)
    }
    fn snapshot(
        &self,
        run: runvil_journal::RunId,
    ) -> runvil_journal::Result<Box<dyn runvil_journal::RunView + '_>> {
        self.inner.snapshot(run)
    }
}

impl runvil_journal::ArchiveReader for CrashAfterCancel {
    fn runs(&self) -> runvil_journal::Result<Vec<runvil_journal::ArchiveInfo>> {
        self.inner.runs()
    }
    fn archive(
        &self,
        run: runvil_journal::RunId,
    ) -> runvil_journal::Result<Box<dyn runvil_journal::ArchiveView + '_>> {
        self.inner.archive(run)
    }
}

impl runvil_journal::ForkJournal for CrashAfterCancel {
    fn begin_archive(
        &self,
        origin: runvil_journal::Origin,
        input: &str,
    ) -> runvil_journal::Result<Box<dyn runvil_journal::ArchiveWriter>> {
        Ok(Box::new(CrashWriter {
            inner: self.inner.begin_archive(origin, input)?,
            armed: Arc::clone(&self.armed),
            saw_cancel: false,
        }))
    }
    fn abandon(
        &self,
        run: runvil_journal::RunId,
        guard: runvil_journal::AbandonGuard,
        outcome: &str,
    ) -> runvil_journal::Result<()> {
        self.inner.abandon(run, guard, outcome)
    }
}

impl runvil_journal::RunWriter<runvil_journal::ArchiveBatch> for CrashWriter {
    fn id(&self) -> runvil_journal::RunId {
        self.inner.id()
    }
    fn commit(
        &mut self,
        batch: &runvil_journal::ArchiveBatch,
    ) -> runvil_journal::Result<runvil_journal::Position> {
        if self.saw_cancel && !batch.changes.entries.is_empty() {
            return Err(runvil_journal::Error::Invalid("simulated crash".into()));
        }
        let pos = self.inner.commit(batch)?;
        if self.armed.load(Ordering::SeqCst)
            && batch
                .changes
                .state
                .as_deref()
                .is_some_and(|s| s.contains("\"cancel\""))
        {
            self.saw_cancel = true;
        }
        Ok(pos)
    }
}

impl runvil_journal::ArchiveWriter for CrashWriter {
    fn publish_prefix(&mut self) -> runvil_journal::Result<runvil_journal::Position> {
        self.inner.publish_prefix()
    }
}

fn build_receive_harness(
    source: &str,
    session: &Session,
    broker: &Arc<Gate>,
    obs: Option<Arc<dyn RecordObserver>>,
) -> Result<Harness, Error> {
    let host = Host::builder(FindTextPrompt::new("input.md", source.to_owned())).build();
    let prompt = host.parse("input.md")?;
    let mut setup = session.setup(broker.clone(), broker.clone()).has_user(true);
    if let Some(obs) = obs {
        setup = setup.observe(obs);
    }
    Ok(Harness::new(host, prompt, setup))
}

#[tokio::test]
async fn terminal_cancellation_after_same_position_stop_recovers_on_pause_or_end() -> TestResult<()>
{
    let source = "---\nname: input\ndescription: input\nrunvil: 0\nuses: [user]\n---\n\n\
         ## Only\n\n```lua\nreturn tasks.receive()\n```\n";
    let gate = Arc::new(Gate::new()?);

    // Crash right after the Waiting stop note and cancel metadata commit, before `run_failed`.
    let armed = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let crash_db = Arc::new(CrashAfterCancel {
        inner: runvil_journal::SqliteJournal::memory()?,
        armed: Arc::clone(&armed),
    });
    let interrupted = Journal::from_backend(crash_db);
    let session = interrupted.start(Launch {
        prompt: "input.md".to_owned(),
        args: "{}".to_owned(),
        model: None,
    });
    let observer = Arc::new(StopObserver::default());
    let run = build_receive_harness(source, &session, &gate, Some(observer.clone()))?;
    let control = run.control();
    let (crashed, ()) = timeout(Duration::from_secs(5), async {
        tokio::join!(run.run(), async {
            observer.waiting.notified().await;
            control.stop_round();
            observer.stopped.notified().await;
            tokio::task::yield_now().await;
            control.cancel();
        })
    })
    .await?;
    assert!(crashed.is_err());
    armed.store(false, Ordering::SeqCst);

    let interrupted_id = session.run_id().ok_or("missing interrupted run id")?;
    let cut = interrupted.records(interrupted_id)?.len();
    let saved = interrupted
        .manifest(interrupted_id)?
        .ok_or("missing interrupted manifest")?;
    assert_eq!(saved["cancel"]["after"], cut);
    assert!(saved["cancel"]["checks_done"].as_u64().unwrap_or(0) > 0);

    // PauseOrEnd recovers the terminal cancellation cleanly and replays again.
    let mut parent = interrupted_id;
    for _ in 0..2 {
        let fork = interrupted.fork(parent, ForkPoint::PauseOrEnd, None)?;
        let replayed = timeout(
            Duration::from_secs(5),
            build_receive_harness(source, &fork, &gate, None)?.run(),
        )
        .await??;
        assert!(replayed.result.as_ref().is_err_and(Error::is_canceled));
        parent = replayed.run_id;
    }

    // Live cancel before cut-position controls diverges without leaving `manifest["cancel"]`.
    let raced_fork = interrupted.fork(interrupted_id, ForkPoint::PauseOrEnd, None)?;
    let raced_obs = Arc::new(CancelOnLastInherited {
        target: cut as u64,
        control: std::sync::OnceLock::new(),
    });
    let raced_dyn: Arc<dyn RecordObserver> = Arc::clone(&raced_obs) as _;
    let raced_run = build_receive_harness(source, &raced_fork, &gate, Some(raced_dyn))?;
    let _ = raced_obs.control.set(raced_run.control());
    assert!(raced_run.run().await.is_err());
    let raced_id = raced_fork.run_id().ok_or("missing raced child id")?;
    let raced_manifest = interrupted
        .manifest(raced_id)?
        .ok_or("missing raced manifest")?;
    assert!(raced_manifest.get("cancel").is_none());

    // Pre-publish live cancel (before `Harness::run` replays the prefix) must
    // also fail the child without leaving `manifest["cancel"]` behind.
    let pre_fork = interrupted.fork(interrupted_id, ForkPoint::PauseOrEnd, None)?;
    let pre_run = build_receive_harness(source, &pre_fork, &gate, None)?;
    pre_run.control().cancel();
    let pre_err = pre_run
        .run()
        .await
        .err()
        .ok_or("expected pre-publish divergence")?;
    assert_eq!(pre_err.code, runvil_types::ErrorCode::RecorderFailed);
    let pre_id = pre_fork.run_id().ok_or("missing pre-publish child id")?;
    let pre_manifest = interrupted
        .manifest(pre_id)?
        .ok_or("missing pre-publish manifest")?;
    assert!(pre_manifest.get("cancel").is_none());

    // Pre-publish live cancel at an earlier check on a completed `Canceled`
    // parent whose trailing failure events match `old` must still diverge
    // without publishing or writing `manifest["cancel"]`.
    let completed_race = interrupted.fork(parent, ForkPoint::PauseOrEnd, None)?;
    let completed_obs = Arc::new(CancelOnLastInherited {
        target: cut as u64,
        control: std::sync::OnceLock::new(),
    });
    let completed_dyn: Arc<dyn RecordObserver> = Arc::clone(&completed_obs) as _;
    let completed_run = build_receive_harness(source, &completed_race, &gate, Some(completed_dyn))?;
    let _ = completed_obs.control.set(completed_run.control());
    let completed_err = completed_run
        .run()
        .await
        .err()
        .ok_or("expected completed-parent pre-publish cancel divergence")?;
    assert_eq!(completed_err.code, runvil_types::ErrorCode::RecorderFailed);
    let completed_id = completed_race.run_id().ok_or("missing completed_race id")?;
    assert_eq!(
        interrupted.run_info(completed_id)?.status,
        runvil_harness_journal::RunStatus::Failed
    );
    assert!(
        interrupted
            .manifest(completed_id)?
            .ok_or("missing completed_race manifest")?
            .get("cancel")
            .is_none()
    );

    // Post-publish live `stop_round()` before inherited terminal `Control::Cancel`
    // must diverge rather than recording an unrecorded stop into the child.
    let extra_stop_fork = interrupted.fork(interrupted_id, ForkPoint::PauseOrEnd, None)?;
    let extra_stop_obs = Arc::new(StopObserver::default());
    let extra_stop_dyn: Arc<dyn RecordObserver> = Arc::clone(&extra_stop_obs) as _;
    let extra_stop_run =
        build_receive_harness(source, &extra_stop_fork, &gate, Some(extra_stop_dyn))?;
    let _ = extra_stop_obs.stop_on_stop.set(extra_stop_run.control());
    let extra_stop_err = extra_stop_run
        .run()
        .await
        .err()
        .ok_or("expected post-publish extra stop divergence")?;
    assert_eq!(extra_stop_err.code, runvil_types::ErrorCode::RecorderFailed);
    let extra_stop_id = extra_stop_fork
        .run_id()
        .ok_or("missing extra_stop_fork id")?;
    assert_eq!(
        interrupted.run_info(extra_stop_id)?.status,
        runvil_harness_journal::RunStatus::Failed
    );

    // Explicit Record(cut) excludes both the terminal stop and terminal cancellation.
    let explicit = interrupted.fork(interrupted_id, ForkPoint::Record(cut), None)?;
    let resumed = build_receive_harness(source, &explicit, &gate, None)?;
    let resumed_control = resumed.control();
    let (live, ()) = timeout(Duration::from_secs(5), async {
        tokio::join!(resumed.run(), async {
            tokio::task::yield_now().await;
            assert!(resumed_control.send("live".to_owned()));
        })
    })
    .await?;
    assert_eq!(live?.result, Ok("live".to_owned()));

    verify_same_check_and_switch_recovery(source, &gate).await
}

async fn verify_same_check_and_switch_recovery(source: &str, gate: &Arc<Gate>) -> TestResult<()> {
    use runvil_journal::ArchiveReader as _;
    let armed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let crash_db = Arc::new(CrashAfterCancel {
        inner: runvil_journal::SqliteJournal::memory()?,
        armed: Arc::clone(&armed),
    });
    let journal = Journal::from_backend(crash_db.clone());
    let seed_session = journal.start(Launch {
        prompt: "input.md".to_owned(),
        args: "{}".to_owned(),
        model: None,
    });
    let seed_obs = Arc::new(StopObserver::default());
    let seed_run = build_receive_harness(source, &seed_session, gate, Some(seed_obs.clone()))?;
    let seed_control = seed_run.control();
    let (seed_report, ()) = timeout(Duration::from_secs(5), async {
        tokio::join!(seed_run.run(), async {
            seed_obs.waiting.notified().await;
            assert!(seed_control.send("done".to_owned()));
        })
    })
    .await?;
    let seed_report = seed_report?;
    let seed_cut = journal
        .records(seed_report.run_id)?
        .iter()
        .position(|r| r.payload["kind"] == "inbox_waiting")
        .ok_or("missing seed inbox_waiting")?
        + 1;

    // Same-position catalog switch + Waiting stop + cancel recovery.
    let alt_gate = Arc::new(Gate {
        catalog: ModelCatalog::new([ModelDescriptor::new(
            ModelId::new("test", "alt")?,
            "alt",
            None,
            ThinkingSupport::Never,
        )])?,
        ..Gate::default()
    });
    armed.store(true, Ordering::SeqCst);
    let switch_fork = journal.fork(seed_report.run_id, ForkPoint::Record(seed_cut), None)?;
    let switch_obs = Arc::new(StopObserver::default());
    let switch_run =
        build_receive_harness(source, &switch_fork, &alt_gate, Some(switch_obs.clone()))?;
    let switch_control = switch_run.control();
    let (crashed, ()) = timeout(Duration::from_secs(5), async {
        tokio::join!(switch_run.run(), async {
            tokio::task::yield_now().await;
            switch_control.stop_round();
            switch_obs.stopped.notified().await;
            tokio::task::yield_now().await;
            switch_control.cancel();
        })
    })
    .await?;
    assert!(crashed.is_err());
    armed.store(false, Ordering::SeqCst);

    let crashed_id = switch_fork.run_id().ok_or("missing crashed child id")?;
    let check_setup = journal
        .fork(crashed_id, ForkPoint::PauseOrEnd, None)?
        .setup(alt_gate.clone(), alt_gate.clone());
    assert!(check_setup.controls.iter().any(|(p, c)| {
        p.after == seed_cut as u64 && matches!(c, runvil_harness::harness::Control::Catalog(..))
    }));
    assert!(check_setup.controls.iter().any(|(p, c)| {
        p.after == seed_cut as u64 && matches!(c, runvil_harness::harness::Control::Stop(0))
    }));
    drop(check_setup);

    let mut switch_parent = crashed_id;
    for _ in 0..2 {
        let recovery = journal.fork(switch_parent, ForkPoint::PauseOrEnd, None)?;
        let replayed = timeout(
            Duration::from_secs(5),
            build_receive_harness(source, &recovery, &alt_gate, None)?.run(),
        )
        .await??;
        assert!(replayed.result.as_ref().is_err_and(Error::is_canceled));
        switch_parent = replayed.run_id;
    }

    // Same-check Waiting stop -> next iteration BeforeStep cancel recovery.
    armed.store(true, Ordering::SeqCst);
    let same_fork = journal.fork(seed_report.run_id, ForkPoint::Record(seed_cut), None)?;
    let same_obs = Arc::new(StopObserver::default());
    let same_run = build_receive_harness(source, &same_fork, gate, Some(same_obs.clone()))?;
    let same_control = same_run.control();
    let _ = same_obs.cancel_on_stop.set(same_control.clone());
    let _ = timeout(Duration::from_secs(5), async {
        tokio::join!(same_run.run(), async {
            tokio::task::yield_now().await;
            same_control.stop_round();
        })
    })
    .await?;
    armed.store(false, Ordering::SeqCst);
    let same_raw =
        runvil_journal::RunId::try_from(same_fork.run_id().ok_or("missing same_fork id")?.get())?;
    let stop_check = crash_db
        .inner
        .archive(same_raw)?
        .notes(
            runvil_journal::Position(seed_cut as u64)
                ..runvil_journal::Position(seed_cut as u64 + 1),
        )?
        .into_iter()
        .find_map(|note| serde_json::from_str::<serde_json::Value>(&note.body).ok())
        .and_then(|v| v["check"].as_u64())
        .ok_or("missing waiting stop note")?;
    assert!(stop_check > 0);
    let same_manifest = journal
        .manifest(RunId::from_raw(same_raw.get()))?
        .ok_or("missing same_fork manifest")?;
    assert_eq!(same_manifest["cancel"]["checks_done"], stop_check);
    assert_eq!(same_manifest["cancel"]["at"], "waiting");
    let mut same_parent = RunId::from_raw(same_raw.get());
    for _ in 0..2 {
        let recovery = journal.fork(same_parent, ForkPoint::PauseOrEnd, None)?;
        let replayed = timeout(
            Duration::from_secs(5),
            build_receive_harness(source, &recovery, gate, None)?.run(),
        )
        .await??;
        assert!(replayed.result.as_ref().is_err_and(Error::is_canceled));
        same_parent = replayed.run_id;
    }

    // Clearing `setup.controls` on a cancel-only fork must also fail with `RecorderFailed`.
    armed.store(true, Ordering::SeqCst);
    let cancel_only_fork = journal.fork(seed_report.run_id, ForkPoint::Record(seed_cut), None)?;
    let cancel_only_run = build_receive_harness(source, &cancel_only_fork, gate, None)?;
    let cancel_only_control = cancel_only_run.control();
    let _ = timeout(Duration::from_secs(5), async {
        tokio::join!(cancel_only_run.run(), async {
            tokio::task::yield_now().await;
            cancel_only_control.cancel();
        })
    })
    .await?;
    armed.store(false, Ordering::SeqCst);
    let cancel_only_id = cancel_only_fork
        .run_id()
        .ok_or("missing cancel_only_fork id")?;
    let stripped_fork = journal.fork(cancel_only_id, ForkPoint::PauseOrEnd, None)?;
    let mut stripped_setup = stripped_fork
        .setup(gate.clone(), gate.clone())
        .has_user(true);
    stripped_setup.controls.clear();
    let host = Host::builder(FindTextPrompt::new("input.md", source.to_owned())).build();
    let prompt = host.parse("input.md")?;
    let stripped_run = Harness::new(host, prompt, stripped_setup);
    let stripped_control = stripped_run.control();
    let (stripped_res, ()) = timeout(Duration::from_secs(5), async {
        tokio::join!(stripped_run.run(), async {
            tokio::task::yield_now().await;
            let _ = stripped_control.send("unexpected".to_owned());
        })
    })
    .await?;
    assert_eq!(
        stripped_res
            .err()
            .ok_or("expected stripped controls failure")?
            .code,
        runvil_types::ErrorCode::RecorderFailed
    );
    Ok(())
}
