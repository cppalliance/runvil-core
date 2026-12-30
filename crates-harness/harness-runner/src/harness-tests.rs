//! Tests for [`RunSetup`] and [`current_model`].

use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::Duration;

use runvil_context::{InferenceRequest, InferenceResponse, OfflineBroker};
use runvil_engine::vfs::Origin;
use runvil_types::{
    BoxFuture, Error, ErrorCode, ErrorFact, ModelCatalog, ModelDescriptor, ModelId,
    StreamEventSink, ThinkingSupport, Timestamp, phrase,
};
use serde_json::json;

use super::*;
use crate::recorder::MemoryRecorder;

async fn current_model(
    selected: Option<&ModelId>,
    broker: &dyn InferenceBroker,
) -> Result<Option<ModelDescriptor>, Error> {
    let empty = BTreeMap::new();
    let (mut map, _) = resolve_run_models(selected, &empty, broker).await?;
    Ok(map.remove(&ModelRole::Default))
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

/// Test broker that runs an async closure for `models()` and delegates `infer` to [`OfflineBroker`].
struct ModelsBroker<F>(F);

impl<F, Fut> InferenceBroker for ModelsBroker<F>
where
    F: Fn() -> Fut + Send + Sync,
    Fut: std::future::Future<Output = Result<ModelCatalog, Error>> + Send + 'static,
{
    fn models(&self) -> BoxFuture<'static, Result<ModelCatalog, Error>> {
        Box::pin((self.0)())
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
fn local_choices_preserve_siblings_and_never_substitute_for_missing_ids() {
    struct Local;
    impl LiveServices for Local {
        fn local_models(&self) -> crate::RunModels {
            let model = |name| ModelId::new("test", name).unwrap();
            let catalog = ModelCatalog::new(
                ["first", "selected"]
                    .map(|name| ModelDescriptor::new(model(name), "test", None, None)),
            )
            .unwrap();
            (
                ModelSelection {
                    selected_model: Some(model("selected")),
                    role_models: [
                        (ModelRole::Fast, model("first")),
                        (ModelRole::Strong, model("missing")),
                    ]
                    .into(),
                },
                catalog,
            )
        }
    }
    let setup = RunSetup::build(
        Arc::new(MemoryRecorder::new()),
        None,
        BrokerSource::Deferred(Arc::new(Local)),
        Arc::new(Pinned(INSTANT)),
    );
    assert!(format!("{setup:?}").contains("tool_render_override: false"));
    let local = setup.local_models().resolved_roles();
    assert_eq!(local[&ModelRole::Default].id().name(), "selected");
    assert_eq!(local[&ModelRole::Fast].id().name(), "first");
    assert!(!local.contains_key(&ModelRole::Strong));
    let setup = setup.role_model(ModelRole::Default, ModelId::new("test", "missing").unwrap());
    assert!(
        !setup
            .local_models()
            .resolved_roles()
            .contains_key(&ModelRole::Default)
    );
    let setup = setup
        .role_models(BTreeMap::new())
        .role_model(ModelRole::Default, ModelId::new("test", "first").unwrap());
    let local = setup.local_models().resolved_roles();
    assert_eq!(local[&ModelRole::Default].id().name(), "first");
    assert_eq!(local[&ModelRole::Fast].id().name(), "first");
    let setup = setup
        .role_models(BTreeMap::new())
        .selected_model(ModelId::new("test", "missing").unwrap());
    assert!(setup.local_models().resolved_roles().is_empty());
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
        assert!(matches!(&setup.broker, BrokerSource::Ready(ready) if Arc::ptr_eq(ready, &broker)));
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

#[tokio::test]
async fn a_broker_without_a_selection_still_defaults_to_its_first_listed_model() {
    let broker = ModelsBroker(|| async {
        ModelCatalog::new(["z", "a"].map(|name| {
            ModelDescriptor::new(ModelId::new("test", name).unwrap(), "test", None, None)
        }))
    });
    let setup = RunSetup::new(
        Arc::new(MemoryRecorder::new()),
        Arc::new(broker),
        Arc::new(Pinned(INSTANT)),
    );
    assert!(setup.selected_model.is_none());
    assert!(setup.role_models.is_empty());
    let BrokerSource::Ready(broker) = setup.broker else {
        panic!("new receives a ready broker")
    };
    let selected = current_model(setup.selected_model.as_ref(), broker.as_ref())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(selected.id().name(), "z");
}

#[tokio::test]
async fn current_model_resolves_catalog_selections_and_reports_absent_or_failed_lookups() {
    // 1. Empty catalog with no selection -> Ok(None)
    assert!(
        current_model(None, &OfflineBroker)
            .await
            .expect("empty list is not a failure")
            .is_none()
    );

    // 2. Failed catalog fetch preserves broker's error code and prose
    let failing = ModelsBroker(|| {
        let code = ErrorCode::Transport;
        async move { Err(Error::phrased(code)) }
    });
    let error = current_model(None, &failing)
        .await
        .expect_err("failed listing fails lookup");
    let expected_phrase = phrase(ErrorCode::Transport);
    assert_eq!(error.code, ErrorCode::Transport);
    assert_eq!(
        error.message,
        format!("the model catalog could not be fetched: {expected_phrase}")
    );
    assert_eq!(error.prose, expected_phrase);

    // 3. Local model selection resolves when present
    let local_id = ModelId::new("local", "llama").expect("valid local id");
    let local_info = ModelDescriptor::new(
        local_id.clone(),
        "local model",
        NonZeroU32::new(8192).expect("non-zero"),
        ThinkingSupport::Never,
    );
    let local_catalog = ModelCatalog::new([local_info]).expect("valid catalog");
    let resolved = current_model(
        Some(&local_id),
        &ModelsBroker(move || {
            let catalog = local_catalog.clone();
            async move { Ok(catalog) }
        }),
    )
    .await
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
    let gw_broker = ModelsBroker(move || {
        let catalog = gw_catalog.clone();
        async move { Ok(catalog) }
    });
    for (absent_id, expected_label) in [
        (
            ModelId::new("test", "absent").expect("valid"),
            "test/absent",
        ),
        (local_id, "local/llama"),
    ] {
        let error = current_model(Some(&absent_id), &gw_broker)
            .await
            .expect_err("absent selection fails");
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

    // 4b. Absent role_models binding names the role in the error message
    let mut roles = std::collections::BTreeMap::new();
    roles.insert(
        runvil_types::ModelRole::Strong,
        ModelId::new("test", "absent-strong").expect("valid"),
    );
    let role_err = super::resolve_run_models(None, &roles, &gw_broker)
        .await
        .expect_err("absent role model fails");
    assert_eq!(role_err.code, ErrorCode::RequirementsUnmet);
    assert_eq!(
        role_err.message,
        "the model `test/absent-strong` requested for role `strong` is absent from the fetched catalog"
    );

    // 5. Synchronous and in-future panics inside `models()` become `Internal` errors
    for in_future in [false, true] {
        let panicking = ModelsBroker(move || {
            assert!(in_future, "broker panicked synchronously in models()");
            async {
                panic!("broker panicked while polling models()");
            }
        });
        let error = current_model(None, &panicking)
            .await
            .expect_err("panicking broker returns Internal error");
        assert_eq!(error.code, ErrorCode::Internal, "in_future={in_future}");
        assert!(
            error
                .message
                .starts_with("the model catalog could not be fetched:"),
            "{error}"
        );
    }
}
