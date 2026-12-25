//! A Host shares one broker across ordinary and journaled runs.

use std::collections::BTreeMap;
use std::num::NonZeroU32;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use std::time::Duration;

use runvil::harness::{
    EventSink, InferenceBroker, LiveServices, MemoryRecorder, ModelSelection, Record, RecordKind,
    RunId, RunMeta, RunRecorder, StopAt, make_recorder_error,
};
use runvil::model::{
    ControlSupport, InferenceRequest, InferenceResponse, ModelCatalog, ModelControls, ModelId,
    ModelInfo, ModelRole, ThinkingMode,
};
use runvil::{BoxFuture, Error, ErrorCode, ErrorFact, Harness, RunSetup};
use runvil_journal::{ForkPoint, Journal, Launch};
use serde_json::json;
use tokio::sync::{Barrier, OnceCell};
use tokio::time::timeout;

use super::{EchoFactory, FindTextPrompt, FixedTimer, Host, PackInfo, program};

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
async fn live_and_replayed_defaults_prefer_the_role_then_selection_then_catalog_order() {
    let journal = Journal::open(Path::new(":memory:")).await.unwrap();
    let broker = SharedBroker::new(PRO, FLASH);
    let alternate = ModelId::gateway("alternate").unwrap();
    for (explicit, selected, expected) in [
        (Some(alternate.clone()), Some(id(PRO)), alternate),
        (None, Some(id(PRO)), id(PRO)),
        (None, None, id(FLASH)),
    ] {
        let mut setup = journal
            .start(launch())
            .setup(broker.clone(), Arc::new(FixedTimer))
            .unwrap();
        setup.selected_model = selected;
        if let Some(default) = explicit {
            setup.role_models.insert(ModelRole::Default, default);
        }
        let report = roles(setup).run().await.unwrap();
        let text = format!("{}:{FLASH}", expected.name());
        assert_eq!(report.result.unwrap(), text);
        let fork = journal
            .fork(report.run_id, ForkPoint::PauseOrEnd, None)
            .await
            .unwrap();
        let setup = fork
            .setup(broker.clone(), Arc::new(FixedTimer))
            .unwrap()
            .selected_model(expected);
        assert_eq!(roles(setup).run().await.unwrap().result.unwrap(), text);
    }
    assert_eq!(broker.catalogs.load(Ordering::SeqCst), 3);
    assert_eq!(broker.calls.lock().unwrap().len(), 6);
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
    assert!(!divergent.replayed().await);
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

struct ProfileBroker {
    info: ModelInfo,
    catalogs: AtomicUsize,
    dispatched: AtomicUsize,
}

impl ProfileBroker {
    fn new(cap: u32) -> Arc<Self> {
        Arc::new(Self {
            info: ModelInfo::new(
                id(PRO),
                "test",
                NonZeroU32::new(8192),
                ThinkingMode::Switchable,
            )
            .with_effort_levels(vec!["low".into(), "high".into()])
            .with_controls(ModelControls {
                default_max_tokens: NonZeroU32::new(cap),
                budget_range: Some(NonZeroU32::new(32).unwrap()..=NonZeroU32::new(1024).unwrap()),
                ..ModelControls::default()
            }),
            catalogs: AtomicUsize::new(0),
            dispatched: AtomicUsize::new(0),
        })
    }
}

impl InferenceBroker for ProfileBroker {
    fn models(&self) -> BoxFuture<'static, Result<ModelCatalog, Error>> {
        self.catalogs.fetch_add(1, Ordering::SeqCst);
        Box::pin(std::future::ready(ModelCatalog::new([self.info.clone()])))
    }

    fn supports_streaming(&self) -> bool {
        false
    }

    fn infer(
        &self,
        request: InferenceRequest,
        _: Option<EventSink>,
    ) -> BoxFuture<'static, Result<InferenceResponse, Error>> {
        let result = request.resolve_for(&self.info).and_then(|request| {
            self.dispatched.fetch_add(1, Ordering::SeqCst);
            let options = request.options();
            let reply = match &options.effort {
                Some(level) => level.as_str().to_owned(),
                None => options.thinking_budget.unwrap().to_string(),
            };
            InferenceResponse::text(request.model().name(), reply)
        });
        Box::pin(std::future::ready(result))
    }
}

const REVIEW_HEADER: &str = "\
---
name: roles
description: Review with a bound model
runvil: 0
models:
  default:
    thinking: true
---

## Draft

```lua
";

const REVIEW: &str = "\
local review = models.get('default', { effort = 'highest' })
var.draft = models.infer(review, 'draft')
```

## Check

```lua
local check = models.get('default', { thinking_budget = 512 })
return var.draft .. ':' .. models.infer(check, 'check')
```
";

#[tokio::test]
async fn failed_changes_keep_the_selection_and_issue_no_effects() {
    let source = REVIEW_HEADER.to_owned()
        + "local review = models.use('default', { effort = 'highest' })\n\
           local ok, err = pcall(models.use, review, { thinking = false })\n\
           assert(not ok)\n\
           return err.reason .. ':' .. models.current().effort\n```\n";
    let journal = Journal::open(Path::new(":memory:")).await.unwrap();
    let broker = ProfileBroker::new(2048);
    let setup = journal
        .start(launch())
        .setup(broker.clone(), Arc::new(FixedTimer))
        .unwrap();
    let report = program("roles.md", &source, setup).run().await.unwrap();
    assert_eq!(report.result.unwrap(), "requirement_conflict:high");
    assert_eq!(broker.dispatched.load(Ordering::SeqCst), 0);
    let records = journal.stored_records(report.run_id).await.unwrap();
    assert!(
        records
            .iter()
            .all(|row| row.record.kind != RecordKind::Effect)
    );
}

#[tokio::test]
async fn a_tool_exchange_without_offers_is_rejected_before_recording_chat() {
    let source = REVIEW_HEADER.to_owned()
        + "local review = models.get('default', { effort = 'highest' })
           messages:user('read')
           messages:assistant('', { { id = 'c1', name = 'read', arguments = { path = 'a' } } })
           messages:tool('ok', 'c1')
           local ok, err = pcall(models.loop, review)
           assert(not ok)
           return err.reason\n```\n";
    let journal = Journal::open(Path::new(":memory:")).await.unwrap();
    let mut broker = ProfileBroker::new(2048);
    Arc::get_mut(&mut broker).unwrap().info.controls.tools = ControlSupport::WithoutThinking;
    let setup = journal
        .start(launch())
        .setup(broker.clone(), Arc::new(FixedTimer))
        .unwrap();
    let report = program("roles.md", &source, setup).run().await.unwrap();
    assert_eq!(report.result.unwrap(), "conflicting_settings");
    assert_eq!(broker.dispatched.load(Ordering::SeqCst), 0);
    let records = journal.stored_records(report.run_id).await.unwrap();
    assert!(
        records
            .iter()
            .all(|row| row.record.kind != RecordKind::Effect)
    );
}

#[tokio::test]
async fn rendered_tools_preserve_the_binding_and_only_valid_rounds_reach_chat() {
    let source = REVIEW_HEADER.replace("models:", "uses: [acme/echo]\nmodels:")
        + "local review = models.get('default', { effort = 'highest' })
           tools.offer('echo/say')
           messages:user('review')
           local ok, err = pcall(models.loop, review)
           if not ok then return err.reason end
           return messages[#messages].content\n```\n";
    let factory = EchoFactory {
        calls: Arc::new(AtomicUsize::new(0)),
        barrier: Arc::new(Barrier::new(1)),
    };
    let host = Host::builder(FindTextPrompt::new("roles.md", &source))
        .with_rust_plugin(move |registry| registry.insert(PackInfo::new("acme/echo"), factory))
        .build();
    let prompt = host.parse("roles.md").unwrap();
    let journal = Journal::open(Path::new(":memory:")).await.unwrap();
    for (support, expected, chats) in [
        (ControlSupport::WithoutThinking, "conflicting_settings", 0),
        (ControlSupport::Supported, "high", 1),
    ] {
        let mut broker = ProfileBroker::new(2048);
        Arc::get_mut(&mut broker).unwrap().info.controls.tools = support;
        let setup = journal
            .start(launch())
            .setup(broker.clone(), Arc::new(FixedTimer))
            .unwrap();
        let report = Harness::new(host.clone(), prompt.clone(), setup)
            .run()
            .await
            .unwrap();
        assert_eq!(report.result.unwrap(), expected);
        assert_eq!(broker.dispatched.load(Ordering::SeqCst), chats);
        let records = journal.stored_records(report.run_id).await.unwrap();
        let details: Vec<_> = records
            .iter()
            .filter(|row| row.record.kind == RecordKind::Effect)
            .map(|row| row.answer.as_ref().unwrap())
            .collect();
        assert_eq!(details.len(), 1 + chats);
        let render = &details[0]["Render"]["binding"];
        assert_eq!(render["required_thinking"], true);
        assert_eq!(render["requested_options"], json!({"effort": "highest"}));
        assert_eq!(render["options"]["effort"], "high");
        assert_eq!(render["options"]["max_tokens"], 2048);
        if chats == 1 {
            assert_eq!(render, &details[1]["Chat"]["binding"]);
        }
    }
}

#[tokio::test]
async fn replay_checks_the_request_even_when_a_literal_would_select_the_same_level() {
    let source = REVIEW_HEADER.to_owned() + REVIEW;
    let journal = Journal::open(Path::new(":memory:")).await.unwrap();
    let broker = ProfileBroker::new(2048);
    let setup = journal
        .start(launch())
        .setup(broker.clone(), Arc::new(FixedTimer))
        .unwrap();
    let parent = program("roles.md", &source, setup).run().await.unwrap();
    assert_eq!(parent.result.unwrap(), "high:512");
    assert_eq!(broker.dispatched.load(Ordering::SeqCst), 2);
    let records = journal.stored_records(parent.run_id).await.unwrap();
    let bindings: Vec<_> = records
        .iter()
        .filter_map(|row| row.answer.as_ref()?.pointer("/Chat/binding"))
        .collect();
    assert_eq!(bindings.len(), 2);
    assert_eq!(bindings[0]["required_thinking"], true);
    assert_eq!(
        bindings[0]["requested_options"],
        json!({"effort": "highest"})
    );
    assert_eq!(bindings[0]["options"]["effort"], "high");
    assert_eq!(
        bindings[1]["requested_options"],
        json!({"thinking_budget": 512})
    );
    assert_eq!(bindings[1]["options"]["thinking_budget"], 512);
    assert_eq!(bindings[1]["options"]["max_tokens"], 2048);

    let prefix = || {
        journal.fork(
            parent.run_id,
            ForkPoint::AfterSection {
                section: "Draft".into(),
                task_id: None,
                occurrence: 1,
            },
            None,
        )
    };
    let resolver = Resolver::new(&SharedBroker::new(PRO, FLASH), false);
    for edited in [
        source.replace("'highest'", "'high'"),
        source.replace("models:\n  default:\n    thinking: true\n", ""),
    ] {
        let child = prefix().await.unwrap();
        let setup = child
            .setup_deferred(resolver.clone(), Arc::new(FixedTimer))
            .unwrap();
        let error = program("roles.md", &edited, setup).run().await.unwrap_err();
        assert_eq!(error.code, ErrorCode::RecorderFailed);
        assert!(error.message.contains("replay diverged"), "{error}");
    }
    assert!(resolver.lookups.lock().unwrap().is_empty());
    assert!(resolver.broker.calls.lock().unwrap().is_empty());

    let changed = ProfileBroker::new(1024);
    let full = journal
        .fork(parent.run_id, ForkPoint::PauseOrEnd, None)
        .await
        .unwrap();
    let setup = full.setup(changed.clone(), Arc::new(FixedTimer)).unwrap();
    let replayed = program("roles.md", &source, setup).run().await.unwrap();
    assert_eq!(replayed.result.unwrap(), "high:512");
    assert_eq!(
        journal.stored_records(replayed.run_id).await.unwrap(),
        records
    );
    let child = prefix().await.unwrap();
    let setup = child.setup(changed.clone(), Arc::new(FixedTimer)).unwrap();
    let continued = program("roles.md", &source, setup).run().await.unwrap();
    let failure = continued.result.unwrap_err();
    assert_eq!(failure.facts[&ErrorFact::Reason], "requirement_conflict");
    assert_eq!(changed.catalogs.load(Ordering::SeqCst), 0);
    assert_eq!(changed.dispatched.load(Ordering::SeqCst), 0);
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

// Interrupt just after opening the row or just before the first event.
struct Interrupt {
    recorder: Arc<dyn RunRecorder>,
    before_discovery: bool,
}

impl RunRecorder for Interrupt {
    fn begin_run(&self, meta: RunMeta) -> BoxFuture<'_, Result<RunId, Error>> {
        Box::pin(async move {
            let run = self.recorder.begin_run(meta).await?;
            if self.before_discovery {
                return Err(make_recorder_error("interrupted before discovery"));
            }
            Ok(run)
        })
    }

    fn record_stop(&self, run: RunId, stop: StopAt) -> BoxFuture<'_, Result<(), Error>> {
        self.recorder.record_stop(run, stop)
    }

    fn append(&self, _: RunId, _: Record) -> BoxFuture<'_, Result<(), Error>> {
        Box::pin(std::future::ready(Err(make_recorder_error("interrupted"))))
    }

    fn end_run(&self, _: RunId, _: Result<String, Error>) -> BoxFuture<'_, Result<(), Error>> {
        unreachable!()
    }
}

#[tokio::test]
async fn interruption_before_discovery_needs_a_ready_broker_even_with_an_empty_prefix() {
    let journal = Journal::open(Path::new(":memory:")).await.unwrap();
    let first = journal.start(launch());
    assert!(first.replayed().await);
    assert!(first.run_id().is_none());
    let original = SharedBroker::new(PRO, FLASH);
    let mut setup = first.setup(original.clone(), Arc::new(FixedTimer)).unwrap();
    setup.recorder = Arc::new(Interrupt {
        recorder: setup.recorder,
        before_discovery: true,
    });
    let error = roles(setup).run().await.unwrap_err();
    assert!(error.message.contains("interrupted before discovery"));
    assert_eq!(original.catalogs.load(Ordering::SeqCst), 0);

    let resume = journal.resume(first.run_id().unwrap()).await.unwrap();
    assert!(resume.replayed().await);
    assert!(resume.recorded_models().unwrap().is_none());
    let live = SharedBroker::new(FLASH, PRO);
    assert!(
        resume
            .setup_deferred(Resolver::new(&live, false), Arc::new(FixedTimer))
            .is_err()
    );
    let ready = resume.setup(live.clone(), Arc::new(FixedTimer)).unwrap();
    assert_eq!(
        roles(ready).run().await.unwrap().result.unwrap(),
        format!("{PRO}:{FLASH}")
    );
    assert_eq!(live.selections.load(Ordering::SeqCst), 0);
    assert_eq!(live.catalogs.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_resume_before_record_zero_keeps_the_saved_selection_even_with_only_a_stop() {
    for stop in [true, false] {
        let journal = Journal::open(Path::new(":memory:")).await.unwrap();
        let first = journal.start(launch());
        let mut setup = first
            .setup(SharedBroker::new(PRO, FLASH), Arc::new(FixedTimer))
            .unwrap();
        setup.recorder = Arc::new(Interrupt {
            recorder: setup.recorder,
            before_discovery: false,
        });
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
        assert_eq!(resume.replaying(), stop);
        assert!(resume.recorded_models().unwrap().is_some());
        if !stop {
            assert!(resume.replayed().await);
        }
        let live = SharedBroker::new(FLASH, PRO);
        let resolver = Resolver::new(&live, false);
        let setup = resume
            .setup_deferred(resolver.clone(), Arc::new(FixedTimer))
            .unwrap();
        assert_eq!(setup.stops.len(), usize::from(stop));
        assert!(resolver.lookups.lock().unwrap().is_empty());
        let report = roles(setup).run().await.unwrap();
        assert!(resume.replayed().await);
        assert_eq!(report.result.unwrap(), format!("{PRO}:{FLASH}"));
        assert_eq!(live.selections.load(Ordering::SeqCst), 0);
        assert_eq!(live.catalogs.load(Ordering::SeqCst), 0);
        assert_eq!(*resolver.lookups.lock().unwrap(), [id(PRO), id(FLASH)]);
        assert_eq!(*live.calls.lock().unwrap(), [id(PRO), id(FLASH)]);
    }
}
