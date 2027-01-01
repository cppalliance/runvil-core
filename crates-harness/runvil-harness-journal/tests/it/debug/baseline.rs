//! Run the manual baseline alone so the process peak belongs to this workload.

use std::io::Read;
use std::sync::OnceLock;
use std::time::Instant;

use super::*;

const ROUNDS: usize = 128;
const SOURCE: &str = "\
---\nname: fan\ndescription: Repeated parallel replies\nrunvil: 0\n---\n\n\
## Draft\n\n```lua\n\
for i = 1, tonumber(args.text) do
  local r = tasks.fanout('../Worker', {'a', 'b'})
  assert(r[1].text == 'a' and r[2].text == 'b')
end
return 'done'
```

## Worker

```lua
return models.infer(item)
```
";

#[derive(Default)]
struct Probe {
    issued: OnceLock<Instant>,
    polled: Arc<OnceLock<Instant>>,
    calls: AtomicUsize,
    chats: Mutex<Vec<(u64, Record)>>,
}

impl RecordObserver for Probe {
    fn on_record(&self, _: RunId, seq: u64, record: &Record, _: Option<&Event>, _: bool) {
        if record.payload.get("Chat").is_some() {
            // The public observer sees acceptance after the write, not Engine issuance.
            if record.kind == RecordKind::Effect {
                self.issued.get_or_init(Instant::now);
            }
            let mut chats = self.chats.lock().unwrap();
            if chats.len() < 4 {
                chats.push((seq, record.clone()));
            }
        }
    }
}

impl InferenceBroker for Probe {
    fn model_selection(&self) -> runvil_types::ModelSelection {
        runvil_types::ModelSelection {
            selected_model: two_models()
                .unwrap()
                .models()
                .first()
                .map(|m| m.id().clone()),
            ..Default::default()
        }
    }

    // Compare both requests including their locally resolved options. Replay
    // reads the local view while fresh startup lists the same deployments.
    fn catalog(&self) -> ModelCatalog {
        two_models().unwrap()
    }

    fn supports_streaming(&self) -> bool {
        false
    }

    fn infer(
        &self,
        request: InferenceRequest,
        _: Option<StreamEventSink>,
    ) -> BoxFuture<'static, Result<InferenceResponse, Error>> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        let polled = self.polled.clone();
        Box::pin(async move {
            polled.get_or_init(Instant::now);
            let item = request.messages().last().unwrap().content();
            if item == "a" {
                tokio::task::yield_now().await;
            }
            InferenceResponse::text(request.model().name(), item)
        })
    }
}

// SQLite's native-endian WAL-index iChange counts write commits, including
// metadata. Sample only between runs while the same database stays open.
fn write_counter(path: &Path) -> u32 {
    let mut header = [0; 12];
    std::fs::File::open(path.with_extension("db-shm"))
        .unwrap()
        .read_exact(&mut header)
        .unwrap();
    u32::from_ne_bytes(header[8..12].try_into().unwrap())
}

#[tokio::test]
async fn a_cut_between_two_requests_keeps_the_first_and_records_the_second_once() {
    let journal = Journal::open(Path::new(":memory:")).unwrap();
    let session = journal.start(Launch {
        prompt: "fan.md".into(),
        args: json!({"text": "1"}).to_string(),
        model: None,
    });
    let run = |session: &Session, probe: Arc<Probe>| {
        let setup = session
            .setup(probe.clone(), Arc::new(FixedTimer))
            .observe(probe);
        program("fan.md", SOURCE, setup).run()
    };
    let parent = run(&session, Arc::new(Probe::default())).await.unwrap();
    assert_eq!(parent.result.unwrap(), "done");
    let original = journal.records(parent.run_id).unwrap();
    let cut = original
        .iter()
        .enumerate()
        .filter(|(_, row)| row.kind == RecordKind::Effect && row.payload.get("Chat").is_some())
        .nth(1)
        .unwrap()
        .0;
    let fork = journal
        .fork(parent.run_id, ForkPoint::Record(cut), None)
        .unwrap();
    let probe = Arc::new(Probe::default());
    let child = run(&fork, probe.clone()).await.unwrap();
    assert_eq!(child.result.unwrap(), "done");
    assert_eq!(probe.calls.load(Ordering::Relaxed), 2);
    let records = journal.records(child.run_id).unwrap();
    assert_eq!(records[..=cut], original[..=cut]);
    assert_eq!(records.len(), original.len());
    assert_eq!(
        journal.run_info(child.run_id).unwrap().replayed_records,
        u64::try_from(cut).unwrap()
    );
    assert_eq!(journal.records(parent.run_id).unwrap(), original);
}

#[tokio::test]
async fn batching_events_keeps_the_same_record_positions_and_replay() {
    let launch = Launch {
        prompt: "fan.md".into(),
        args: json!({"text": "2"}).to_string(),
        model: None,
    };
    let mut counts = Vec::new();
    let mut positions = Vec::new();
    for observe in [true, false] {
        let capture = crate::common::Capture::new();
        let journal = capture.journal();
        let session = journal.start(launch.clone());
        let probe = Arc::new(Probe::default());
        let mut setup = session.setup(probe.clone(), Arc::new(FixedTimer));
        if observe {
            setup = setup.observe(probe);
        }
        let run = program("fan.md", SOURCE, setup).run().await.unwrap();
        let recording = capture.recording();
        counts.push(recording.batches.len());
        for batch in &recording.batches {
            let entries = &batch.changes.entries;
            if entries.len() > 1 {
                assert!(!observe);
                assert!(entries.iter().all(|entry| entry.kind == "event"));
            }
        }
        assert_eq!(run.result.unwrap(), "done");
        let rows = journal.records(run.run_id).unwrap();
        positions.push(
            rows.into_iter()
                .map(|row| (row.task_id, row.task_seq, row.kind, row.effect_id))
                .collect::<Vec<_>>(),
        );
        let fork = journal
            .fork(run.run_id, ForkPoint::PauseOrEnd, None)
            .unwrap();
        let (broker, calls) = CountingBroker::new();
        let replay = program("fan.md", SOURCE, fork.setup(broker, Arc::new(FixedTimer)))
            .run()
            .await
            .unwrap();
        assert_eq!(replay.result.unwrap(), "done");
        assert_eq!(calls.load(Ordering::Relaxed), 0);
    }
    assert_eq!(positions[0], positions[1]);
    assert!(counts[1] < counts[0], "write commits: {counts:?}");
}

#[tokio::test]
#[ignore = "manual file-backed journal baseline"]
async fn fanout_and_offline_replay() {
    let path = journal_path("baseline");
    let journal = Journal::open(&path).unwrap();
    let session = journal.start(Launch {
        prompt: "fan.md".into(),
        args: json!({ "text": ROUNDS.to_string() }).to_string(),
        model: None,
    });
    let probe = Arc::new(Probe::default());
    let setup = session
        .setup(probe.clone(), Arc::new(FixedTimer))
        .observe(probe.clone());
    let before = write_counter(&path);
    let start = Instant::now();
    let parent = program("fan.md", SOURCE, setup).run().await.unwrap();
    let live = start.elapsed();
    let recorded = write_counter(&path);
    assert_eq!(parent.result.unwrap(), "done");
    assert_eq!(probe.calls.load(Ordering::Relaxed), 2 * ROUNDS);
    let latency = probe
        .polled
        .get()
        .unwrap()
        .duration_since(*probe.issued.get().unwrap());
    let cut = {
        let chats = probe.chats.lock().unwrap();
        let [(_, left), (seq, right), (_, first), (_, last)] = chats.as_slice() else {
            panic!("expected two requests and two answers");
        };
        assert_eq!(left.kind, RecordKind::Effect);
        assert_eq!(right.kind, RecordKind::Effect);
        assert_eq!(first.kind, RecordKind::Answer);
        assert_eq!(last.kind, RecordKind::Answer);
        assert_eq!(first.effect_id, right.effect_id);
        assert_eq!(last.effect_id, left.effect_id);
        usize::try_from(*seq).unwrap()
    };
    let id = parent.run_id;
    drop(session);
    let total = journal.run_info(id).unwrap().record_count;
    let (broker, calls) = CountingBroker::new();
    let start = Instant::now();
    let fork = journal.fork(id, ForkPoint::PauseOrEnd, None).unwrap();
    let setup = fork.setup(broker.clone(), Arc::new(FixedTimer));
    let replay = program("fan.md", SOURCE, setup).run().await.unwrap();
    let offline = start.elapsed();
    let replayed = write_counter(&path);
    assert_eq!(replay.result.unwrap(), "done");
    assert_eq!(fork.replayed_prefix_len(), total);
    assert_eq!(calls.load(Ordering::Relaxed), 0);
    assert_eq!(broker.catalogs.load(Ordering::Relaxed), 0);
    drop(fork);

    let start = Instant::now();
    let early = journal.fork(id, ForkPoint::Record(cut), None).unwrap();
    let selection = start.elapsed();
    // Selected rows proxy decoded visits; internal diagnostic probes are private.
    let selected = early.replayed_prefix_len();
    assert_eq!(selected, cut);
    println!(
        "rounds={ROUNDS} records={total} live={live:?} accepted_to_first_poll={latency:?} \
         replay={offline:?} live_writes={} replay_writes={} early={selection:?} early_selected={selected}",
        recorded.wrapping_sub(before),
        replayed.wrapping_sub(recorded),
    );
    drop(early);
    drop(journal);
    remove(&path);
}
