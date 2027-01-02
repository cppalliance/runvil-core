//! A Host shares one broker across ordinary and journaled runs.

use std::collections::BTreeMap;
use std::num::{NonZeroU32, NonZeroUsize};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use std::time::Duration;

use runvil_context::{InferenceBroker, InferenceRequest, InferenceResponse};
use runvil_harness::harness::{MemoryRecorder, RecordKind};
use runvil_harness::{Harness, RunSetup};
use runvil_harness_journal::{ForkPoint, Journal, Launch};
use runvil_types::{
    BoxFuture, Error, ErrorCode, ErrorFact, ModelCatalog, ModelControlSupport, ModelControls,
    ModelDescriptor, ModelId, ModelRole, ModelSelection, StreamEventSink, ThinkingSupport,
};
use serde_json::json;
use tokio::sync::Barrier;
use tokio::time::timeout;

use super::{Echo, FixedTimer, program};

#[path = "selection-lineage.rs"]
mod lineage;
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

const ROLES: &str = "---\nname: roles\ndescription: Select two models\nrunvil: 0\n\
         models:\n  fast: { fallback: default }\n---\n\n\
         ## Draft\n\n```lua\nvar.draft = models.infer('draft')\n```\n\n\
         ## Check\n\n```lua\nreturn var.draft .. ':' .. models.infer(models.get('fast'), 'check')\n```\n";

fn roles(setup: RunSetup) -> Harness {
    program("roles.md", ROLES, setup)
}

#[test]
fn harness_prompt_paths_expose_merged_role_sites() {
    use runvil_harness::prompt::{ModelDeclarationSite, ModelRequirement, ModelRequirements};
    let prompt =
        runvil_harness::Prompt::parse(&|_: &str| Ok(ROLES.to_owned()), "roles.md").unwrap();
    let requirements: &ModelRequirements = prompt.model_requirements();
    let fast: &ModelRequirement = requirements.get("fast").unwrap();
    let site: &ModelDeclarationSite = &fast.locations()[0];
    assert_eq!(site.file(), "roles.md");
}

struct SharedBroker {
    yield_first: bool,
    selection: ModelSelection,
    selections: AtomicUsize,
    catalogs: AtomicUsize,
    calls: Mutex<Vec<ModelId>>,
}

impl SharedBroker {
    fn new(selected: &str, fast: &str) -> Arc<Self> {
        Arc::new(Self {
            yield_first: false,

            selection: ModelSelection {
                selected_model: Some(id(selected)),
                roles: BTreeMap::from([(
                    ModelRole::new("fast").unwrap(),
                    runvil_types::RoleAssignment::Scalar(runvil_types::ModelRoleMember {
                        id: id(fast),
                        options: runvil_types::ModelBindingOptions::new(),
                    }),
                )]),
            },
            selections: AtomicUsize::new(0),
            catalogs: AtomicUsize::new(0),
            calls: Mutex::new(Vec::new()),
        })
    }
}

impl InferenceBroker for SharedBroker {
    fn model_selection(&self) -> ModelSelection {
        self.selections.fetch_add(1, Ordering::SeqCst);
        self.selection.clone()
    }

    fn catalog(&self) -> ModelCatalog {
        self.catalogs.fetch_add(1, Ordering::SeqCst);
        let models = [
            id(FLASH),
            id(PRO),
            ModelId::new("test", "alternate").unwrap(),
        ];
        ModelCatalog::new(models.map(|model| ModelDescriptor::new(model, "test", None, None)))
            .unwrap()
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
async fn ordinary_and_journaled_setups_share_broker_defaults() {
    let journal = Journal::open(Path::new(":memory:")).unwrap();
    let broker = SharedBroker::new(PRO, FLASH);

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

    assert_eq!(broker.catalogs.load(Ordering::SeqCst), 2);
    assert_eq!(
        *broker.calls.lock().unwrap(),
        [id(PRO), id(FLASH), id(PRO), id(FLASH)]
    );
}

#[tokio::test]
async fn a_launch_label_keeps_the_broker_selection_and_explicit_roles_take_precedence() {
    let journal = Journal::open(Path::new(":memory:")).unwrap();
    let broker = SharedBroker::new(PRO, FLASH);
    let session = journal.start(Launch {
        model: Some("alternate".into()),
        ..launch()
    });
    let setup = session.setup(broker.clone(), Arc::new(FixedTimer));
    assert_eq!(setup.selected_model, Some(id(PRO)));
    let report = roles(setup).run().await.unwrap();
    assert_eq!(report.result.unwrap(), format!("{PRO}:{FLASH}"));
    let saved = journal.run_info(report.run_id).unwrap();
    assert_eq!(saved.launch.model.as_deref(), Some("alternate"));

    let ordinary = || {
        RunSetup::new(
            Arc::new(MemoryRecorder::new()),
            broker.clone(),
            Arc::new(FixedTimer),
        )
    };
    let swapped = ordinary().role_models(BTreeMap::from([
        (ModelRole::default_role(), id(FLASH)),
        (ModelRole::new("fast").unwrap(), id(PRO)),
    ]));
    let report = roles(swapped).run().await.unwrap();
    assert_eq!(report.result.unwrap(), format!("{FLASH}:{PRO}"));
    let report = roles(ordinary().selected_model(id(FLASH)))
        .run()
        .await
        .unwrap();
    assert_eq!(report.result.unwrap(), format!("{FLASH}:{FLASH}"));
    let edited = ordinary().role_model(ModelRole::new("strong").unwrap(), id(PRO));
    assert_eq!(
        roles(edited).run().await.unwrap().result.unwrap(),
        format!("{PRO}:{FLASH}")
    );
    let cleared = ordinary()
        .role_model(ModelRole::new("fast").unwrap(), id(FLASH))
        .role_models(BTreeMap::new());
    assert_eq!(
        roles(cleared).run().await.unwrap().result.unwrap(),
        format!("{PRO}:{PRO}")
    );
}

#[tokio::test]
async fn fresh_defaults_prefer_the_role_then_selection_and_leave_unset_unbound() {
    let journal = Journal::open(Path::new(":memory:")).unwrap();
    let mut broker = SharedBroker::new(PRO, FLASH);
    Arc::get_mut(&mut broker).unwrap().selection.selected_model = None;
    let alternate = ModelId::new("test", "alternate").unwrap();
    for (explicit, selected, expected) in [
        (Some(alternate.clone()), Some(id(PRO)), Some(alternate)),
        (None, Some(id(PRO)), Some(id(PRO))),
        (None, None, None),
    ] {
        let mut setup = journal
            .start(launch())
            .setup(broker.clone(), Arc::new(FixedTimer));
        setup.selected_model = selected;
        if let Some(default) = explicit {
            setup = setup.role_model(ModelRole::default_role(), default);
        }
        let report = roles(setup).run().await.unwrap();
        let fork = journal
            .fork(report.run_id, ForkPoint::PauseOrEnd, None)
            .unwrap();
        let replay_setup = fork.setup_offline(Error::unavailable(), Arc::new(FixedTimer));
        if let Some(expected_id) = expected {
            let text = format!("{}:{FLASH}", expected_id.name());
            assert_eq!(report.result.unwrap(), text);
            assert_eq!(
                roles(replay_setup).run().await.unwrap().result.unwrap(),
                text
            );
        } else {
            assert_eq!(report.result.unwrap_err().code, ErrorCode::ModelRequired);
            assert_eq!(
                roles(replay_setup)
                    .run()
                    .await
                    .unwrap()
                    .result
                    .unwrap_err()
                    .code,
                ErrorCode::ModelRequired
            );
        }
    }

    assert_eq!(broker.catalogs.load(Ordering::SeqCst), 3);
    assert_eq!(broker.calls.lock().unwrap().len(), 4);
}

#[tokio::test]
async fn a_prefix_replays_offline_and_only_the_suffix_uses_the_current_role() {
    let journal = Journal::open(Path::new(":memory:")).unwrap();
    let parent = journal.start(launch());
    let setup = parent
        .setup(SharedBroker::new(PRO, FLASH), Arc::new(FixedTimer))
        .max_tool_calls_in_flight(NonZeroUsize::MIN);
    let report = roles(setup).run().await.unwrap();
    assert_eq!(report.result.unwrap(), format!("{PRO}:{FLASH}"));
    let saved = journal.manifest(report.run_id).unwrap().unwrap();
    assert!(saved["models"].is_i64());
    assert!(saved["config"].get("selected_model").is_none());
    assert!(saved["config"].get("role_models").is_none());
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
    let setup = |session: &runvil_harness_journal::Session| {
        session.setup(live.clone(), Arc::new(FixedTimer))
    };
    let mismatched = fork().unwrap();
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
        .unwrap();
    let ready = full.setup(live.clone(), Arc::new(FixedTimer));
    assert_eq!(ready.selected_model, Some(id(FLASH)));
    assert_eq!(
        roles(ready).run().await.unwrap().result.unwrap(),
        format!("{PRO}:{FLASH}")
    );
    let full = journal
        .fork(report.run_id, ForkPoint::PauseOrEnd, None)
        .unwrap();
    assert_eq!(
        roles(setup(&full)).run().await.unwrap().result.unwrap(),
        format!("{PRO}:{FLASH}")
    );
    for edited in [
        ROLES.replace("'draft'", "'changed'"),
        ROLES
            .replace(
                "  fast: { fallback: default }\n",
                "  fast: { fallback: default }\n  strong: { fallback: default }\n",
            )
            .replace("infer('draft')", "infer(models.get('strong'), 'draft')"),
    ] {
        let divergent = fork().unwrap();
        let error = program("roles.md", &edited, setup(&divergent))
            .run()
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::RecorderFailed);
        assert!(error.message.contains("replay diverged"), "{error}");
        let child = journal.run_info(divergent.run_id().unwrap()).unwrap();
        assert_eq!((child.record_count, child.replayed_records), (0, 0));
    }

    assert_eq!(live.catalogs.load(Ordering::SeqCst), 4);
    assert!(live.calls.lock().unwrap().is_empty());

    let refused = fork().unwrap();
    let options = refused.setup_offline(Error::unavailable(), Arc::new(FixedTimer));
    let failed = roles(options).run().await.unwrap();
    let failure = failed.result.unwrap_err();
    assert_eq!(failure.code, ErrorCode::Unavailable);
    let info = journal.run_info(failed.run_id).unwrap();
    assert_eq!(info.status, runvil_harness_journal::RunStatus::Failed);
    assert_eq!(info.result, Some(failure.located_message()));

    assert_eq!(live.catalogs.load(Ordering::SeqCst), 4);
    assert!(live.calls.lock().unwrap().is_empty());
    // The inherited round stays intact. Setup fails before a live attempt,
    // so the child closes the new request with a drop, not a provider error.
    let rows = journal.stored_records(failed.run_id).unwrap();
    let live_rows = &rows[refused.replayed_prefix_len()..];
    let [before @ .., terminal, answer] = live_rows else {
        panic!("missing live request")
    };
    assert_eq!(terminal.record.payload["kind"], "run_failed");
    let request = before
        .iter()
        .find(|r| {
            r.record.kind == RecordKind::Effect && r.record.effect_id == answer.record.effect_id
        })
        .expect("the refused request precedes teardown");
    assert!(request.record.payload.get("Chat").is_some());
    assert_eq!(answer.record.kind, RecordKind::Answer);
    assert_eq!(answer.record.payload, "Dropped");
    assert_eq!(
        journal
            .usage_report(failed.run_id, None, None)
            .unwrap()
            .live_calls,
        0
    );

    let child = fork().unwrap();
    let continued = roles(setup(&child).has_user(true)).run().await.unwrap();
    assert_eq!(continued.result.unwrap(), format!("{PRO}:{PRO}"));
    let copy = journal.manifest(continued.run_id).unwrap().unwrap();
    assert_eq!(copy["config"], saved["config"]);
    assert!(copy["models"].is_i64());

    assert_eq!(live.catalogs.load(Ordering::SeqCst), 5);
    assert_eq!(*live.calls.lock().unwrap(), [id(PRO)]);

    let alternate = ModelId::new("test", "alternate").unwrap();
    let child = fork().unwrap();
    let selected = setup(&child).selected_model(alternate.clone());
    let default_check = ROLES.replace("models.get('fast'), ", "");
    let continued = program("roles.md", &default_check, selected)
        .run()
        .await
        .unwrap();
    assert_eq!(continued.result.unwrap(), format!("{PRO}:alternate"));

    let child = fork().unwrap();
    let explicit = setup(&child).role_models(BTreeMap::from([
        (ModelRole::new("fast").unwrap(), alternate.clone()),
        (ModelRole::new("strong").unwrap(), id(PRO)),
    ]));
    let continued = roles(explicit).run().await.unwrap();
    assert_eq!(continued.result.unwrap(), format!("{PRO}:alternate"));

    assert_eq!(live.catalogs.load(Ordering::SeqCst), 7);
    assert_eq!(
        *live.calls.lock().unwrap(),
        [id(PRO), alternate.clone(), alternate]
    );

    for (replace, expected) in [(false, PRO), (true, FLASH)] {
        let child = fork().unwrap();
        let mut options = setup(&child).role_model(ModelRole::new("strong").unwrap(), id(PRO));
        if replace {
            options = options.role_models(BTreeMap::new());
        }
        let continued = roles(options).run().await.unwrap();
        assert_eq!(continued.result.unwrap(), format!("{PRO}:{expected}"));
    }

    let zero = journal
        .fork(report.run_id, ForkPoint::Record(0), None)
        .unwrap();
    assert!(!zero.replay_ready().unwrap());

    let fresh_broker = SharedBroker::new(FLASH, PRO);
    let fresh = roles(zero.setup(fresh_broker.clone(), Arc::new(FixedTimer)))
        .run()
        .await
        .unwrap();
    assert_eq!(fresh.result.unwrap(), format!("{FLASH}:{PRO}"));

    assert_eq!(fresh_broker.catalogs.load(Ordering::SeqCst), 1);
    assert_eq!(*fresh_broker.calls.lock().unwrap(), [id(FLASH), id(PRO)]);
}

#[tokio::test]
async fn lua_replays_recorded_catalog_and_reads_current_catalog_after_fork() {
    let journal = Journal::open(Path::new(":memory:")).unwrap();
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
            .unwrap();
        let broker = SharedBroker::new(FLASH, PRO);
        let setup = if available {
            child.setup(broker.clone(), Arc::new(FixedTimer))
        } else {
            child.setup_offline(Error::unavailable(), Arc::new(FixedTimer))
        };
        let report = program("roles.md", source, setup).run().await.unwrap();
        let count = usize::from(available);

        assert_eq!(broker.catalogs.load(Ordering::SeqCst), count);
        if available {
            assert_eq!(report.result.unwrap(), format!("{PRO}:3:3:{FLASH}"));
            assert_eq!(*broker.calls.lock().unwrap(), [id(FLASH)]);
        } else {
            assert_eq!(report.result.unwrap_err().code, ErrorCode::Unavailable);
            assert!(broker.calls.lock().unwrap().is_empty());
        }
    }
}

struct ProfileBroker {
    info: ModelDescriptor,
    catalogs: AtomicUsize,
    dispatched: AtomicUsize,
    options: Mutex<Vec<serde_json::Value>>,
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
            options: Mutex::default(),
        })
    }
}

impl InferenceBroker for ProfileBroker {
    fn model_selection(&self) -> ModelSelection {
        ModelSelection {
            selected_model: Some(self.info.id().clone()),
            ..Default::default()
        }
    }

    fn catalog(&self) -> ModelCatalog {
        self.catalogs.fetch_add(1, Ordering::SeqCst);
        ModelCatalog::new([self.info.clone()]).unwrap()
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
        self.options.lock().unwrap().push(json!(request.options()));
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
    let journal = Journal::open(Path::new(":memory:")).unwrap();
    let broker = ProfileBroker::new(2048);
    let setup = journal
        .start(launch())
        .setup(broker.clone(), Arc::new(FixedTimer));
    let report = program("roles.md", &source, setup).run().await.unwrap();
    assert_eq!(report.result.unwrap(), "requirement_conflict:high");
    assert_eq!(broker.dispatched.load(Ordering::SeqCst), 0);
    let records = journal.stored_records(report.run_id).unwrap();
    assert!(records.iter().all(|row| {
        row.record.kind != RecordKind::Effect || row.record.payload.get("Models").is_some()
    }));
}

#[tokio::test]
async fn authored_tool_exchanges_are_rejected_before_recording_chat() {
    let source = REVIEW_HEADER.to_owned()
        + "context:user('read')
           local ok = pcall(function() context:assistant('', { { id = 'c1', name = 'read', arguments = { path = 'a' } } }) end)
           assert(not ok and context.tool == nil)
           return 'rejected'\n```\n";
    let journal = Journal::open(Path::new(":memory:")).unwrap();
    let broker = ProfileBroker::new(2048);
    let setup = journal
        .start(launch())
        .setup(broker.clone(), Arc::new(FixedTimer));
    let report = program("roles.md", &source, setup).run().await.unwrap();
    assert_eq!(report.result.unwrap(), "rejected");
    assert_eq!(broker.dispatched.load(Ordering::SeqCst), 0);
    let records = journal.stored_records(report.run_id).unwrap();
    assert!(
        records
            .iter()
            .all(|row| row.record.kind != RecordKind::Effect)
    );
}

#[tokio::test]
async fn rendered_tools_preserve_the_binding_and_only_valid_rounds_reach_chat() {
    let source = REVIEW_HEADER
        .replace("models:", "uses: [acme/echo]\nmodels:")
        .replace("thinking: true", "thinking: true\n    requires: [no-tools]")
        + "local review = models.get('default', { effort = 'highest' })
           tools.offer('echo/say')
           context:user('review')
           local ok, result = pcall(models.loop, review)
           if not ok then return result.reason end
           return result\n```\n";
    let host = Echo {
        calls: Arc::new(AtomicUsize::new(0)),
        barrier: Arc::new(Barrier::new(1)),
    }
    .host("roles.md", &source);
    let prompt = host.parse("roles.md").unwrap();
    let journal = Journal::open(Path::new(":memory:")).unwrap();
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
        let records = journal.stored_records(report.run_id).unwrap();
        let details: Vec<_> = records
            .iter()
            .filter(|row| {
                row.record.kind == RecordKind::Effect && row.record.payload.get("Models").is_none()
            })
            .map(|row| row.answer.as_ref().unwrap())
            .collect();
        assert_eq!(details.len(), 2 * chats);
        let effective: Vec<_> = records
            .iter()
            .filter_map(|row| {
                row.answer
                    .as_ref()?
                    .pointer("/attribution/effective")
                    .cloned()
            })
            .collect();
        assert_eq!(effective, *broker.options.lock().unwrap());
        if chats == 0 {
            continue;
        }
        let render = &details[0]["Render"]["binding"];
        assert_eq!(render["required_thinking"], true);
        assert_eq!(render["requested_options"], json!({"effort": "highest"}));
        assert_eq!(render["options"]["effort"], "high");
        assert_eq!(render["options"]["max_tokens"], 2048);
        assert_eq!(render, &details[1]["Chat"]["binding"]);
    }
}

#[tokio::test]
async fn replay_checks_the_request_even_when_a_literal_would_select_the_same_level() {
    let source = REVIEW_HEADER.to_owned() + REVIEW;
    let journal = Journal::open(Path::new(":memory:")).unwrap();
    let broker = ProfileBroker::new(2048);
    let setup = journal
        .start(launch())
        .setup(broker.clone(), Arc::new(FixedTimer));
    let parent = program("roles.md", &source, setup).run().await.unwrap();
    assert_eq!(parent.result.unwrap(), "high:512");
    assert_eq!(broker.dispatched.load(Ordering::SeqCst), 2);
    let records = journal.stored_records(parent.run_id).unwrap();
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

    for edited in [
        source.replace("'highest'", "'high'"),
        source.replace("models:\n  default:\n    thinking: true\n", ""),
    ] {
        let child = prefix().unwrap();
        let setup = child.setup_offline(Error::unavailable(), Arc::new(FixedTimer));
        let error = program("roles.md", &edited, setup).run().await.unwrap_err();
        assert_eq!(error.code, ErrorCode::RecorderFailed);
        assert!(error.message.contains("replay diverged"), "{error}");
    }

    let changed = ProfileBroker::new(1024);
    let full = journal
        .fork(parent.run_id, ForkPoint::PauseOrEnd, None)
        .unwrap();
    let setup = full.setup(changed.clone(), Arc::new(FixedTimer));
    let replayed = program("roles.md", &source, setup).run().await.unwrap();
    assert_eq!(replayed.result.unwrap(), "high:512");
    assert_eq!(journal.stored_records(replayed.run_id).unwrap(), records);
    assert_eq!(changed.catalogs.load(Ordering::SeqCst), 1);
    assert_eq!(changed.dispatched.load(Ordering::SeqCst), 0);
    let child = prefix().unwrap();
    let setup = child.setup(changed.clone(), Arc::new(FixedTimer));
    let continued = program("roles.md", &source, setup).run().await.unwrap();
    assert_eq!(continued.result.unwrap(), "high:512");
    assert_eq!(changed.catalogs.load(Ordering::SeqCst), 2);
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
        .unwrap();
    let mut incompatible = ProfileBroker::new(1024);
    Arc::get_mut(&mut incompatible).unwrap().info.thinking = Some(ThinkingSupport::Never);
    let setup = pending.setup(incompatible.clone(), Arc::new(FixedTimer));
    let failed = program("roles.md", &source, setup).run().await.unwrap();
    let failure = failed.result.unwrap_err();
    assert_eq!(failure.facts[&ErrorFact::Reason], "requirement_conflict");
    assert_eq!(
        journal.run_info(failed.run_id).unwrap().replayed_records,
        u64::try_from(cut).unwrap()
    );
    assert_eq!(incompatible.catalogs.load(Ordering::SeqCst), 1);
    assert_eq!(incompatible.dispatched.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn parallel_live_rounds_share_one_lookup_of_the_current_default() {
    let journal = Journal::open(Path::new(":memory:")).unwrap();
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
        .unwrap();
    let broker = SharedBroker::new(FLASH, PRO);
    let setup = child.setup(broker.clone(), Arc::new(FixedTimer));
    let report = timeout(
        Duration::from_secs(5),
        program("roles.md", source, setup).run(),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(report.result.unwrap(), format!("{FLASH}:{FLASH}"));
    assert_eq!(*broker.calls.lock().unwrap(), [id(FLASH), id(FLASH)]);
    assert_eq!(broker.catalogs.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_fork_at_record_zero_excludes_the_stop_and_uses_current_roles() {
    for stop in [true, false] {
        let capture = crate::common::Capture::new();
        let first = capture.journal().start(launch());
        let setup = first.setup(SharedBroker::new(PRO, FLASH), Arc::new(FixedTimer));
        let harness = roles(setup);
        if stop {
            harness.control().stop_round();
        }
        let parent = harness.run().await.unwrap().run_id;
        let recording = capture.recording();
        assert_eq!(
            recording
                .batches
                .iter()
                .map(|b| b.notes.len())
                .sum::<usize>(),
            usize::from(stop)
        );
        let journal = recording.interrupted(0);
        let fork = journal.fork(parent, ForkPoint::PauseOrEnd, None).unwrap();
        assert_eq!(fork.replayed_prefix_len(), 0);
        assert!(!fork.replay_ready().unwrap());
        let live = SharedBroker::new(FLASH, PRO);
        let setup = fork.setup(live.clone(), Arc::new(FixedTimer));
        assert!(setup.controls.is_empty());
        let report = roles(setup).run().await.unwrap();
        assert_ne!(report.run_id, parent);
        assert_eq!(journal.unfinished().unwrap().unwrap().0, parent);
        assert_eq!(journal.run_info(parent).unwrap().record_count, 0);
        assert_eq!(report.result.unwrap(), format!("{FLASH}:{PRO}"));

        assert_eq!(live.catalogs.load(Ordering::SeqCst), 1);
        assert_eq!(*live.calls.lock().unwrap(), [id(FLASH), id(PRO)]);
    }
}

#[tokio::test]
async fn scalar_role_options_replay_across_same_model_fork_and_reject_invalid_replacements() {
    let source = "---\nname: roles\ndescription: Three-layer fork options\nrunvil: 0\n\
        models:\n  writer: {}\n---\n\n\
        ## Draft\n\n```lua\n\
        local w = models.get('writer')\n\
        var.draft = w.effort .. ':' .. models.infer(w, 'draft')\n```\n\n\
        ## Revise\n\n```lua\n\
        var.revise = models.infer(models.get('writer'), 'revise')\n```\n\n\
        ## Summary\n\n```lua\n\
        local w = models.get('writer')\n\
        return var.draft .. '|' .. var.revise .. '|' .. w.effort .. ':' .. models.infer(w, 'summary')\n```\n";
    let journal = Journal::open(Path::new(":memory:")).unwrap();
    let writer = ModelRole::new("writer").unwrap();
    let broker = ProfileBroker::new(2048);
    let model_id = broker.info.id().clone();

    // 1. Pause after `Draft`, then continue on a fork swapping ONLY `role_options` on the
    //    SAME `ModelId` (`low` -> `high`):
    //    - `Draft` replays `low:low` from the journal,
    //    - `Revise`'s unanswered transition round rebinds at `handoff` to `high`,
    //    - `Summary`'s fresh `models.get('writer')` observes `w.effort == "high"` via `set_models`
    //      and dispatches at `high`.
    let paused_session = journal.start(launch());
    paused_session.set_stop_condition(runvil_harness_journal::StopCondition::AfterSection {
        section: "Draft".into(),
        task_id: None,
    });
    let paused_setup = paused_session
        .setup(broker.clone(), Arc::new(FixedTimer))
        .role_model_with_options(
            writer.clone(),
            model_id.clone(),
            runvil_types::ModelBindingOptions::new().with_effort("low"),
        );
    let paused_parent = program("roles.md", source, paused_setup)
        .run()
        .await
        .unwrap();
    assert_eq!(broker.dispatched.load(Ordering::SeqCst), 1);

    let swapped_broker = ProfileBroker::new(2048);
    let child_from_pause = journal
        .fork(paused_parent.run_id, ForkPoint::PauseOrEnd, None)
        .unwrap();
    let swapped_setup = child_from_pause
        .setup(swapped_broker.clone(), Arc::new(FixedTimer))
        .role_model_with_options(
            writer.clone(),
            model_id.clone(),
            runvil_types::ModelBindingOptions::new().with_effort("high"),
        );
    let swapped = program("roles.md", source, swapped_setup)
        .run()
        .await
        .unwrap();
    assert_eq!(swapped.result.unwrap(), "low:low|high|high:high");
    assert_eq!(swapped_broker.dispatched.load(Ordering::SeqCst), 2);

    // Replaying that forked child offline preserves the recorded `role_options` switch!
    let replay_child = journal
        .fork(swapped.run_id, ForkPoint::PauseOrEnd, None)
        .unwrap();
    let offline_setup = replay_child.setup_offline(Error::unavailable(), Arc::new(FixedTimer));
    let replayed = program("roles.md", source, offline_setup)
        .run()
        .await
        .unwrap();
    assert_eq!(replayed.result.unwrap(), "low:low|high|high:high");

    // 2. Inspect recorded `binding_options` on a fresh completed run, then fork right before
    //    the final `Chat` answer with unsupported `xhigh` `role_options` and verify failure
    //    occurs before live `broker.infer`.
    let full_broker = ProfileBroker::new(2048);
    let full_setup = journal
        .start(launch())
        .setup(full_broker.clone(), Arc::new(FixedTimer))
        .role_model_with_options(
            writer.clone(),
            model_id.clone(),
            runvil_types::ModelBindingOptions::new().with_effort("low"),
        );
    let parent = program("roles.md", source, full_setup).run().await.unwrap();
    assert_eq!(parent.result.unwrap(), "low:low|low|low:low");
    assert_eq!(full_broker.dispatched.load(Ordering::SeqCst), 3);

    let records = journal.stored_records(parent.run_id).unwrap();
    let chat_bindings: Vec<_> = records
        .iter()
        .filter_map(|row| row.answer.as_ref()?.pointer("/Chat/binding"))
        .collect();
    assert_eq!(chat_bindings.len(), 3);
    assert_eq!(
        chat_bindings[0]["binding_options"],
        json!({"effort": "low"})
    );
    assert_eq!(chat_bindings[0]["requested_options"], json!({}));
    assert_eq!(chat_bindings[0]["options"]["effort"], "low");

    let cut = records
        .iter()
        .rposition(|row| {
            row.record.kind == RecordKind::Answer && row.record.payload.get("Chat").is_some()
        })
        .unwrap();

    let pending_bad_broker = ProfileBroker::new(2048);
    let pending_bad = journal
        .fork(parent.run_id, ForkPoint::Record(cut), None)
        .unwrap();
    let pending_bad_setup = pending_bad
        .setup(pending_bad_broker.clone(), Arc::new(FixedTimer))
        .role_model_with_options(
            writer,
            model_id,
            runvil_types::ModelBindingOptions::new().with_effort("xhigh"),
        );
    let pending_bad_report = program("roles.md", source, pending_bad_setup)
        .run()
        .await
        .unwrap();
    let err = pending_bad_report.result.unwrap_err();
    assert_eq!(err.facts[&ErrorFact::Reason], "unsupported_setting");
    assert_eq!(pending_bad_broker.dispatched.load(Ordering::SeqCst), 0);
}
