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
use harness_runner::performers::{Delta, InferenceBroker, PieceSink, Timer};
use runvil_engine::effect::Round;
use runvil_engine::model::{
    Completion, CompletionOptions, CompletionResult, Message, ModelBinding, ModelCatalog, ModelId,
    ModelInfo, ThinkingMode, ToolCall, make_completion_error, phrase,
};
use runvil_engine::{Error, ErrorCode};
use runvil_plugin::{
    BoxFuture, Pack, PackFactory, PackId, PackInfo, ToolContext, ToolId, ToolInfo, ToolOutput,
};
use serde_json::{Value, json};

use crate::support::{host_over, registry};

pub(crate) const MODEL: &str = "m";

pub(crate) type Kept<T> = Arc<Mutex<Vec<T>>>;

type ChatScript =
    dyn Fn(Round, Vec<Message>) -> BoxFuture<'static, Result<Box<Completion>, Error>> + Send + Sync;

#[derive(Clone, Copy)]
pub(crate) enum Listing {
    Lists,
    ListsAfter(&'static str),
    Fails(ErrorCode),
    Holds,
    PanicsSync,
    PanicsAsync,
}

/// Lists the scripted model and plays every round through its script,
/// keeping each round, last message, options, advertised tools, and
/// callback presence.
pub(crate) struct ScriptedBroker {
    listing: Listing,
    script: Arc<ChatScript>,
    rounds: Kept<Round>,
    handed: Kept<(Round, bool)>,
    asked: Kept<(String, Round, CompletionOptions, Vec<String>)>,
    listings: Arc<AtomicUsize>,
    pieces: Vec<Delta>,
}

impl ScriptedBroker {
    pub(crate) fn new(
        script: impl Fn(Round, Vec<Message>) -> BoxFuture<'static, Result<Box<Completion>, Error>>
        + Send
        + Sync
        + 'static,
    ) -> Self {
        Self {
            listing: Listing::Lists,
            script: Arc::new(script),
            rounds: Kept::default(),
            handed: Kept::default(),
            asked: Kept::default(),
            listings: Arc::default(),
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

    pub(crate) fn emitting(self, pieces: impl IntoIterator<Item = Delta>) -> Self {
        Self {
            pieces: pieces.into_iter().collect(),
            ..self
        }
    }

    pub(crate) fn rounds(&self) -> Kept<Round> {
        Arc::clone(&self.rounds)
    }

    pub(crate) fn handed(&self) -> Kept<(Round, bool)> {
        Arc::clone(&self.handed)
    }

    pub(crate) fn asked(&self) -> Kept<(String, Round, CompletionOptions, Vec<String>)> {
        Arc::clone(&self.asked)
    }

    pub(crate) fn listings(&self) -> Arc<AtomicUsize> {
        Arc::clone(&self.listings)
    }
}

impl InferenceBroker for ScriptedBroker {
    fn models(&self) -> BoxFuture<'static, Result<ModelCatalog, Error>> {
        self.listings.fetch_add(1, Ordering::SeqCst);
        match self.listing {
            Listing::Lists => Box::pin(async { Ok(catalog()) }),
            Listing::ListsAfter(first) => Box::pin(async move { Ok(catalog_after(first)) }),
            Listing::Fails(code) => {
                Box::pin(async move { Err(make_completion_error(code, phrase(code))) })
            }
            Listing::Holds => Box::pin(std::future::pending()),
            Listing::PanicsSync => panic!("models panicked synchronously"),
            Listing::PanicsAsync => Box::pin(async { panic!("models panicked while polled") }),
        }
    }

    fn supports_streaming(&self) -> bool {
        !self.pieces.is_empty()
    }

    fn chat(
        &self,
        _binding: ModelBinding,
        messages: Vec<Message>,
        tools: Vec<Arc<ToolInfo>>,
        options: CompletionOptions,
        round: Round,
        on_piece: Option<PieceSink>,
    ) -> BoxFuture<'static, Result<Box<Completion>, Error>> {
        self.rounds.lock().unwrap().push(round);
        self.handed
            .lock()
            .unwrap()
            .push((round, on_piece.is_some()));
        let last = messages
            .last()
            .map(|m| m.content().to_owned())
            .unwrap_or_default();
        let advertised = tools
            .iter()
            .map(|t| t.effective_wire_name().into_owned())
            .collect();
        self.asked
            .lock()
            .unwrap()
            .push((last, round, options, advertised));
        let answer = (self.script)(round, messages);
        let emission = on_piece.map(|sink| (sink, self.pieces.clone()));
        Box::pin(async move {
            if let Some((sink, pieces)) = emission {
                for piece in pieces {
                    sink(piece);
                }
            }
            answer.await
        })
    }
}

fn listed_model(id: &str, description: &str) -> ModelInfo {
    ModelInfo::new(
        ModelId::gateway(id).expect("the model id is valid"),
        description,
        NonZeroU32::new(131_072).expect("131072 is non-zero"),
        ThinkingMode::Never,
    )
}

pub(crate) fn scripted_model() -> ModelInfo {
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

pub(crate) fn reply(text: impl Into<String>) -> Result<Box<Completion>, Error> {
    Completion::from_result(CompletionResult::Text(text.into()), MODEL).map(Box::new)
}

pub(crate) fn calls_hold_once() -> ScriptedBroker {
    ScriptedBroker::new(|round, _messages| {
        Box::pin(async move {
            if round.id.get() > 0 {
                return reply("done");
            }
            let call = ToolCall::from_parts("call-1", "harness_hold", json!({}))?;
            Completion::from_result(CompletionResult::ToolCalls(vec![call]), MODEL).map(Box::new)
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

const HOLD: PackInfo = PackInfo::new("tests/harness");
const KEEP: PackInfo = PackInfo::new("tests/keep");

struct HoldPack {
    held: Arc<Held>,
    tools: Vec<ToolInfo>,
}

fn holding(held: &Arc<Held>, survives_stop: bool) -> impl PackFactory + use<> {
    let held = Arc::clone(held);
    move |name: &PackId| -> Result<Arc<dyn Pack>, Error> {
        let info = ToolId::parse(&format!("{name}/hold"))
            .unwrap()
            .into_tool_info(
                "Hold until the call is dropped.",
                json!({ "type": "object", "properties": {} }),
            )
            .with_survives_stop(survives_stop);
        Ok(Arc::new(HoldPack {
            held: Arc::clone(&held),
            tools: vec![info],
        }))
    }
}

impl Pack for HoldPack {
    fn tools(&self) -> Vec<ToolInfo> {
        self.tools.clone()
    }

    fn call<'a>(
        &'a self,
        _cx: ToolContext<'a>,
        _args: Value,
    ) -> BoxFuture<'a, Result<ToolOutput, Error>> {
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
    let mut packs = registry(&[]);
    packs.insert(HOLD, holding(held, false)).unwrap();
    packs.insert(KEEP, holding(kept, true)).unwrap();
    host_over(packs)
}

fn host_holding(held: &Arc<Held>, survives_stop: bool) -> Arc<Host> {
    let mut packs = registry(&[]);
    packs.insert(HOLD, holding(held, survives_stop)).unwrap();
    host_over(packs)
}
