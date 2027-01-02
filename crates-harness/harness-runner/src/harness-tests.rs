//! Tests for [`RunSetup`] and [`current_model`].

use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::Duration;

use runvil_context::{InferenceRequest, InferenceResponse, OfflineBroker};
use runvil_engine::vfs::Origin;
use runvil_models::resolve_model_selection;
use runvil_types::{
    BoxFuture, Error, ErrorCode, ErrorFact, ModelCatalog, ModelDescriptor, ModelId,
    StreamEventSink, ThinkingSupport, Timestamp,
};
use serde_json::json;

use super::*;
use crate::recorder::MemoryRecorder;

fn current_model(
    selected: Option<&ModelId>,
    broker: &dyn InferenceBroker,
) -> Result<Option<ModelDescriptor>, Error> {
    let selection = ModelSelection {
        selected_model: selected.cloned(),
        ..ModelSelection::default()
    };
    let catalog = broker.catalog();
    resolve_model_selection(&catalog, &selection)?;
    Ok(selected.and_then(|id| catalog.get(id)).cloned())
}

const INSTANT: Timestamp = Timestamp::from_unix_millis(1_700_000_000_000);

struct Pinned(Timestamp);

impl Timer for Pinned {
    fn sleep(&self, _duration: Duration) -> BoxFuture<'static, ()> {
        unreachable!("no test here issues a Timer effect")
    }

    fn now(&self) -> Timestamp {
        self.0
    }
}

struct ModelsBroker(ModelCatalog);
impl InferenceBroker for ModelsBroker {
    fn catalog(&self) -> ModelCatalog {
        self.0.clone()
    }

    fn supports_streaming(&self) -> bool {
        false
    }

    fn infer(
        &self,
        request: InferenceRequest,
        on_event: Option<StreamEventSink>,
    ) -> BoxFuture<'static, Result<InferenceResponse, Error>> {
        OfflineBroker.infer(request, on_event)
    }
}

#[test]
fn run_setup_preserves_shared_arcs_and_toggles_streaming() {
    let recorder = Arc::new(MemoryRecorder::new());
    let broker = Arc::new(OfflineBroker);
    let timer = Arc::new(Pinned(INSTANT));
    let concrete = RunSetup::new(recorder.clone(), broker.clone(), timer.clone());
    assert_eq!(Arc::strong_count(&recorder), 2);

    let recorder: Arc<dyn RunRecorder> = recorder;
    let broker: Arc<dyn InferenceBroker> = broker;
    let timer: Arc<dyn Timer> = timer;
    let erased = RunSetup::new(recorder.clone(), broker.clone(), timer.clone());
    for setup in [&concrete, &erased] {
        assert!(Arc::ptr_eq(&setup.recorder, &recorder));
        assert!(matches!(&setup.broker, Ok(ready) if Arc::ptr_eq(ready, &broker)));
        assert!(Arc::ptr_eq(&setup.timer, &timer));
        assert_eq!(setup.timer.now(), INSTANT);
    }

    let vfs = VfsRef::default();
    let setup = erased.vfs(vfs.clone());
    // `VfsRef` has no equality, so the check writes a file through the
    // test's handle and reads it through the setup's.
    let files = vfs.acquire(Origin::new("setup chain test")).unwrap();
    files.write("/held.md", b"here").unwrap();
    drop(files);
    let held = setup.vfs.acquire(Origin::new("setup chain test")).unwrap();
    assert_eq!(
        held.read_string("/held.md"),
        Ok("here".to_owned()),
        "the setup holds the filesystem its `vfs` method set"
    );
    assert!(setup.streaming.is_none());
    assert!(format!("{setup:?}").contains("streaming: false"));
    let setup = setup.streaming(|_round, _piece| {});
    assert!(setup.streaming.is_some());
    assert!(format!("{setup:?}").contains("streaming: true"));
}

#[test]
fn a_broker_without_a_selection_leaves_default_unbound() {
    let broker = ModelsBroker(
        ModelCatalog::new(["z", "a"].map(|name| {
            ModelDescriptor::new(ModelId::new("test", name).unwrap(), "test", None, None)
        }))
        .unwrap(),
    );
    let setup = RunSetup::new(
        Arc::new(MemoryRecorder::new()),
        Arc::new(broker),
        Arc::new(Pinned(INSTANT)),
    );
    assert!(setup.selected_model.is_none());
    assert!(setup.roles.is_empty());
    let Ok(broker) = setup.broker else {
        panic!("new receives a ready broker")
    };
    assert!(
        current_model(setup.selected_model.as_ref(), broker.as_ref())
            .unwrap()
            .is_none()
    );
}

#[test]
fn current_model_resolves_catalog_selections_and_reports_absent_ids() {
    // 1. Empty catalog with no selection -> Ok(None)
    assert!(
        current_model(None, &OfflineBroker)
            .expect("empty list is not a failure")
            .is_none()
    );

    // 3. Local model selection resolves when present
    let local_id = ModelId::new("local", "llama").expect("valid local id");
    let local_info = ModelDescriptor::new(
        local_id.clone(),
        "local model",
        NonZeroU32::new(8192).expect("non-zero"),
        ThinkingSupport::Never,
    );
    let local_catalog = ModelCatalog::new([local_info]).expect("valid catalog");
    let resolved = current_model(Some(&local_id), &ModelsBroker(local_catalog))
        .expect("lookup succeeds")
        .expect("model selected");
    assert_eq!(resolved.id(), &local_id);

    // 4. Missing selections on either endpoint report `model_absent` with full `server/name`
    let gw_info = ModelDescriptor::new(
        ModelId::new("test", "present").expect("valid id"),
        "gw model",
        NonZeroU32::new(4096).expect("non-zero"),
        ThinkingSupport::Never,
    );
    let gw_catalog = ModelCatalog::new([gw_info]).expect("valid catalog");
    let gw_broker = ModelsBroker(gw_catalog);
    for (absent_id, expected_label) in [
        (
            ModelId::new("test", "absent").expect("valid"),
            "test/absent",
        ),
        (local_id, "local/llama"),
    ] {
        let error =
            current_model(Some(&absent_id), &gw_broker).expect_err("absent selection fails");
        assert_eq!(error.code, ErrorCode::RequirementsUnmet);
        assert_eq!(
            error.message,
            format!("the selected model `{expected_label}` is absent from the fetched catalog")
        );
        assert_eq!(error.prose, ErrorCode::RequirementsUnmet.prose());
        assert_eq!(
            error.facts.get(&ErrorFact::Name),
            Some(&json!(expected_label))
        );
        assert_eq!(
            error.facts.get(&ErrorFact::Reason),
            Some(&json!("model_absent"))
        );
    }

    // A missing deployment names the role in the error message.
    let mut roles = std::collections::BTreeMap::new();
    roles.insert(
        ModelRole::new("strong").expect("valid"),
        RoleAssignment::Scalar(ModelRoleMember {
            id: ModelId::new("test", "absent-strong").expect("valid"),
            options: ModelBindingOptions::new(),
        }),
    );
    let role_selection = ModelSelection {
        selected_model: None,
        roles,
    };
    let role_err = resolve_model_selection(&gw_broker.catalog(), &role_selection)
        .expect_err("absent role model fails");
    assert_eq!(role_err.code, ErrorCode::RequirementsUnmet);
    assert_eq!(
        role_err.message,
        "the model `test/absent-strong` requested for role `strong` is absent from the fetched catalog"
    );
}

#[test]
fn setup_replaces_the_whole_assignment() {
    let role = ModelRole::new("writer").unwrap();
    let id = ModelId::new("test", "one").unwrap();
    let member = ModelRoleMember {
        id: id.clone(),
        options: ModelBindingOptions::new().with_effort("low"),
    };
    let setup = RunSetup::new(
        Arc::new(MemoryRecorder::new()),
        Arc::new(OfflineBroker),
        Arc::new(Pinned(INSTANT)),
    )
    .role_model_with_options(
        role.clone(),
        id.clone(),
        ModelBindingOptions::new().with_effort("high"),
    )
    .role_list(role.clone(), vec![member.clone()]);
    assert_eq!(
        setup.selection().roles[&role],
        RoleAssignment::List(vec![member])
    );
    let setup = setup.role_model(role.clone(), id);
    assert!(
        setup.selection().roles[&role]
            .as_scalar()
            .unwrap()
            .options
            .is_empty()
    );
    assert_eq!(
        setup.role_list(role.clone(), vec![]).selection().roles[&role],
        RoleAssignment::List(vec![])
    );
}
