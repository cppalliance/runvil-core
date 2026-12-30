//! Replay the input the driver took, even when its event followed other records.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use runvil_context::{InferenceBroker, InferenceRequest, InferenceResponse, SharedItem};
use runvil_harness::event::Event;
use runvil_harness::harness::{FindTextPrompt, LiveServices, Record, RecordKind, RunId, Timer};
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
    started: Notify,
    release: Arc<Notify>,
    calls: AtomicUsize,
    lookups: AtomicUsize,
    catalogs: AtomicUsize,
}

struct Resolver(Arc<Gate>);

impl LiveServices for Resolver {
    fn resolve_broker(&self) -> BoxFuture<'_, Result<Arc<dyn InferenceBroker>, Error>> {
        self.0.lookups.fetch_add(1, Ordering::SeqCst);
        let broker: Arc<dyn InferenceBroker> = self.0.clone();
        Box::pin(std::future::ready(Ok(broker)))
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
    fn models(&self) -> BoxFuture<'static, Result<ModelCatalog, Error>> {
        self.catalogs.fetch_add(1, Ordering::SeqCst);
        Box::pin(async {
            ModelCatalog::new([ModelDescriptor::new(
                ModelId::new("test", "stub")?,
                "stub",
                None,
                ThinkingSupport::Never,
            )])
        })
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
    let setup = if session.replay_ready()? {
        session.setup_deferred(Arc::new(Resolver(gate.clone())), gate.clone())?
    } else {
        session.setup(gate.clone(), gate.clone())
    }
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
    let gate = Arc::new(Gate::default());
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
    for _ in 0..2 {
        let fork = journal.fork(parent, ForkPoint::PauseOrEnd, None)?;
        let replay = timeout(Duration::from_secs(5), harness(&fork, gate, script)?.run()).await??;
        assert_eq!(replay.result, original.result);
        assert_eq!(replay.unread, original.unread);
        assert_eq!(gate.calls.load(Ordering::SeqCst), calls);
        assert_eq!(gate.lookups.load(Ordering::SeqCst), 0);
        assert_eq!(gate.catalogs.load(Ordering::SeqCst), 1);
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
    let gate = Arc::new(Gate::default());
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
    assert_eq!(gate.lookups.load(Ordering::SeqCst), 1);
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
