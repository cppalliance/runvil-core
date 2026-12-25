//! A Host shares one broker across ordinary and journaled runs.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use std::time::Duration;

use runvil::harness::{
    EventSink, InferenceBroker, LiveServices, MemoryRecorder, ModelSelection, Record, RunId,
    RunMeta, RunRecorder, StopAt, make_recorder_error,
};
use runvil::model::{
    InferenceRequest, InferenceResponse, ModelCatalog, ModelId, ModelInfo, ModelRole,
};
use runvil::{BoxFuture, Error, ErrorCode, Harness, RunSetup};
use runvil_journal::{ForkPoint, Journal, Launch};
use tokio::sync::{Barrier, OnceCell};
use tokio::time::timeout;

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

const ROLES: &str = "---\nname: roles\ndescription: Select two models\nrunvil: 0\n---\n\n\
         ## Draft\n\n```lua\nvar.draft = models.infer('draft')\n```\n\n\
         ## Check\n\n```lua\nreturn var.draft .. ':' .. models.infer(models.get('fast'), 'check')\n```\n";

fn roles(setup: RunSetup) -> Harness {
    program("roles.md", ROLES, setup)
}

struct SharedBroker {
    selection: ModelSelection,
    selections: AtomicUsize,
    catalogs: AtomicUsize,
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
            calls: Mutex::new(Vec::new()),
        })
    }
}

struct Resolver {
    broker: Arc<SharedBroker>,
    lookups: Mutex<Vec<ModelId>>,
    refuse: bool,
}

impl Resolver {
    fn new(broker: &Arc<SharedBroker>, refuse: bool) -> Arc<Self> {
        Arc::new(Self {
            broker: broker.clone(),
            lookups: Mutex::default(),
            refuse,
        })
    }
}

impl LiveServices for Resolver {
    fn resolve_broker<'a>(
        &'a self,
        model: &'a ModelId,
    ) -> BoxFuture<'a, Result<Arc<dyn InferenceBroker>, Error>> {
        self.lookups.lock().unwrap().push(model.clone());
        Box::pin(async move {
            if self.refuse {
                return Err(Error::unavailable());
            }
            Ok(self.broker.clone() as Arc<dyn InferenceBroker>)
        })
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

    fn infer(
        &self,
        request: InferenceRequest,
        _: Option<EventSink>,
    ) -> BoxFuture<'static, Result<InferenceResponse, Error>> {
        self.calls.lock().unwrap().push(request.model().clone());
        let name = request.model().name();
        Box::pin(std::future::ready(InferenceResponse::text(name, name)))
    }
}

#[tokio::test]
async fn ordinary_and_journaled_setups_take_one_selection_each_before_listing_models() {
    let journal = Journal::open(Path::new(":memory:")).await.unwrap();
    let broker = SharedBroker::new(PRO, FLASH);
    assert!(
        journal
            .start(launch())
            .setup_deferred(Resolver::new(&broker, false), Arc::new(FixedTimer))
            .is_err()
    );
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
    let resolver = Resolver::new(&live, false);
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
            .setup_deferred(resolver.clone(), Arc::new(FixedTimer))
            .unwrap()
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

    let full = journal
        .fork(report.run_id, ForkPoint::PauseOrEnd, None)
        .await
        .unwrap();
    let ready = full.setup(live.clone(), Arc::new(FixedTimer)).unwrap();
    assert_eq!(
        roles(ready).run().await.unwrap().result.unwrap(),
        format!("{PRO}:{FLASH}")
    );
    let full = journal
        .fork(report.run_id, ForkPoint::PauseOrEnd, None)
        .await
        .unwrap();
    assert_eq!(
        roles(setup(&full)).run().await.unwrap().result.unwrap(),
        format!("{PRO}:{FLASH}")
    );
    let divergent = fork().await.unwrap();
    let edited = ROLES.replace("'draft'", "'changed'");
    let error = program("roles.md", &edited, setup(&divergent))
        .run()
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::RecorderFailed);
    assert!(error.message.contains("replay diverged"), "{error}");
    assert!(resolver.lookups.lock().unwrap().is_empty());
    assert!(live.calls.lock().unwrap().is_empty());

    let refused = fork().await.unwrap();
    let refusal = Resolver::new(&live, true);
    let options = refused
        .setup_deferred(refusal.clone(), Arc::new(FixedTimer))
        .unwrap();
    let failed = roles(options).run().await.unwrap();
    assert!(failed.result.is_err());
    assert_eq!(*refusal.lookups.lock().unwrap(), [id(FLASH)]);
    assert!(live.calls.lock().unwrap().is_empty());
    assert!(
        journal
            .stored_records(failed.run_id)
            .await
            .unwrap()
            .iter()
            .any(|row| row.record.payload.pointer("/Chat/Err").is_some()
                && row.answer.as_ref().unwrap()["Err"]["code"] == ErrorCode::Unavailable.tag())
    );

    let child = fork().await.unwrap();
    let continued = roles(setup(&child)).run().await.unwrap();
    assert_eq!(continued.result.unwrap(), format!("{PRO}:{FLASH}"));
    let copy = journal.manifest(continued.run_id).await.unwrap().unwrap();
    assert_eq!(copy["config"], saved["config"]);
    assert_eq!(copy["models"], saved["models"]);
    assert_eq!(live.selections.load(Ordering::SeqCst), 0);
    assert_eq!(live.catalogs.load(Ordering::SeqCst), 0);
    assert_eq!(*resolver.lookups.lock().unwrap(), [id(FLASH)]);
    assert_eq!(*live.calls.lock().unwrap(), [id(FLASH)]);

    let zero = journal
        .fork(report.run_id, ForkPoint::Record(0), None)
        .await
        .unwrap();
    assert!(
        zero.setup_deferred(resolver.clone(), Arc::new(FixedTimer))
            .is_err()
    );
    let fresh = roles(zero.setup(live.clone(), Arc::new(FixedTimer)).unwrap())
        .run()
        .await
        .unwrap();
    assert_eq!(fresh.result.unwrap(), format!("{FLASH}:{PRO}"));
    assert_eq!(live.selections.load(Ordering::SeqCst), 1);
    assert_eq!(live.catalogs.load(Ordering::SeqCst), 1);
}

struct ConcurrentResolver {
    arrivals: Barrier,
    broker: OnceCell<Arc<SharedBroker>>,
    initializations: AtomicUsize,
}

impl LiveServices for ConcurrentResolver {
    fn resolve_broker<'a>(
        &'a self,
        model: &'a ModelId,
    ) -> BoxFuture<'a, Result<Arc<dyn InferenceBroker>, Error>> {
        Box::pin(async move {
            assert_eq!(model, &id(PRO));
            self.arrivals.wait().await;
            let broker = self
                .broker
                .get_or_init(|| async {
                    self.initializations.fetch_add(1, Ordering::SeqCst);
                    tokio::task::yield_now().await;
                    SharedBroker::new(FLASH, PRO)
                })
                .await;
            Ok(broker.clone() as Arc<dyn InferenceBroker>)
        })
    }
}

#[tokio::test]
async fn parallel_live_rounds_can_share_initialization_for_one_archived_model() {
    let journal = Journal::open(Path::new(":memory:")).await.unwrap();
    let source = "---\nname: roles\ndescription: Concurrent lookups\nrunvil: 0\n---\n\n\
        ## Draft\n\n```lua\nvar.draft = models.infer('draft')\n```\n\n\
        ## Check\n\n```lua\nlocal r = tasks.fanout('../Worker', {'a', 'b'})\nreturn r[1].text .. ':' .. r[2].text\n```\n\n\
        ## Worker\n\n```lua\nreturn models.infer(item)\n```\n";
    let setup = journal
        .start(launch())
        .setup(SharedBroker::new(PRO, FLASH), Arc::new(FixedTimer))
        .unwrap();
    let parent = program("roles.md", source, setup).run().await.unwrap();
    assert_eq!(parent.result.unwrap(), format!("{PRO}:{PRO}"));
    let child = journal
        .fork(
            parent.run_id,
            ForkPoint::AfterSection {
                section: "Draft".into(),
                task_id: None,
                occurrence: 1,
            },
            None,
        )
        .await
        .unwrap();
    let resolver = Arc::new(ConcurrentResolver {
        arrivals: Barrier::new(2),
        broker: OnceCell::new(),
        initializations: AtomicUsize::new(0),
    });
    let setup = child
        .setup_deferred(resolver.clone(), Arc::new(FixedTimer))
        .unwrap();
    let report = timeout(
        Duration::from_secs(5),
        program("roles.md", source, setup).run(),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(report.result.unwrap(), format!("{PRO}:{PRO}"));
    assert_eq!(resolver.initializations.load(Ordering::SeqCst), 1);
    let broker = resolver.broker.get().unwrap();
    assert_eq!(*broker.calls.lock().unwrap(), [id(PRO), id(PRO)]);
    assert_eq!(broker.catalogs.load(Ordering::SeqCst), 0);
    assert_eq!(broker.selections.load(Ordering::SeqCst), 0);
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
        let resolver = Resolver::new(&live, false);
        let setup = resume
            .setup_deferred(resolver.clone(), Arc::new(FixedTimer))
            .unwrap();
        assert_eq!(setup.stops.len(), usize::from(stop));
        assert!(resolver.lookups.lock().unwrap().is_empty());
        let report = roles(setup).run().await.unwrap();
        assert_eq!(report.result.unwrap(), format!("{PRO}:{FLASH}"));
        assert_eq!(live.selections.load(Ordering::SeqCst), 0);
        assert_eq!(live.catalogs.load(Ordering::SeqCst), 0);
        assert_eq!(*resolver.lookups.lock().unwrap(), [id(PRO), id(FLASH)]);
        assert_eq!(*live.calls.lock().unwrap(), [id(PRO), id(FLASH)]);
    }
}
