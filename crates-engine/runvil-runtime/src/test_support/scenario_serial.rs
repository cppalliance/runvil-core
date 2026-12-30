//! The serial helpers for suites that drive a bare [`Run`]: the canned
//! chat answer, the render answer that changes nothing, the one-effect
//! step, the effect record's round trip, the batched driver, and [`StepRig`].
#![cfg(test)]

use std::collections::BTreeMap;
use std::ops::{Deref, DerefMut};

use runvil_context::InferenceResponse;
use runvil_engine_types::event::Event;
use runvil_engine_types::ids::{ChainId, Provenance, TaskId};
use runvil_types::{
    Error, InferenceOptions, InferenceRoundId, ModelBindingOptions, ModelDescriptor, ModelId,
    ToolCallOrigin, ToolDescriptor, ToolId, ToolOutputTrust,
};
use runvil_vfs::{VfsOp, VfsOutcome};
use serde_json::Value;

use super::perform_locally;
use super::scripted_chat::{ScriptedReply, text};
use crate::execute::{
    Effect, EffectAnswer, EffectId, IssuedEffect, PackToolSets, Run, Step, VfsAsker, VfsReceipt,
};

/// An [`Effect`] with its live handles removed, for test assertions.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum EffectRecord {
    /// One model round.
    Chat {
        round: InferenceRoundId,
        alias: String,
        after: Option<InferenceRoundId>,
        keep: u64,
        messages: Vec<Value>,
        tools: Vec<String>,
        requested: ModelBindingOptions,
        effective: Box<InferenceOptions>,
    },
    /// One render of a section entry's offered catalog Packs.
    Render {
        alias: String,
        entry: String,
        offered: Vec<PackToolSets<ToolId>>,
    },
    /// One call to a Pack's tool.
    ToolCall {
        tool: ToolId,
        alias: String,
        args: Value,
        origin: ToolCallOrigin,
    },
    /// One file operation.
    Vfs { asker: VfsAsker, op: VfsOp },
    /// One sleep.
    Timer { seconds: f64 },
    /// One model-catalog or role-resolution observation.
    Models(crate::execute::ModelQuery),
}

/// An [`EffectAnswer`] as test assertions inspect it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum AnswerRecord {
    /// The model round's outcome.
    Chat(std::result::Result<ChatAnswerRecord, FailureRecord>),
    /// Each Pack's rendered tools per set, in the order asked.
    Render(Vec<PackToolSets<ToolDescriptor>>),
    /// A terminal preparation or binding failure.
    RenderFailed(FailureRecord),
    /// The tool call's outcome.
    ToolCall(std::result::Result<ToolAnswerRecord, FailureRecord>),
    /// The outcome of the operation on the effect's store view.
    Vfs(std::result::Result<VfsOutcome, FailureRecord>),
    /// The outcome of an operation that a tool call asked for, as its receipt.
    VfsReceipt(std::result::Result<VfsReceipt, FailureRecord>),
    /// The timer fired.
    Timer,
    /// Answer to a model observation.
    Models(crate::execute::ModelQueryAnswer),
    /// The caller gave up on the effect and dropped it.
    Dropped,
}

/// A failed answer as the log records it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FailureRecord {
    pub(crate) kind: String,
    pub(crate) message: String,
}

impl FailureRecord {
    #[must_use]
    pub(crate) fn new(kind: impl Into<String>, message: impl Into<String>) -> FailureRecord {
        FailureRecord {
            kind: kind.into(),
            message: message.into(),
        }
    }
}

/// A completed model round as the log records it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ChatAnswerRecord {
    pub(crate) model: String,
    pub(crate) finish_reason: Option<String>,
    pub(crate) reply: Option<String>,
    pub(crate) tool_calls: Vec<String>,
}

impl ChatAnswerRecord {
    #[must_use]
    pub(crate) fn new(model: impl Into<String>) -> ChatAnswerRecord {
        ChatAnswerRecord {
            model: model.into(),
            finish_reason: None,
            reply: None,
            tool_calls: Vec::new(),
        }
    }

    #[must_use]
    pub(crate) fn with_finish_reason(mut self, finish_reason: Option<String>) -> ChatAnswerRecord {
        self.finish_reason = finish_reason;
        self
    }

    #[must_use]
    pub(crate) fn with_reply(mut self, reply: Option<String>) -> ChatAnswerRecord {
        self.reply = reply;
        self
    }

    #[must_use]
    pub(crate) fn with_tool_calls(mut self, tool_calls: Vec<String>) -> ChatAnswerRecord {
        self.tool_calls = tool_calls;
        self
    }
}

impl From<&InferenceResponse> for ChatAnswerRecord {
    fn from(completion: &InferenceResponse) -> Self {
        let text = completion.visible_text();
        let tool_calls: Vec<_> = completion
            .iter_pending_calls()
            .map(|call| call.name.clone())
            .collect();
        let reply = (!text.is_empty() || tool_calls.is_empty()).then_some(text);
        ChatAnswerRecord {
            model: completion.model().to_owned(),
            finish_reason: Some(completion.stop_reason().as_str().to_owned()),
            reply,
            tool_calls,
        }
    }
}

/// A tool's own output as the log records it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ToolAnswerRecord {
    pub(crate) text: String,
    pub(crate) trust: ToolOutputTrust,
}

impl ToolAnswerRecord {
    #[must_use]
    pub(crate) fn new(text: impl Into<String>, trust: ToolOutputTrust) -> ToolAnswerRecord {
        ToolAnswerRecord {
            text: text.into(),
            trust,
        }
    }
}

/// The answer a `Chat` effect gets from the scripted model's `reply`,
/// built as [`ScriptedChat::infer_now`] builds it.
///
/// [`ScriptedChat::infer_now`]: super::scripted_chat::ScriptedChat::infer_now
pub(crate) fn chat_answer(reply: &ScriptedReply) -> EffectAnswer {
    let model = ModelDescriptor::new(
        ModelId::new("test", "default").expect("static model id"),
        "scripted test model",
        None,
        None,
    );
    EffectAnswer::Chat(
        reply
            .answer()
            .map(|response| (Box::new(response), Box::new(model))),
    )
}

/// The answer to `effect`, a render, that leaves every offered tool as
/// it was.
///
/// # Panics
/// When `effect` is not a render.
#[track_caller]
pub(crate) fn pass_through(effect: &Effect) -> EffectAnswer {
    match effect {
        Effect::Render { offered, .. } => EffectAnswer::Render(offered.clone()),
        other => panic!("a render: {other:?}"),
    }
}

/// The one effect a pending step issued, with its id.
///
/// # Panics
/// When the step is done or issued any other number of effects.
#[track_caller]
pub(crate) fn only_effect(step: Step) -> (EffectId, Effect) {
    let Step::Pending { mut effects, .. } = step else {
        panic!("the step is pending, got {step:?}");
    };
    assert_eq!(
        effects.len(),
        1,
        "exactly one effect is issued: {effects:?}"
    );
    let IssuedEffect { id, effect, .. } = effects.remove(0);
    (id, effect)
}

/// The id of the one effect in `effects`.
#[track_caller]
pub(crate) fn only_effect_id(effects: &[IssuedEffect]) -> EffectId {
    let [issued] = effects else {
        panic!("exactly one effect is issued: {effects:?}");
    };
    issued.id
}

/// Serializes `record`'s JSON value and reads it back: the round trip a run log
/// and a replay depend on.
#[track_caller]
pub(crate) fn round_trip(record: &EffectRecord) -> EffectRecord {
    let wire = record.record();
    let text = serde_json::to_string(&wire).expect("a record serializes");
    let reread: serde_json::Value =
        serde_json::from_str(&text).expect("a serialized record deserializes");
    assert_eq!(
        reread, wire,
        "the serialized record round-trips to the same JSON value"
    );
    record.clone()
}

/// The first user message of a `Chat` effect, read off its record: the
/// prompt a `models.infer` round sends.
#[track_caller]
pub(crate) fn infer_prompt(effect: &Effect) -> String {
    let EffectRecord::Chat { messages, .. } = effect.to_record() else {
        panic!("a chat effect records its messages: {effect:?}");
    };
    messages[0]["blocks"][0]["text"]
        .as_str()
        .expect("an infer round includes one user message")
        .to_owned()
}

/// The text of a run that succeeded; panics on the error a run ended with.
#[track_caller]
pub(crate) fn text_of(result: Result<String, Error>) -> String {
    match result {
        Ok(text) => text,
        Err(error) => panic!("the run succeeds: {error:?}"),
    }
}

/// A chat performer that echoes the infer prompt back as `r(<prompt>)`.
pub(crate) fn echo_chat(effect: &Effect) -> EffectAnswer {
    chat_answer(&text(&format!("r({})", infer_prompt(effect))))
}

/// The main chain's task, `0`.
pub(crate) fn main_task() -> TaskId {
    TaskId::from(ChainId::root())
}

/// The `index`th task the main chain spawned (`0.<index>`).
pub(crate) fn spawned(index: u32) -> TaskId {
    TaskId::from(ChainId::root().child(index))
}

/// The `child`th task that task `0.<parent>` spawned (`0.<parent>.<child>`).
pub(crate) fn spawned_by(parent: u32, child: u32) -> TaskId {
    TaskId::from(ChainId::root().child(parent).child(child))
}

/// Whether `events` include the run's end boundary.
pub(crate) fn ended(events: &[Event]) -> bool {
    events
        .iter()
        .any(|event| matches!(event, Event::RunSucceeded { .. } | Event::RunFailed { .. }))
}

/// The section and task of every `InboxWaiting` event in `events`.
pub(crate) fn inbox_waits(events: &[Event]) -> Vec<(String, TaskId)> {
    events
        .iter()
        .filter(|event| matches!(event, Event::InboxWaiting { .. }))
        .map(|event| (event.section().to_owned(), event.provenance().task.clone()))
        .collect()
}

/// The receiving task and text of every `InboxMessage` event in `events`.
pub(crate) fn inbox_messages(events: &[Event]) -> Vec<(TaskId, String)> {
    events
        .iter()
        .filter_map(|event| match event {
            Event::InboxMessage {
                provenance, text, ..
            } => Some((provenance.task.clone(), text.clone())),
            _ => None,
        })
        .collect()
}

/// The turns of the assistant replies among `events`.
pub(crate) fn reply_turns_in(events: &[Event]) -> Vec<u32> {
    events
        .iter()
        .filter_map(|event| match event {
            Event::AssistantReply { turn, .. } => Some(*turn),
            _ => None,
        })
        .collect()
}

/// One pending step past its renders: the effects it issued (renders
/// excluded), the effects it withdrew, and the events it reported.
pub(crate) struct SteppedRound {
    pub(crate) effects: Vec<(EffectId, Effect)>,
    pub(crate) withdrawn: Vec<EffectId>,
    pub(crate) events: Vec<Event>,
}

impl SteppedRound {
    /// The one model round among `self.effects`.
    #[track_caller]
    pub(crate) fn only_round(&self) -> (EffectId, &Effect) {
        let rounds: Vec<_> = self
            .effects
            .iter()
            .filter(|(_, effect)| matches!(effect, Effect::Chat { .. }))
            .collect();
        let [(id, effect)] = rounds.as_slice() else {
            panic!("exactly one model round: {:?}", self.effects);
        };
        (*id, effect)
    }
}

/// A bare [`Run`] wrapped with step, render-skipping, store-answering, and
/// completion helpers for boundary tests.
pub(crate) struct StepRig {
    pub(crate) run: Run,
    models: std::collections::BTreeMap<runvil_types::ModelRole, runvil_types::ModelDescriptor>,
}

impl Deref for StepRig {
    type Target = Run;

    fn deref(&self) -> &Run {
        &self.run
    }
}

impl DerefMut for StepRig {
    fn deref_mut(&mut self) -> &mut Run {
        &mut self.run
    }
}

impl StepRig {
    pub(crate) fn with_models(
        run: Run,
        models: std::collections::BTreeMap<runvil_types::ModelRole, runvil_types::ModelDescriptor>,
    ) -> Self {
        Self { run, models }
    }

    fn answer_models(&self, query: &crate::execute::ModelQuery) -> EffectAnswer {
        EffectAnswer::Models(match query {
            crate::execute::ModelQuery::List { kind } => {
                let mut seen = Vec::new();
                for info in self.models.values() {
                    if kind.is_none_or(|expected| info.kind == Some(expected))
                        && !seen.iter().any(|existing: &runvil_types::ModelDescriptor| {
                            existing.id() == info.id()
                        })
                    {
                        seen.push(info.clone());
                    }
                }
                crate::execute::ModelQueryAnswer::List(seen)
            }
            crate::execute::ModelQuery::Resolve { target, .. } => {
                let desc = match target {
                    crate::execute::ModelTarget::Role(role) => self
                        .models
                        .get(role)
                        .or_else(|| self.models.get(&runvil_types::ModelRole::Default))
                        .cloned()
                        .or_else(|| Some(super::scenario::test_model(super::scenario::TEST_MODEL))),
                    crate::execute::ModelTarget::Id(id) => {
                        self.models.values().find(|info| info.id() == id).cloned()
                    }
                };
                crate::execute::ModelQueryAnswer::Resolved(desc.map(Box::new))
            }
        })
    }

    /// Steps `self`, auto-answering `Effect::Models` queries, and returns the
    /// pending step's `(effects, events, waiting_for_input)`.
    #[track_caller]
    pub(crate) fn pending(&mut self) -> (Vec<IssuedEffect>, Vec<Event>, bool) {
        let mut all_events = Vec::new();
        let mut all_effects = Vec::new();
        loop {
            match self.run.step() {
                Step::Pending {
                    effects,
                    events,
                    waiting_for_input,
                    ..
                } => {
                    all_events.extend(events);
                    let mut answered_model = false;
                    for issued in effects {
                        if let Effect::Models(query) = &issued.effect {
                            let ans = self.answer_models(query);
                            self.run.resume(issued.id, ans);
                            answered_model = true;
                        } else {
                            all_effects.push(issued);
                        }
                    }
                    if !answered_model {
                        return (all_effects, all_events, waiting_for_input);
                    }
                }
                other @ Step::Done { .. } => panic!("the run goes on: {other:?}"),
            }
        }
    }

    /// Steps `self`, auto-answering `Effect::Models` queries, and returns the
    /// pending step's `(effects, events, withdrawn)`.
    #[track_caller]
    pub(crate) fn stepped(&mut self) -> (Vec<IssuedEffect>, Vec<Event>, Vec<EffectId>) {
        let mut all_events = Vec::new();
        let mut all_effects = Vec::new();
        let mut all_withdrawn = Vec::new();
        loop {
            match self.run.step() {
                Step::Pending {
                    effects,
                    events,
                    withdrawn,
                    ..
                } => {
                    all_events.extend(events);
                    all_withdrawn.extend(withdrawn);
                    let mut answered_model = false;
                    for issued in effects {
                        if let Effect::Models(query) = &issued.effect {
                            let ans = self.answer_models(query);
                            self.run.resume(issued.id, ans);
                            answered_model = true;
                        } else {
                            all_effects.push(issued);
                        }
                    }
                    if !answered_model {
                        return (all_effects, all_events, all_withdrawn);
                    }
                }
                other @ Step::Done { .. } => panic!("the run goes on: {other:?}"),
            }
        }
    }

    /// Asserts that the next step of `self` issues, reports, and withdraws nothing.
    #[track_caller]
    pub(crate) fn assert_still_waiting(&mut self) {
        let (effects, events, withdrawn) = self.stepped();
        assert!(effects.is_empty(), "nothing new is issued: {effects:?}");
        assert!(events.is_empty(), "nothing is reported: {events:?}");
        assert!(withdrawn.is_empty(), "nothing is withdrawn: {withdrawn:?}");
    }

    /// Steps `self`, answering each render and model query a step issues and
    /// stepping again, and returns what those steps issued, withdrew, and
    /// reported.
    #[track_caller]
    pub(crate) fn step_past_renders(&mut self) -> SteppedRound {
        let mut round = SteppedRound {
            effects: Vec::new(),
            withdrawn: Vec::new(),
            events: Vec::new(),
        };
        loop {
            let Step::Pending {
                effects,
                withdrawn,
                events,
                ..
            } = self.run.step()
            else {
                panic!("the run is still going");
            };
            round.withdrawn.extend(withdrawn);
            round.events.extend(events);
            let mut stepped_again = false;
            for IssuedEffect { id, effect, .. } in effects {
                if matches!(effect, Effect::Render { .. }) {
                    self.run.resume(id, pass_through(&effect));
                    stepped_again = true;
                } else if let Effect::Models(query) = &effect {
                    let ans = self.answer_models(query);
                    self.run.resume(id, ans);
                    stepped_again = true;
                } else {
                    round.effects.push((id, effect));
                }
            }
            if !stepped_again {
                return round;
            }
        }
    }

    /// Steps `self` to its next non-model effect and answers it `Dropped`,
    /// returning the effect's record and the answer's.
    #[track_caller]
    pub(crate) fn drop_next(&mut self) -> (EffectRecord, AnswerRecord) {
        let (mut effects, _, _) = self.pending();
        assert_eq!(effects.len(), 1, "exactly one effect: {effects:?}");
        let IssuedEffect { id, effect, .. } = effects.remove(0);
        let answer = EffectAnswer::Dropped;
        let records = (effect.to_record(), answer.to_record());
        self.run.resume(id, answer);
        records
    }

    /// Answers the one store effect in `effects` with `outcome`.
    #[track_caller]
    pub(crate) fn answer_store(&mut self, effects: &[IssuedEffect], outcome: VfsOutcome) {
        let id = only_effect_id(effects);
        assert!(
            matches!(effects[0].effect, Effect::Vfs { .. }),
            "the one effect is a store call: {effects:?}"
        );
        self.run.resume(id, EffectAnswer::Vfs(Ok(outcome)));
    }

    /// Steps `self` to its end and returns `(result, events)`.
    #[track_caller]
    pub(crate) fn finish(&mut self) -> (Result<String, Error>, Vec<Event>) {
        match self.run.step() {
            Step::Done { result, events, .. } => (result, events),
            other @ Step::Pending { .. } => panic!("the run is over: {other:?}"),
        }
    }

    /// Steps `self` to its end and returns `(result, unread)`.
    #[track_caller]
    pub(crate) fn done(&mut self) -> (Result<String, Error>, Vec<String>) {
        match self.run.step() {
            Step::Done { result, unread, .. } => (result, unread),
            other @ Step::Pending { .. } => panic!("the run is over: {other:?}"),
        }
    }

    /// Steps `self` to its end and returns `result`.
    #[track_caller]
    pub(crate) fn finished(&mut self) -> Result<String, Error> {
        self.finish().0
    }
}

/// How a batched driver delivers a step's answers.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Batching {
    /// One answer per step: the oldest outstanding effect, then step.
    OnePerStep,
    /// Every outstanding effect answered in issue order, then step.
    AllAtOnce,
    /// Every outstanding effect answered in reverse issue order, then step.
    Reversed,
}

/// Everything one driven run produced, in the forms the properties
/// compare.
pub(crate) struct Outcome {
    pub(crate) result: Result<String, Error>,
    pub(crate) events: Vec<Event>,
    pub(crate) effects: Vec<(Provenance, EffectRecord)>,
}

impl Outcome {
    /// The events grouped by task, each task's in sequence order.
    pub(crate) fn events_by_task(&self) -> BTreeMap<TaskId, Vec<Event>> {
        let mut grouped: BTreeMap<TaskId, Vec<Event>> = BTreeMap::new();
        for event in &self.events {
            grouped
                .entry(event.provenance().task.clone())
                .or_default()
                .push(event.clone());
        }
        grouped
    }

    /// The effects sorted by provenance, so two runs whose steps issued
    /// them in different interleavings compare equal.
    pub(crate) fn effects_by_provenance(&self) -> Vec<(Provenance, EffectRecord)> {
        let mut sorted = self.effects.clone();
        sorted.sort_by(|left, right| left.0.cmp(&right.0));
        sorted
    }

    #[track_caller]
    pub(crate) fn text(&self) -> &str {
        match &self.result {
            Ok(text) => text,
            Err(error) => panic!("the run succeeds: {error:?}"),
        }
    }
}

/// Drives `run` under `batching`, performing through [`perform_locally`]
/// with [`echo_chat`] as the model, and records what it produced.
pub(crate) fn drive_batched(mut run: Run, batching: Batching) -> Outcome {
    let mut events = Vec::new();
    let mut effects = Vec::new();
    let mut outstanding: Vec<(EffectId, Effect)> = Vec::new();
    loop {
        match run.step() {
            Step::Done {
                result,
                events: more,
                ..
            } => {
                events.extend(more);
                return Outcome {
                    result,
                    events,
                    effects,
                };
            }
            Step::Pending {
                effects: issued,
                events: more,
                ..
            } => {
                events.extend(more);
                for IssuedEffect {
                    id,
                    provenance,
                    effect,
                } in issued
                {
                    effects.push((provenance, effect.to_record()));
                    outstanding.push((id, effect));
                }
                assert!(
                    !outstanding.is_empty(),
                    "a pending run has an effect to answer"
                );
                let answer = |effect: &Effect| perform_locally(effect, &mut echo_chat);
                match batching {
                    Batching::OnePerStep => {
                        let (id, effect) = outstanding.remove(0);
                        run.resume(id, answer(&effect));
                    }
                    Batching::AllAtOnce => {
                        for (id, effect) in std::mem::take(&mut outstanding) {
                            run.resume(id, answer(&effect));
                        }
                    }
                    Batching::Reversed => {
                        for (id, effect) in std::mem::take(&mut outstanding).into_iter().rev() {
                            run.resume(id, answer(&effect));
                        }
                    }
                }
            }
        }
    }
}
