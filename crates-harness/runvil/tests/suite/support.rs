//! What every suite Host hands a Harness: a Host that finds the one
//! prompt a test runs, with the built-in Packs alone or with the Packs of
//! a test's Rust Plugin beside them, plus the unified [`SuiteBroker`] used
//! across broker and host integration tests.

use std::num::NonZeroU32;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Poll, Waker};

use runvil::effect::Round;
use runvil::harness::{Delta, FindTextPrompt, InferenceBroker, PieceSink};
use runvil::model::{
    Completion, CompletionOptions, CompletionResult, Message, ModelBinding, ModelCatalog, ModelId,
    ModelInfo, ThinkingMode,
};
use runvil::plugin::PackRegistry;
use runvil::{BoxFuture, Error, Harness, Host, RunSetup, ToolInfo};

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
    let Ok(catalog) = ModelCatalog::new([ModelInfo::new(
        id,
        "suite model",
        window,
        ThinkingMode::Never,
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
/// and hanging/stuck rounds while recording dispatched [`Round`]s.
pub(crate) struct SuiteBroker {
    catalog: ModelCatalog,
    pub(crate) rounds: Mutex<Vec<Round>>,
    mode: BrokerMode,
}

impl SuiteBroker {
    pub(crate) fn echo(id: ModelId, model_label: &'static str) -> Arc<Self> {
        Arc::new(Self {
            catalog: catalog_of(id),
            rounds: Mutex::new(Vec::new()),
            mode: BrokerMode::Echo(model_label),
        })
    }

    pub(crate) fn streaming(id: ModelId, model_label: &'static str) -> Arc<Self> {
        Arc::new(Self {
            catalog: catalog_of(id),
            rounds: Mutex::new(Vec::new()),
            mode: BrokerMode::Stream(model_label),
        })
    }

    pub(crate) fn stuck(id: ModelId) -> (Arc<Self>, Arc<Started>) {
        let started = Arc::new(Started(Mutex::new((false, None))));
        let broker = Arc::new(Self {
            catalog: catalog_of(id),
            rounds: Mutex::new(Vec::new()),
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

    fn chat(
        &self,
        _binding: ModelBinding,
        messages: Vec<Message>,
        _tools: Vec<Arc<ToolInfo>>,
        _options: CompletionOptions,
        round: Round,
        on_piece: Option<PieceSink>,
    ) -> BoxFuture<'static, Result<Box<Completion>, Error>> {
        self.rounds
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(round);
        let asked = messages
            .last()
            .map(|message| message.content().to_owned())
            .unwrap_or_default();
        match &self.mode {
            BrokerMode::Echo(model) => {
                let model = *model;
                Box::pin(async move {
                    Completion::from_result(CompletionResult::Text(format!("re: {asked}")), model)
                        .map(Box::new)
                })
            }
            BrokerMode::Stream(model) => {
                let model = *model;
                Box::pin(async move {
                    let mut reply = String::new();
                    for piece in ["You said: ".to_owned(), asked] {
                        reply.push_str(&piece);
                        if let Some(on_piece) = &on_piece {
                            on_piece(Delta::Text(piece));
                        }
                    }
                    Completion::from_result(CompletionResult::Text(reply), model).map(Box::new)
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
