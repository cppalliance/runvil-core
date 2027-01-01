//! The scripted Host the Harness suites run against: a broker that lists
//! one model, or a second one before it, plays each round from a script,
//! records round options and advertised tool names, and emits pieces to a
//! round's callback when told to, plus performers whose futures are held
//! until torn down.

use std::num::NonZeroU32;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use harness_runner::Host;
use harness_runner::performers::Timer;
use runvil_context::{InferenceBroker, InferenceRequest, InferenceResponse, SharedItem};
use runvil_engine::effect::EffectAnswer;
use runvil_plugin_sdk::{self as sdk, Pack, ToolInfo, ToolOutput};
use runvil_types::{
    BoxFuture, Error, MessageRole, ModelCatalog, ModelDescriptor, ModelId, StreamBlockPosition,
    StreamDelta, StreamEvent, StreamEventSink, ThinkingSupport, ToolCall,
};
use serde_json::{Value, json};

pub(crate) const MODEL: &str = "m";

pub(crate) type Kept<T> = Arc<Mutex<Vec<T>>>;

type ChatScript = dyn Fn(usize, &[SharedItem]) -> BoxFuture<'static, Result<InferenceResponse, Error>>
    + Send
    + Sync;

#[derive(Clone, Copy)]
pub(crate) enum Listing {
    Lists,
    ListsAfter(&'static str),

    PanicsSync,
}

/// Lists the scripted model and plays every round through its script,
/// keeping the requests in dispatch order and whether each had a callback.
pub(crate) struct ScriptedBroker {
    listing: Listing,
    listings: Arc<AtomicUsize>,
    script: Arc<ChatScript>,
    rounds: Kept<InferenceRequest>,
    handed: Kept<bool>,

    pieces: Vec<StreamDelta>,
}

impl ScriptedBroker {
    pub(crate) fn listings(&self) -> Arc<AtomicUsize> {
        self.listings.clone()
    }
    pub(crate) fn new(
        script: impl Fn(usize, &[SharedItem]) -> BoxFuture<'static, Result<InferenceResponse, Error>>
        + Send
        + Sync
        + 'static,
    ) -> Self {
        Self {
            listing: Listing::Lists,
            listings: Arc::default(),
            script: Arc::new(script),
            rounds: Kept::default(),
            handed: Kept::default(),

            pieces: Vec::new(),
        }
    }

    pub(crate) fn replying() -> Self {
        Self::new(|_round, messages| {
            let asked = messages
                .last()
                .map(|message| message.content().to_owned())
                .unwrap_or_default();
            Box::pin(async move { reply(format!("re: {asked}")) })
        })
    }

    pub(crate) fn listing(self, listing: Listing) -> Self {
        Self { listing, ..self }
    }

    pub(crate) fn emitting(self, pieces: impl IntoIterator<Item = StreamDelta>) -> Self {
        Self {
            pieces: pieces.into_iter().collect(),
            ..self
        }
    }

    pub(crate) fn rounds(&self) -> Kept<InferenceRequest> {
        Arc::clone(&self.rounds)
    }

    pub(crate) fn handed(&self) -> Kept<bool> {
        Arc::clone(&self.handed)
    }
}

impl InferenceBroker for ScriptedBroker {
    fn model_selection(&self) -> runvil_types::ModelSelection {
        let first = match self.listing {
            Listing::Lists => catalog().models().first().map(|m| m.id().clone()),
            Listing::ListsAfter(first) => catalog_after(first)
                .models()
                .first()
                .map(|m| m.id().clone()),
            Listing::PanicsSync => None,
        };
        runvil_types::ModelSelection {
            selected_model: first,
            ..Default::default()
        }
    }

    fn catalog(&self) -> ModelCatalog {
        self.listings.fetch_add(1, Ordering::SeqCst);
        match self.listing {
            Listing::Lists => catalog(),
            Listing::ListsAfter(first) => catalog_after(first),
            Listing::PanicsSync => panic!("catalog panicked"),
        }
    }

    fn supports_streaming(&self) -> bool {
        !self.pieces.is_empty()
    }

    fn infer(
        &self,
        request: InferenceRequest,
        on_event: Option<StreamEventSink>,
    ) -> BoxFuture<'static, Result<InferenceResponse, Error>> {
        let index = {
            let mut rounds = self.rounds.lock().unwrap();
            let index = rounds.len();
            rounds.push(request.clone());
            index
        };
        self.handed.lock().unwrap().push(on_event.is_some());
        let answer = (self.script)(index, request.messages());
        let emission = on_event.map(|sink| (sink, self.pieces.clone()));
        Box::pin(async move {
            if let Some((sink, pieces)) = emission {
                sink(StreamEvent::MessageStart {
                    index: 0,
                    role: MessageRole::Assistant,
                });
                for (index, piece) in pieces.into_iter().enumerate() {
                    let at = StreamBlockPosition {
                        message: 0,
                        block: u32::try_from(index).unwrap(),
                    };
                    sink(StreamEvent::BlockDelta { at, piece });
                }
                sink(StreamEvent::MessageEnd { index: 0 });
            }
            answer.await
        })
    }
}

fn listed_model(id: &str, description: &str) -> ModelDescriptor {
    ModelDescriptor::new(
        ModelId::new("test", id).expect("the model id is valid"),
        description,
        NonZeroU32::new(131_072).expect("131072 is non-zero"),
        ThinkingSupport::Never,
    )
}

pub(crate) fn scripted_model() -> ModelDescriptor {
    listed_model(MODEL, "The scripted model")
}

fn catalog() -> ModelCatalog {
    ModelCatalog::new([scripted_model()]).expect("one model is a valid catalog")
}

fn catalog_after(first: &str) -> ModelCatalog {
    ModelCatalog::new([
        listed_model(first, "The model listed first"),
        scripted_model(),
    ])
    .expect("two models of two ids are a valid catalog")
}

pub(crate) fn reply(text: impl Into<String>) -> Result<InferenceResponse, Error> {
    InferenceResponse::text(MODEL, text)
}

pub(crate) fn recorded_reply(text: &str) -> Value {
    let model = Box::new(runvil_types::ModelDescriptor::new(
        runvil_types::ModelId::new("test", MODEL).expect("valid model id"),
        "scripted",
        None,
        None,
    ));
    EffectAnswer::Chat(Ok((
        Box::new(reply(text).expect("valid scripted reply")),
        model,
    )))
    .record()
}

pub(crate) fn calls_hold_once() -> ScriptedBroker {
    ScriptedBroker::new(|index, _messages| {
        Box::pin(async move {
            if index > 0 {
                return reply("done");
            }
            let call = ToolCall::from_parts("call-1", "harness_hold", json!({}))?;
            InferenceResponse::tool_calls(MODEL, vec![call])
        })
    })
}

#[derive(Default)]
pub(crate) struct Held {
    started: AtomicUsize,
    dropped: AtomicUsize,
}

impl Held {
    pub(crate) fn started(&self) -> usize {
        self.started.load(Ordering::SeqCst)
    }

    pub(crate) fn dropped(&self) -> usize {
        self.dropped.load(Ordering::SeqCst)
    }

    fn hold<T: Send + 'static>(self: &Arc<Self>) -> BoxFuture<'static, T> {
        let held = Arc::clone(self);
        Box::pin(async move {
            held.started.fetch_add(1, Ordering::SeqCst);
            let _dropped = CountOnDrop(held);
            std::future::pending::<T>().await
        })
    }
}

struct CountOnDrop(Arc<Held>);

impl Drop for CountOnDrop {
    fn drop(&mut self) {
        self.0.dropped.fetch_add(1, Ordering::SeqCst);
    }
}

pub(crate) struct HeldTimer(pub(crate) Arc<Held>);

impl Timer for HeldTimer {
    fn sleep(&self, _duration: Duration) -> BoxFuture<'static, ()> {
        self.0.hold()
    }
}

pub(crate) fn held_broker(held: &Arc<Held>) -> ScriptedBroker {
    let held = Arc::clone(held);
    ScriptedBroker::new(move |_round, _messages| held.hold())
}

#[derive(Clone)]
struct HoldPack {
    held: Arc<Held>,
    survives_stop: bool,
}

impl Pack for HoldPack {
    fn tools(&self) -> Vec<ToolInfo> {
        vec![
            ToolInfo::new(
                "hold",
                "Hold until the call is dropped.",
                json!({"type":"object","properties":{}}),
            )
            .with_survives_stop(self.survives_stop),
        ]
    }

    fn call<'a>(
        &'a self,
        _cx: sdk::ToolCall<'a>,
    ) -> BoxFuture<'a, Result<ToolOutput, sdk::ToolError>> {
        self.held.hold()
    }
}

pub(crate) fn hold_host(held: &Arc<Held>) -> Arc<Host> {
    host_holding(held, false)
}

pub(crate) fn surviving_hold_host(held: &Arc<Held>) -> Arc<Host> {
    host_holding(held, true)
}

pub(crate) fn keeping_hold_host(held: &Arc<Held>, kept: &Arc<Held>) -> Arc<Host> {
    thread_local! { static PAIR: std::cell::Cell<Option<Pair>> = const { std::cell::Cell::new(None) }; }
    struct Pair(Arc<Held>, Arc<Held>);
    impl sdk::Plugin for Pair {
        const NAME: &'static str = "holds";
        const VERSION: &'static str = "1";
        const PACKS: &'static [sdk::PackInfo] = &[
            sdk::PackInfo::new("tests/harness"),
            sdk::PackInfo::new("tests/keep"),
        ];
        fn load(_: &str) -> Result<Self, sdk::Refusal> {
            Ok(PAIR.take().unwrap())
        }
        fn new_pack(&self, name: &str, _: &str) -> Result<Box<dyn Pack>, sdk::Refusal> {
            let survives_stop = name == "tests/keep";
            Ok(Box::new(HoldPack {
                held: if survives_stop {
                    self.1.clone()
                } else {
                    self.0.clone()
                },
                survives_stop,
            }))
        }
    }
    PAIR.set(Some(Pair(held.clone(), kept.clone())));
    Host::builder(Arc::new(harness_runner::PromptSet::new()))
        .with_plugin(sdk::entry::<Pair>)
        .build()
}

fn host_holding(held: &Arc<Held>, survives_stop: bool) -> Arc<Host> {
    crate::support::linked!(
        HoldPack,
        HoldPack {
            held: held.clone(),
            survives_stop
        },
        "tests/harness"
    )
}
