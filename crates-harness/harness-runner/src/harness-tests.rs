//! Tests for [`RunSetup`], [`IntoShared`], and [`current_model`].

use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::Duration;

use runvil_engine::effect::Round;
use runvil_engine::model::{
    Completion, CompletionOptions, Message, ModelBinding, ModelCatalog, ModelId, ModelInfo,
    ThinkingMode, phrase,
};
use runvil_engine::{BoxFuture, Error, ErrorCode, ErrorFact, Timestamp, ToolInfo};
use serde_json::json;

use super::*;
use crate::performers::{OfflineBroker, PieceSink};
use crate::recorder::MemoryRecorder;

async fn current_model(
    selected: Option<&ModelId>,
    broker: &dyn InferenceBroker,
) -> Result<Option<ModelInfo>, Error> {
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

/// Test broker that runs an async closure for `models()` and delegates `chat` to [`OfflineBroker`].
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

    fn chat(
        &self,
        binding: ModelBinding,
        messages: Vec<Message>,
        tools: Vec<Arc<ToolInfo>>,
        options: CompletionOptions,
        round: Round,
        on_piece: Option<PieceSink>,
    ) -> BoxFuture<'static, Result<Box<Completion>, Error>> {
        OfflineBroker.chat(binding, messages, tools, options, round, on_piece)
    }
}

#[test]
fn run_setup_preserves_shared_arcs_and_toggles_streaming() {
    let itself = RunSetup::new(MemoryRecorder::new(), OfflineBroker, Pinned(INSTANT));
    let inside_an_arc = RunSetup::new(
        Arc::new(MemoryRecorder::new()),
        Arc::new(OfflineBroker),
        Arc::new(Pinned(INSTANT)),
    );
    let recorder: Arc<dyn RunRecorder> = Arc::new(MemoryRecorder::new());
    let broker: Arc<dyn InferenceBroker> = Arc::new(OfflineBroker);
    let timer: Arc<dyn Timer> = Arc::new(Pinned(INSTANT));
    let erased = RunSetup::new(recorder, broker, timer);

    for (form, setup) in [
        ("itself", itself),
        ("inside an `Arc`", inside_an_arc),
        ("as an `Arc<dyn Timer>`", erased),
    ] {
        assert_eq!(setup.timer.now(), INSTANT, "{form}");
    }

    let recorder = Arc::new(MemoryRecorder::new());
    let setup = RunSetup::new(Arc::clone(&recorder), OfflineBroker, Pinned(INSTANT));
    assert_eq!(Arc::strong_count(&recorder), 2);
    assert!(std::ptr::addr_eq(
        Arc::as_ptr(&setup.recorder),
        Arc::as_ptr(&recorder)
    ));
    let erased: Arc<dyn RunRecorder> = recorder;
    let setup = RunSetup::new(Arc::clone(&erased), OfflineBroker, Pinned(INSTANT));
    assert!(Arc::ptr_eq(&setup.recorder, &erased));

    assert!(setup.streaming.is_none());
    assert!(format!("{setup:?}").contains("streaming: false"));
    let setup = setup.streaming(|_round, _piece| {});
    assert!(setup.streaming.is_some());
    assert!(format!("{setup:?}").contains("streaming: true"));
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

    // 3. Non-gateway model selection resolves when present
    let local_id = ModelId::new("local", "llama").expect("valid non-gateway id");
    let local_info = ModelInfo::new(
        local_id.clone(),
        "local model",
        NonZeroU32::new(8192).expect("non-zero"),
        ThinkingMode::Never,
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

    // 4. Absent gateway and non-gateway selections report `model_absent` with full `server/name`
    let gw_info = ModelInfo::new(
        ModelId::gateway("present").expect("valid id"),
        "gw model",
        NonZeroU32::new(4096).expect("non-zero"),
        ThinkingMode::Never,
    );
    let gw_catalog = ModelCatalog::new([gw_info]).expect("valid catalog");
    let gw_broker = ModelsBroker(move || {
        let catalog = gw_catalog.clone();
        async move { Ok(catalog) }
    });
    for (absent_id, expected_label) in [
        (ModelId::gateway("absent").expect("valid"), "gateway/absent"),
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
        ModelId::gateway("absent-strong").expect("valid"),
    );
    let role_err = super::resolve_run_models(None, &roles, &gw_broker)
        .await
        .expect_err("absent role model fails");
    assert_eq!(role_err.code, ErrorCode::RequirementsUnmet);
    assert_eq!(
        role_err.message,
        "the model `gateway/absent-strong` requested for role `strong` is absent from the fetched catalog"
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
