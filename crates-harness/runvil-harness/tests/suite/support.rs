//! What every suite Host hands a Harness: a Host that finds the one
//! prompt a test runs, with the built-in Packs alone or with the Packs of
//! a test's Rust Plugin beside them, plus the unified [`SuiteBroker`] used
//! across broker and host integration tests.

use std::num::NonZeroU32;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Poll, Waker};

use runvil_harness::harness::FindTextPrompt;
use runvil_harness::plugin::PackRegistry;
use runvil_harness::{Harness, Host, RunSetup};
use runvil_types::{
    BoxFuture, Error, InferenceBroker, InferenceRequest, InferenceResponse, Message, ModelCatalog,
    ModelDescriptor, ModelId, StreamBlockPosition, StreamDelta, StreamEvent, StreamEventSink,
    ThinkingSupport,
};

/// The name every suite Host finds its prompt by.
const PROMPT: &str = "prompt.md";

/// A Harness running `source` with `setup` on a Host that has the
/// built-in Packs alone and finds `source` by its name.
pub(crate) fn launch(source: &str, setup: RunSetup) -> Harness {
    let host = Host::builder(FindTextPrompt::new(PROMPT, source)).build();
    harness_on(host, setup)
}

/// A Harness running `source` with `setup` on a Host whose one Rust
/// Plugin is `install` and that finds `source` by its name.
pub(crate) fn launch_with(
    install: impl FnOnce(&mut PackRegistry) -> Result<(), Error> + Send + 'static,
    source: &str,
    setup: RunSetup,
) -> Harness {
    let host = Host::builder(FindTextPrompt::new(PROMPT, source))
        .with_rust_plugin(install)
        .build();
    harness_on(host, setup)
}

fn harness_on(host: Arc<Host>, setup: RunSetup) -> Harness {
    let prompt = match host.parse(PROMPT) {
        Ok(prompt) => prompt,
        Err(error) => panic!("the suite's prompt parses: {error:?}"),
    };
    Harness::new(host, prompt, setup)
}

/// Builds a one-model [`ModelCatalog`] for `id`.
pub(crate) fn catalog_of(id: ModelId) -> ModelCatalog {
    let window = NonZeroU32::MIN.saturating_add(131_071);
    let Ok(catalog) = ModelCatalog::new([ModelDescriptor::new(
        id,
        "suite model",
        window,
        ThinkingSupport::Never,
    )]) else {
        panic!("one model is a valid catalog");
    };
    catalog
}

/// Raised once a round reaches a stuck broker, waking whoever waits.
pub(crate) struct Started(Mutex<(bool, Option<Waker>)>);

impl Started {
    pub(crate) async fn wait(&self) {
        std::future::poll_fn(|cx| {
            let mut state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            if state.0 {
                return Poll::Ready(());
            }
            state.1 = Some(cx.waker().clone());
            Poll::Pending
        })
        .await;
    }
}

enum BrokerMode {
    Echo(&'static str),
    Stream(&'static str),
    Stuck(Arc<Started>),
}

/// Unified test broker supporting non-streaming echo, two-piece streaming,
/// and stuck rounds while recording the requested model ids.
pub(crate) struct SuiteBroker {
    catalog: ModelCatalog,
    pub(crate) requested: Mutex<Vec<ModelId>>,
    mode: BrokerMode,
}

impl SuiteBroker {
    pub(crate) fn echo(id: ModelId, model_label: &'static str) -> Arc<Self> {
        Arc::new(Self {
            catalog: catalog_of(id),
            requested: Mutex::new(Vec::new()),
            mode: BrokerMode::Echo(model_label),
        })
    }

    pub(crate) fn streaming(id: ModelId, model_label: &'static str) -> Arc<Self> {
        Arc::new(Self {
            catalog: catalog_of(id),
            requested: Mutex::new(Vec::new()),
            mode: BrokerMode::Stream(model_label),
        })
    }

    pub(crate) fn stuck(id: ModelId) -> (Arc<Self>, Arc<Started>) {
        let started = Arc::new(Started(Mutex::new((false, None))));
        let broker = Arc::new(Self {
            catalog: catalog_of(id),
            requested: Mutex::new(Vec::new()),
            mode: BrokerMode::Stuck(Arc::clone(&started)),
        });
        (broker, started)
    }
}

impl InferenceBroker for SuiteBroker {
    fn models(&self) -> BoxFuture<'static, Result<ModelCatalog, Error>> {
        let catalog = self.catalog.clone();
        Box::pin(async move { Ok(catalog) })
    }

    fn supports_streaming(&self) -> bool {
        matches!(self.mode, BrokerMode::Stream(_))
    }

    fn infer(
        &self,
        request: InferenceRequest,
        on_event: Option<StreamEventSink>,
    ) -> BoxFuture<'static, Result<InferenceResponse, Error>> {
        self.requested
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(request.model().clone());
        let asked = request
            .messages()
            .last()
            .map(Message::visible_text)
            .unwrap_or_default();
        match &self.mode {
            BrokerMode::Echo(model) => {
                let model = *model;
                Box::pin(async move { InferenceResponse::text(model, format!("re: {asked}")) })
            }
            BrokerMode::Stream(model) => {
                let model = *model;
                Box::pin(async move {
                    let mut reply = String::new();
                    for piece in ["You said: ".to_owned(), asked] {
                        reply.push_str(&piece);
                        if let Some(on_event) = &on_event {
                            on_event(StreamEvent::BlockDelta {
                                at: StreamBlockPosition {
                                    message: 0,
                                    block: 0,
                                },
                                piece: StreamDelta::Text(piece),
                            });
                        }
                    }
                    InferenceResponse::text(model, reply)
                })
            }
            BrokerMode::Stuck(started) => {
                let mut state = started.0.lock().unwrap_or_else(PoisonError::into_inner);
                state.0 = true;
                if let Some(waker) = state.1.take() {
                    waker.wake();
                }
                Box::pin(std::future::pending())
            }
        }
    }
}
