//! A Host shares one broker across ordinary and journaled runs.

use std::collections::BTreeMap;
use std::num::{NonZeroU32, NonZeroUsize};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use std::time::Duration;

use runvil_harness::harness::{LiveServices, MemoryRecorder, RecordKind, RunModels};
use runvil_harness::{Harness, RunSetup};
use runvil_harness_journal::{ForkPoint, Journal, Launch};
use runvil_types::{
    BoxFuture, Error, ErrorCode, ErrorFact, InferenceBroker, InferenceRequest, InferenceResponse,
    ModelCatalog, ModelControlSupport, ModelControls, ModelDescriptor, ModelId, ModelRole,
    ModelSelection, StreamEventSink, ThinkingSupport,
};
use serde_json::json;
use tokio::sync::Barrier;
use tokio::time::timeout;

use super::{Echo, FixedTimer, program};

#[path = "selection-replay.rs"]
mod replay;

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
    paused: Option<Arc<tokio::sync::Notify>>,
    yield_first: bool,
    selection: ModelSelection,
    selections: AtomicUsize,
    catalogs: AtomicUsize,
    calls: Mutex<Vec<ModelId>>,
}

impl SharedBroker {
    fn new(selected: &str, fast: &str) -> Arc<Self> {
        Arc::new(Self {
            paused: None,
            yield_first: false,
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
    local: RunModels,
    lookups: AtomicUsize,
    refuse: bool,
}

impl Resolver {
    fn new(broker: &Arc<SharedBroker>, refuse: bool) -> Arc<Self> {
        Arc::new(Self {
            broker: broker.clone(),
            local: RunModels::default(),
            lookups: AtomicUsize::new(0),
            refuse,
        })
    }
}

impl LiveServices for Resolver {
    fn local_models(&self) -> RunModels {
        self.local.clone()
    }

    fn resolve_broker(&self) -> BoxFuture<'_, Result<Arc<dyn InferenceBroker>, Error>> {
        self.lookups.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            // Let parallel rounds join the pending lookup.
            tokio::task::yield_now().await;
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

    fn local_catalog(&self) -> ModelCatalog {
        let models = [
            id(FLASH),
            id(PRO),
            ModelId::new("test", "alternate").unwrap(),
        ];
        ModelCatalog::new(models.map(|model| ModelDescriptor::new(model, "test", None, None)))
            .unwrap()
    }

    fn models(&self) -> BoxFuture<'static, Result<ModelCatalog, Error>> {
        if let Some(paused) = &self.paused {
            paused.notify_one();
            return Box::pin(std::future::pending());
        }
        self.catalogs.fetch_add(1, Ordering::SeqCst);
        Box::pin(std::future::ready(Ok(self.local_catalog())))
    }

    fn supports_streaming(&self) -> bool {
        false
    }

    fn infer(
        &self,
        request: InferenceRequest,
        _: Option<StreamEventSink>,
    ) -> BoxFuture<'static, Result<InferenceResponse, Error>> {
        let mut calls = self.calls.lock().unwrap();
        calls.push(request.model().clone());
        let name = request.model().name();
        let response = InferenceResponse::text(name, name);
        if self.yield_first && calls.len() == 1 {
            return Box::pin(async move {
                tokio::task::yield_now().await;
                response
            });
        }
        Box::pin(std::future::ready(response))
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
        .setup(broker.clone(), Arc::new(FixedTimer));
    assert_eq!(broker.selections.load(Ordering::SeqCst), 2);
    assert_eq!(broker.catalogs.load(Ordering::SeqCst), 0);
    for setup in [ordinary, recorded] {
        assert_eq!(setup.selected_model, Some(id(PRO)));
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
async fn a_launch_label_keeps_the_broker_selection_and_explicit_roles_take_precedence() {
    let journal = Journal::open(Path::new(":memory:")).await.unwrap();
    let broker = SharedBroker::new(PRO, FLASH);
    let session = journal.start(Launch {
        model: Some("alternate".into()),
        ..launch()
    });
    let setup = session.setup(broker.clone(), Arc::new(FixedTimer));
    assert_eq!(setup.selected_model, Some(id(PRO)));
    let report = roles(setup).run().await.unwrap();
    assert_eq!(report.result.unwrap(), format!("{PRO}:{FLASH}"));
    let saved = journal.run_info(report.run_id).await.unwrap();
    assert_eq!(saved.launch.model.as_deref(), Some("alternate"));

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
    let edited = ordinary().role_model(ModelRole::Strong, id(PRO));
    assert_eq!(
        roles(edited).run().await.unwrap().result.unwrap(),
        format!("{PRO}:{FLASH}")
    );
    let cleared = ordinary()
        .role_model(ModelRole::Fast, id(FLASH))
        .role_models(BTreeMap::new());
    assert_eq!(
        roles(cleared).run().await.unwrap().result.unwrap(),
        format!("{PRO}:{PRO}")
    );
}

#[tokio::test]
async fn fresh_defaults_prefer_the_role_then_selection_then_catalog_order_and_replay_offline() {
    let journal = Journal::open(Path::new(":memory:")).await.unwrap();
    let broker = SharedBroker::new(PRO, FLASH);
    let alternate = ModelId::new("test", "alternate").unwrap();
    for (explicit, selected, expected) in [
        (Some(alternate.clone()), Some(id(PRO)), alternate),
        (None, Some(id(PRO)), id(PRO)),
        (None, None, id(FLASH)),
    ] {
        let mut setup = journal
            .start(launch())
            .setup(broker.clone(), Arc::new(FixedTimer));
        setup.selected_model = selected;
        if let Some(default) = explicit {
            setup = setup.role_model(ModelRole::Default, default);
        }
        let report = roles(setup).run().await.unwrap();
        let text = format!("{}:{FLASH}", expected.name());
        assert_eq!(report.result.unwrap(), text);
        let fork = journal
            .fork(report.run_id, ForkPoint::PauseOrEnd, None)
            .await
            .unwrap();
        let offline = Resolver::new(&broker, true);
        let setup = fork
            .setup_deferred(offline.clone(), Arc::new(FixedTimer))
            .unwrap();
        assert_eq!(roles(setup).run().await.unwrap().result.unwrap(), text);
        assert_eq!(offline.lookups.load(Ordering::SeqCst), 0);
    }
    assert_eq!(broker.selections.load(Ordering::SeqCst), 3);
    assert_eq!(broker.catalogs.load(Ordering::SeqCst), 3);
    assert_eq!(broker.calls.lock().unwrap().len(), 6);
}

#[tokio::test]
async fn a_prefix_replays_offline_and_only_the_suffix_uses_the_current_role() {
    let journal = Journal::open(Path::new(":memory:")).await.unwrap();
    let parent = journal.start(launch());
    let setup = parent
        .setup(SharedBroker::new(PRO, FLASH), Arc::new(FixedTimer))
        .max_tool_calls_in_flight(NonZeroUsize::MIN);
    let report = roles(setup).run().await.unwrap();
    assert_eq!(report.result.unwrap(), format!("{PRO}:{FLASH}"));
    let saved = journal.manifest(report.run_id).await.unwrap().unwrap();
    assert!(saved.get("models").is_none());
    assert!(saved["config"].get("selected_model").is_none());
    assert!(saved["config"].get("role_models").is_none());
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
    let setup = |session: &runvil_harness_journal::Session| {
        session
            .setup_deferred(resolver.clone(), Arc::new(FixedTimer))
            .unwrap()
    };
    let mismatched = fork().await.unwrap();
    let error = roles(setup(&mismatched).args(r#"{"changed":true}"#))
        .run()
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::RecorderFailed);
    assert!(
        error
            .message
            .contains("setup arguments differ from the launch")
    );
    assert!(mismatched.run_id().is_none());

    let full = journal
        .fork(report.run_id, ForkPoint::PauseOrEnd, None)
        .await
        .unwrap();
    let ready = full.setup(live.clone(), Arc::new(FixedTimer));
    assert_eq!(ready.selected_model, Some(id(FLASH)));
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
    for edited in [
        ROLES.replace("'draft'", "'changed'"),
        ROLES.replace("infer('draft')", "infer(models.get('strong'), 'draft')"),
    ] {
        let divergent = fork().await.unwrap();
        let error = program("roles.md", &edited, setup(&divergent))
            .run()
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::RecorderFailed);
        assert!(error.message.contains("replay diverged"), "{error}");
        assert!(!divergent.replayed().await);
    }
    assert_eq!(resolver.lookups.load(Ordering::SeqCst), 0);
    assert_eq!(live.selections.load(Ordering::SeqCst), 1);
    assert_eq!(live.catalogs.load(Ordering::SeqCst), 0);
    assert!(live.calls.lock().unwrap().is_empty());

    let refused = fork().await.unwrap();
    let refusal = Resolver::new(&live, true);
    let options = refused
        .setup_deferred(refusal.clone(), Arc::new(FixedTimer))
        .unwrap();
    let failed = roles(options).run().await.unwrap();
    assert!(failed.result.is_err());
    assert_eq!(refusal.lookups.load(Ordering::SeqCst), 1);
    assert_eq!(live.selections.load(Ordering::SeqCst), 1);
    assert_eq!(live.catalogs.load(Ordering::SeqCst), 0);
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
    let continued = roles(setup(&child).has_user(true)).run().await.unwrap();
    assert_eq!(continued.result.unwrap(), format!("{PRO}:{PRO}"));
    let copy = journal.manifest(continued.run_id).await.unwrap().unwrap();
    assert_eq!(copy["config"], saved["config"]);
    assert!(copy.get("models").is_none());
    assert_eq!(live.selections.load(Ordering::SeqCst), 2);
    assert_eq!(live.catalogs.load(Ordering::SeqCst), 1);
    assert_eq!(resolver.lookups.load(Ordering::SeqCst), 1);
    assert_eq!(*live.calls.lock().unwrap(), [id(PRO)]);

    let alternate = ModelId::new("test", "alternate").unwrap();
    let child = fork().await.unwrap();
    let selected = setup(&child).selected_model(alternate.clone());
    let default_check = ROLES.replace("models.get('fast'), ", "");
    let continued = program("roles.md", &default_check, selected)
        .run()
        .await
        .unwrap();
    assert_eq!(continued.result.unwrap(), format!("{PRO}:alternate"));

    let child = fork().await.unwrap();
    let explicit = setup(&child).role_models(BTreeMap::from([
        (ModelRole::Fast, alternate.clone()),
        (ModelRole::Strong, id("missing")),
    ]));
    let continued = roles(explicit).run().await.unwrap();
    assert_eq!(continued.result.unwrap(), format!("{PRO}:alternate"));
    assert_eq!(resolver.lookups.load(Ordering::SeqCst), 3);
    assert_eq!(live.selections.load(Ordering::SeqCst), 4);
    assert_eq!(live.catalogs.load(Ordering::SeqCst), 3);
    assert_eq!(
        *live.calls.lock().unwrap(),
        [id(PRO), alternate.clone(), alternate]
    );

    for (replace, expected) in [(false, PRO), (true, FLASH)] {
        let child = fork().await.unwrap();
        let mut options = setup(&child).role_model(ModelRole::Strong, id("missing"));
        if replace {
            options = options.role_models(BTreeMap::new());
        }
        let continued = roles(options).run().await.unwrap();
        assert_eq!(continued.result.unwrap(), format!("{PRO}:{expected}"));
    }

    let zero = journal
        .fork(report.run_id, ForkPoint::Record(0), None)
        .await
        .unwrap();
    assert!(!zero.replay_ready().unwrap());
    assert!(
        zero.setup_deferred(resolver.clone(), Arc::new(FixedTimer))
            .is_err()
    );
    let fresh_broker = SharedBroker::new(FLASH, PRO);
    let fresh = roles(zero.setup(fresh_broker.clone(), Arc::new(FixedTimer)))
        .run()
        .await
        .unwrap();
    assert_eq!(fresh.result.unwrap(), format!("{FLASH}:{PRO}"));
    assert_eq!(fresh_broker.selections.load(Ordering::SeqCst), 1);
    assert_eq!(fresh_broker.catalogs.load(Ordering::SeqCst), 1);
    assert_eq!(*fresh_broker.calls.lock().unwrap(), [id(FLASH), id(PRO)]);
}

#[tokio::test]
async fn lua_replays_recorded_catalog_and_reads_current_catalog_after_fork() {
    let journal = Journal::open(Path::new(":memory:")).await.unwrap();
    let source = "---\nname: roles\ndescription: Use the first local model\nrunvil: 0\n---\n\n\
        ## Draft\n\n```lua\n\
        var.count = #models.available()\n\
        var.draft = models.infer('draft')\n```\n\n\
        ## Check\n\n```lua\n\
        local prefix = var.draft .. ':' .. var.count\n\
        local fresh = models.available()\n\
        if #fresh == 0 then return prefix .. ':0' end\n\
        return prefix .. ':' .. #fresh .. ':' .. models.infer(fresh[1], 'check')\n```\n";
    let old = SharedBroker::new(PRO, FLASH);
    let setup = journal
        .start(launch())
        .setup(old.clone(), Arc::new(FixedTimer));
    let parent = program("roles.md", source, setup).run().await.unwrap();
    assert_eq!(parent.result.unwrap(), format!("{PRO}:3:3:{FLASH}"));
    assert_eq!(old.catalogs.load(Ordering::SeqCst), 1);
    assert_eq!(*old.calls.lock().unwrap(), [id(PRO), id(FLASH)]);

    for available in [false, true] {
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
        let broker = SharedBroker::new(FLASH, PRO);
        let mut services = Resolver::new(&broker, !available);
        let alternate = ModelId::new("test", "alternate").unwrap();
        if available {
            let info = ModelDescriptor::new(alternate.clone(), "local", None, None);
            Arc::get_mut(&mut services).unwrap().local.1 = ModelCatalog::new([info]).unwrap();
        }
        let setup = child
            .setup_deferred(services.clone(), Arc::new(FixedTimer))
            .unwrap();
        let report = program("roles.md", source, setup).run().await.unwrap();
        let count = usize::from(available);
        assert_eq!(services.lookups.load(Ordering::SeqCst), count);
        assert_eq!(broker.selections.load(Ordering::SeqCst), count);
        assert_eq!(broker.catalogs.load(Ordering::SeqCst), count);
        if available {
            assert_eq!(report.result.unwrap(), format!("{PRO}:3:1:alternate"));
            assert_eq!(*broker.calls.lock().unwrap(), [alternate]);
        } else {
            assert_eq!(report.result.unwrap(), format!("{PRO}:3:0"));
            assert!(broker.calls.lock().unwrap().is_empty());
        }
    }
}

struct ProfileBroker {
    info: ModelDescriptor,
    catalogs: AtomicUsize,
    dispatched: AtomicUsize,
}

impl ProfileBroker {
    fn new(cap: u32) -> Arc<Self> {
        Arc::new(Self {
            info: ModelDescriptor::new(
                id(PRO),
                "test",
                NonZeroU32::new(8192),
                ThinkingSupport::Switchable,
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
    fn local_catalog(&self) -> ModelCatalog {
        ModelCatalog::new([self.info.clone()]).unwrap()
    }

    fn models(&self) -> BoxFuture<'static, Result<ModelCatalog, Error>> {
        self.catalogs.fetch_add(1, Ordering::SeqCst);
        Box::pin(std::future::ready(Ok(self.local_catalog())))
    }

    fn supports_streaming(&self) -> bool {
        false
    }

    fn infer(
        &self,
        request: InferenceRequest,
        _: Option<StreamEventSink>,
    ) -> BoxFuture<'static, Result<InferenceResponse, Error>> {
        self.dispatched.fetch_add(1, Ordering::SeqCst);
        assert_eq!(
            request.options().max_tokens,
            self.info.controls.default_max_tokens
        );
        let result = request.resolve_for(&self.info).and_then(|request| {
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
        .setup(broker.clone(), Arc::new(FixedTimer));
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
    Arc::get_mut(&mut broker).unwrap().info.controls.tools = ModelControlSupport::WithoutThinking;
    let setup = journal
        .start(launch())
        .setup(broker.clone(), Arc::new(FixedTimer));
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
    let host = Echo {
        calls: Arc::new(AtomicUsize::new(0)),
        barrier: Arc::new(Barrier::new(1)),
    }
    .host("roles.md", &source);
    let prompt = host.parse("roles.md").unwrap();
    let journal = Journal::open(Path::new(":memory:")).await.unwrap();
    for (support, expected, chats) in [
        (
            ModelControlSupport::WithoutThinking,
            "conflicting_settings",
            0,
        ),
        (ModelControlSupport::Supported, "high", 1),
    ] {
        let mut broker = ProfileBroker::new(2048);
        Arc::get_mut(&mut broker).unwrap().info.controls.tools = support;
        let setup = journal
            .start(launch())
            .setup(broker.clone(), Arc::new(FixedTimer));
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
        .setup(broker.clone(), Arc::new(FixedTimer));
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
    assert_eq!(resolver.lookups.load(Ordering::SeqCst), 0);
    assert_eq!(resolver.broker.catalogs.load(Ordering::SeqCst), 0);
    assert!(resolver.broker.calls.lock().unwrap().is_empty());

    let changed = ProfileBroker::new(1024);
    let full = journal
        .fork(parent.run_id, ForkPoint::PauseOrEnd, None)
        .await
        .unwrap();
    let setup = full.setup(changed.clone(), Arc::new(FixedTimer));
    let replayed = program("roles.md", &source, setup).run().await.unwrap();
    assert_eq!(replayed.result.unwrap(), "high:512");
    assert_eq!(
        journal.stored_records(replayed.run_id).await.unwrap(),
        records
    );
    assert_eq!(changed.catalogs.load(Ordering::SeqCst), 0);
    assert_eq!(changed.dispatched.load(Ordering::SeqCst), 0);
    let child = prefix().await.unwrap();
    let setup = child.setup(changed.clone(), Arc::new(FixedTimer));
    let continued = program("roles.md", &source, setup).run().await.unwrap();
    assert_eq!(continued.result.unwrap(), "high:512");
    assert_eq!(changed.catalogs.load(Ordering::SeqCst), 1);
    assert_eq!(changed.dispatched.load(Ordering::SeqCst), 1);

    // Leave the second request unanswered. Its thinking requirement must
    // be checked against the current deployment before calling infer.
    let cut = records
        .iter()
        .rposition(|row| {
            row.record.kind == RecordKind::Answer && row.record.payload.get("Chat").is_some()
        })
        .unwrap();
    let pending = journal
        .fork(parent.run_id, ForkPoint::Record(cut), None)
        .await
        .unwrap();
    let mut incompatible = ProfileBroker::new(1024);
    Arc::get_mut(&mut incompatible).unwrap().info.thinking = Some(ThinkingSupport::Never);
    let setup = pending.setup(incompatible.clone(), Arc::new(FixedTimer));
    let failed = program("roles.md", &source, setup).run().await.unwrap();
    let failure = failed.result.unwrap_err();
    assert_eq!(failure.facts[&ErrorFact::Reason], "requirement_conflict");
    assert!(pending.replayed().await);
    assert_eq!(incompatible.catalogs.load(Ordering::SeqCst), 1);
    assert_eq!(incompatible.dispatched.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn parallel_live_rounds_share_one_lookup_of_the_current_default() {
    let journal = Journal::open(Path::new(":memory:")).await.unwrap();
    let source = "---\nname: roles\ndescription: Concurrent lookups\nrunvil: 0\n---\n\n\
        ## Draft\n\n```lua\nvar.draft = models.infer('draft')\n```\n\n\
        ## Check\n\n```lua\nlocal r = tasks.fanout('../Worker', {'a', 'b'})\nreturn r[1].text .. ':' .. r[2].text\n```\n\n\
        ## Worker\n\n```lua\nreturn models.infer(item)\n```\n";
    let setup = journal
        .start(launch())
        .setup(SharedBroker::new(PRO, FLASH), Arc::new(FixedTimer));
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
    let broker = SharedBroker::new(FLASH, PRO);
    let resolver = Resolver::new(&broker, false);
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
    assert_eq!(report.result.unwrap(), format!("{FLASH}:{FLASH}"));
    assert_eq!(resolver.lookups.load(Ordering::SeqCst), 1);
    assert_eq!(*broker.calls.lock().unwrap(), [id(FLASH), id(FLASH)]);
    assert_eq!(broker.catalogs.load(Ordering::SeqCst), 1);
    assert_eq!(broker.selections.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn interruption_before_discovery_needs_a_ready_broker_even_with_an_empty_prefix() {
    let journal = Journal::open(Path::new(":memory:")).await.unwrap();
    let first = journal.start(launch());
    assert!(first.replayed().await);
    assert!(first.run_id().is_none());
    let mut original = SharedBroker::new(PRO, FLASH);
    let paused = Arc::new(tokio::sync::Notify::new());
    Arc::get_mut(&mut original).unwrap().paused = Some(paused.clone());
    let setup = first.setup(original.clone(), Arc::new(FixedTimer));
    let task = tokio::spawn(roles(setup).run());
    timeout(Duration::from_secs(5), paused.notified())
        .await
        .unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    assert_eq!(original.catalogs.load(Ordering::SeqCst), 0);

    let resume = journal.resume(first.run_id().unwrap()).await.unwrap();
    assert!(resume.replayed().await);
    assert!(!resume.replay_ready().unwrap());
    let live = SharedBroker::new(FLASH, PRO);
    assert!(
        resume
            .setup_deferred(Resolver::new(&live, false), Arc::new(FixedTimer))
            .is_err()
    );
    let ready = resume.setup(live.clone(), Arc::new(FixedTimer));
    assert_eq!(
        roles(ready).run().await.unwrap().result.unwrap(),
        format!("{FLASH}:{PRO}")
    );
    assert_eq!(live.selections.load(Ordering::SeqCst), 1);
    assert_eq!(live.catalogs.load(Ordering::SeqCst), 1);
    assert_eq!(*live.calls.lock().unwrap(), [id(FLASH), id(PRO)]);
}

#[tokio::test]
async fn a_prepared_resume_before_record_zero_uses_current_roles_even_with_a_stop() {
    for stop in [true, false] {
        let path = super::journal_path("before-first-record");
        let journal = Journal::open(&path).await.unwrap();
        let db = rusqlite::Connection::open(&path).unwrap();
        db.execute_batch("CREATE TRIGGER interrupt BEFORE INSERT ON records BEGIN SELECT RAISE(ABORT,'interrupted'); END").unwrap();
        let first = journal.start(launch());
        let setup = first.setup(SharedBroker::new(PRO, FLASH), Arc::new(FixedTimer));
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

        db.execute_batch("DROP TRIGGER interrupt").unwrap();
        drop(db);
        let resume = journal.resume(first.run_id().unwrap()).await.unwrap();
        assert_eq!(resume.replayed_prefix_len(), 0);
        assert_eq!(resume.replaying(), stop);
        assert!(resume.replay_ready().unwrap());
        if !stop {
            assert!(resume.replayed().await);
        }
        let live = SharedBroker::new(FLASH, PRO);
        let resolver = Resolver::new(&live, false);
        let setup = resume
            .setup_deferred(resolver.clone(), Arc::new(FixedTimer))
            .unwrap();
        assert_eq!(setup.stops.len(), usize::from(stop));
        assert_eq!(resolver.lookups.load(Ordering::SeqCst), 0);
        let report = roles(setup).run().await.unwrap();
        assert!(resume.replayed().await);
        assert_eq!(report.result.unwrap(), format!("{FLASH}:{PRO}"));
        assert_eq!(live.selections.load(Ordering::SeqCst), 1);
        assert_eq!(live.catalogs.load(Ordering::SeqCst), 1);
        assert_eq!(resolver.lookups.load(Ordering::SeqCst), 1);
        assert_eq!(*live.calls.lock().unwrap(), [id(FLASH), id(PRO)]);
        drop((first, resume, journal));
        super::remove(&path);
    }
}
