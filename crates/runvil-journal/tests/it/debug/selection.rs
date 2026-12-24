//! A Host shares one broker across ordinary and journaled runs.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use runvil::effect::Round;
use runvil::harness::{
    InferenceBroker, LiveServices, LiveTarget, MemoryRecorder, ModelSelection, PieceSink, Record,
    RunId, RunMeta, RunRecorder, StopAt, make_recorder_error,
};
use runvil::model::{
    Completion, CompletionOptions, CompletionResult, Message, ModelBinding, ModelCatalog, ModelId,
    ModelInfo, ModelRole,
};
use runvil::{BoxFuture, Error, ErrorCode, Harness, RunSetup, ToolInfo};
use runvil_journal::{ForkPoint, Journal, Launch};

use super::{FixedTimer, program};

const FLASH: &str = "gemini-2.5-flash";
const PRO: &str = "gemini-2.5-pro";

fn id(name: &str) -> ModelId {
    ModelId::new("gemini", name).unwrap()
}

fn launch() -> Launch {
    Launch {
        prompt: "roles.md".into(),
        args: "{}".into(),
        model: None,
    }
}

fn roles(setup: RunSetup) -> Harness {
    program(
        "roles.md",
        "---\nname: roles\ndescription: Select two models\nrunvil: 0\n---\n\n\
         ## Draft\n\n```lua\nvar.draft = models.infer('draft')\n```\n\n\
         ## Check\n\n```lua\nreturn var.draft .. ':' .. models.infer(models.get('fast'), 'check')\n```\n",
        setup,
    )
}

struct SharedBroker {
    selection: ModelSelection,
    selections: AtomicUsize,
    catalogs: AtomicUsize,
    prepared: Mutex<Vec<ModelId>>,
    calls: Mutex<Vec<ModelId>>,
}

impl SharedBroker {
    fn new(selected: &str, fast: &str) -> Arc<Self> {
        Arc::new(Self {
            selection: ModelSelection {
                selected_model: Some(id(selected)),
                role_models: BTreeMap::from([(ModelRole::Fast, id(fast))]),
            },
            selections: AtomicUsize::new(0),
            catalogs: AtomicUsize::new(0),
            prepared: Mutex::new(Vec::new()),
            calls: Mutex::new(Vec::new()),
        })
    }
}

impl LiveServices for SharedBroker {
    fn prepare<'a>(&'a self, target: LiveTarget<'a>) -> BoxFuture<'a, Result<(), Error>> {
        let LiveTarget::Model(model) = target else {
            unreachable!()
        };
        self.prepared.lock().unwrap().push(model.clone());
        Box::pin(std::future::ready(Ok(())))
    }
}

impl InferenceBroker for SharedBroker {
    fn model_selection(&self) -> ModelSelection {
        self.selections.fetch_add(1, Ordering::SeqCst);
        self.selection.clone()
    }

    fn models(&self) -> BoxFuture<'static, Result<ModelCatalog, Error>> {
        self.catalogs.fetch_add(1, Ordering::SeqCst);
        let models = [id(FLASH), id(PRO), ModelId::gateway("alternate").unwrap()];
        Box::pin(std::future::ready(ModelCatalog::new(
            models.map(|model| ModelInfo::new(model, "test", None, None)),
        )))
    }

    fn supports_streaming(&self) -> bool {
        false
    }

    fn chat(
        &self,
        binding: ModelBinding,
        _: Vec<Message>,
        _: Vec<Arc<ToolInfo>>,
        _: CompletionOptions,
        _: Round,
        _: Option<PieceSink>,
    ) -> BoxFuture<'static, Result<Box<Completion>, Error>> {
        self.calls.lock().unwrap().push(binding.id().clone());
        let name = binding.id().name();
        Box::pin(std::future::ready(
            Completion::from_result(CompletionResult::Text(name.into()), name).map(Box::new),
        ))
    }
}

#[tokio::test]
async fn ordinary_and_journaled_setups_take_one_selection_each_before_listing_models() {
    let journal = Journal::open(Path::new(":memory:")).await.unwrap();
    let broker = SharedBroker::new(PRO, FLASH);
    let ordinary = RunSetup::new(
        Arc::new(MemoryRecorder::new()),
        broker.clone(),
        Arc::new(FixedTimer),
    );
    let recorded = journal
        .start(launch())
        .setup(broker.clone(), Arc::new(FixedTimer))
        .unwrap();
    assert_eq!(broker.selections.load(Ordering::SeqCst), 2);
    assert_eq!(broker.catalogs.load(Ordering::SeqCst), 0);
    for setup in [ordinary, recorded] {
        assert_eq!(setup.selected_model, Some(id(PRO)));
        assert_eq!(setup.role_models, broker.selection.role_models);
        let report = roles(setup).run().await.unwrap();
        assert_eq!(report.result.unwrap(), format!("{PRO}:{FLASH}"));
    }
    assert_eq!(broker.selections.load(Ordering::SeqCst), 2);
    assert_eq!(broker.catalogs.load(Ordering::SeqCst), 2);
    assert_eq!(
        *broker.calls.lock().unwrap(),
        [id(PRO), id(FLASH), id(PRO), id(FLASH)]
    );
}

#[tokio::test]
async fn a_gateway_launch_changes_the_selection_and_explicit_roles_take_precedence() {
    let journal = Journal::open(Path::new(":memory:")).await.unwrap();
    let broker = SharedBroker::new(PRO, FLASH);
    let gateway = journal.start(Launch {
        model: Some("alternate".into()),
        ..launch()
    });
    let setup = gateway.setup(broker.clone(), Arc::new(FixedTimer)).unwrap();
    assert_eq!(
        setup.selected_model,
        Some(ModelId::gateway("alternate").unwrap())
    );
    let report = roles(setup).run().await.unwrap();
    assert_eq!(report.result.unwrap(), format!("alternate:{FLASH}"));

    let ordinary = || {
        RunSetup::new(
            Arc::new(MemoryRecorder::new()),
            broker.clone(),
            Arc::new(FixedTimer),
        )
    };
    let swapped = ordinary().role_models(BTreeMap::from([
        (ModelRole::Default, id(FLASH)),
        (ModelRole::Fast, id(PRO)),
    ]));
    let report = roles(swapped).run().await.unwrap();
    assert_eq!(report.result.unwrap(), format!("{FLASH}:{PRO}"));
    let report = roles(ordinary().selected_model(id(FLASH)))
        .run()
        .await
        .unwrap();
    assert_eq!(report.result.unwrap(), format!("{FLASH}:{FLASH}"));
}

#[tokio::test]
async fn a_prefix_keeps_the_saved_selection_but_rejects_explicit_conflicts() {
    let journal = Journal::open(Path::new(":memory:")).await.unwrap();
    let parent = journal.start(launch());
    let setup = parent
        .setup(SharedBroker::new(PRO, FLASH), Arc::new(FixedTimer))
        .unwrap();
    let report = roles(setup).run().await.unwrap();
    assert_eq!(report.result.unwrap(), format!("{PRO}:{FLASH}"));
    let saved = journal.manifest(report.run_id).await.unwrap().unwrap();
    let live = SharedBroker::new(FLASH, PRO);
    let fork = || {
        journal.fork(
            report.run_id,
            ForkPoint::AfterSection {
                section: "Draft".into(),
                task_id: None,
                occurrence: 1,
            },
            None,
        )
    };
    let setup = |session: &runvil_journal::Session| {
        session
            .setup(live.clone(), Arc::new(FixedTimer))
            .unwrap()
            .live_services(live.clone())
    };
    for override_model in [true, false] {
        let child = fork().await.unwrap();
        let mut explicit = setup(&child);
        if override_model {
            explicit.selected_model = Some(id(FLASH));
        } else {
            explicit.role_models.insert(ModelRole::Fast, id(PRO));
        }
        let error = roles(explicit).run().await.unwrap_err();
        assert_eq!(error.code, ErrorCode::RecorderFailed);
        assert!(error.message.contains("conflicts with the recorded run"));
        assert!(child.run_id().is_none());
    }

    let child = fork().await.unwrap();
    let continued = roles(setup(&child)).run().await.unwrap();
    assert_eq!(continued.result.unwrap(), format!("{PRO}:{FLASH}"));
    let copy = journal.manifest(continued.run_id).await.unwrap().unwrap();
    assert_eq!(copy["config"], saved["config"]);
    assert_eq!(copy["models"], saved["models"]);
    assert_eq!(live.catalogs.load(Ordering::SeqCst), 0);
    assert_eq!(*live.prepared.lock().unwrap(), [id(FLASH)]);
    assert_eq!(*live.calls.lock().unwrap(), [id(FLASH)]);

    let zero = journal
        .fork(report.run_id, ForkPoint::Record(0), None)
        .await
        .unwrap();
    let fresh = roles(setup(&zero)).run().await.unwrap();
    assert_eq!(fresh.result.unwrap(), format!("{FLASH}:{PRO}"));
    assert_eq!(live.catalogs.load(Ordering::SeqCst), 1);
}

// Interrupt after the Harness saves the prepared setup and any initial
// stop, before the first event can make this a nonempty record prefix.
struct Interrupt(Arc<dyn RunRecorder>);

impl RunRecorder for Interrupt {
    fn begin_run(&self, meta: RunMeta) -> BoxFuture<'_, Result<RunId, Error>> {
        self.0.begin_run(meta)
    }

    fn record_stop(&self, run: RunId, stop: StopAt) -> BoxFuture<'_, Result<(), Error>> {
        self.0.record_stop(run, stop)
    }

    fn append(&self, _: RunId, _: Record) -> BoxFuture<'_, Result<(), Error>> {
        Box::pin(std::future::ready(Err(make_recorder_error("interrupted"))))
    }

    fn end_run(&self, _: RunId, _: Result<String, Error>) -> BoxFuture<'_, Result<(), Error>> {
        unreachable!()
    }
}

#[tokio::test]
async fn a_resume_before_record_zero_keeps_the_saved_selection_even_with_only_a_stop() {
    for stop in [true, false] {
        let journal = Journal::open(Path::new(":memory:")).await.unwrap();
        let first = journal.start(launch());
        let mut setup = first
            .setup(SharedBroker::new(PRO, FLASH), Arc::new(FixedTimer))
            .unwrap();
        setup.recorder = Arc::new(Interrupt(setup.recorder));
        let harness = roles(setup);
        if stop {
            harness.control().stop_round();
        }
        assert!(
            harness
                .run()
                .await
                .unwrap_err()
                .message
                .contains("interrupted")
        );

        let resume = journal.resume(first.run_id().unwrap()).await.unwrap();
        assert_eq!(resume.replayed_prefix_len(), 0);
        let live = SharedBroker::new(FLASH, PRO);
        let setup = resume
            .setup(live.clone(), Arc::new(FixedTimer))
            .unwrap()
            .live_services(live.clone());
        assert_eq!(setup.stops.len(), usize::from(stop));
        let report = roles(setup).run().await.unwrap();
        assert_eq!(report.result.unwrap(), format!("{PRO}:{FLASH}"));
        assert_eq!(live.catalogs.load(Ordering::SeqCst), 0);
        assert_eq!(*live.prepared.lock().unwrap(), [id(PRO), id(FLASH)]);
        assert_eq!(*live.calls.lock().unwrap(), [id(PRO), id(FLASH)]);
    }
}
