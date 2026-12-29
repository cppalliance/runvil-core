//! The run: the Engine's boundary with its caller, which `Run`'s methods
//! cross by exchanging effects and events as values, plus the effect
//! vocabulary ([`Effect`], [`EffectAnswer`], [`EffectId`], [`InferenceRound`],
//! [`PackToolSets`], [`VfsAsker`], [`VfsReceipt`], [`ToolCallOrigin`],
//! [`ToolCaller`](runvil_types::ToolCaller)).

use std::borrow::Cow;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use runvil_context::{InferenceResponse, chat_has_tools};
use runvil_engine_types::event::Event;
use runvil_engine_types::ids::{ChainId, Provenance};
use runvil_prompt::Prompt;
use runvil_types::{
    Error, InferenceRound, InferenceRoundId, ModelBinding, ModelDescriptor, PackId,
    SamplingTemperature, ToolCall, ToolCallOrigin, ToolDescriptor, ToolId, ToolOutput,
};
use runvil_vfs::{Access, Stat, VfsError, VfsOp, VfsOutcome};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::context::ChainState;
use super::params::RunParams;
use super::scheduler::Scheduler;

/// The outcome of one call to [`Run::step`]: the run either continues or
/// is over.
///
/// Closed on purpose, like [`Effect`]: the caller's loop names both
/// outcomes, and a new one breaks every caller's build.
#[derive(Debug)]
pub enum Step {
    /// The run continues.
    Pending {
        /// The effects issued since the previous step, in issue order,
        /// each with the provenance of the task that built it, for the
        /// caller to perform and answer through [`Run::resume`]: those
        /// [`Run::request_file`] issued for a tool's file requests, those a
        /// render's answer issued when `Run::resume` took it, then those
        /// this step issued. An empty list means the run waits on
        /// effects an earlier step issued, or, when `waiting_for_input`
        /// is set, on the main chain's next message.
        effects: Vec<IssuedEffect>,
        /// The events reported since the previous step, in order, less
        /// those [`Run::deliver`] already returned.
        events: Vec<Event>,
        /// The effects this step withdrew, in effect-id order. Their
        /// answers will be discarded, so the caller may drop each one
        /// unperformed, or abort it, and answer it
        /// [`EffectAnswer::Dropped`]; it still owes each one answer. A step
        /// withdraws every effect whose chain stopped waiting on it, and
        /// the step that decides the run's result re-lists every effect
        /// still outstanding (including earlier unanswered withdrawals), so
        /// a caller that follows this list drops everything it holds for
        /// the run. During normal execution each withdrawn id is reported
        /// once. It may name an effect that `effects` lists, because one
        /// step can issue an effect and then withdraw it.
        withdrawn: Vec<EffectId>,
        /// The main chain waits on its inbox, so only [`Run::deliver`] or
        /// a cancel can move it.
        waiting_for_input: bool,
    },
    /// The run is over.
    ///
    /// Carries the run's result and its last events. A step returns `Done`
    /// only after every issued effect has been answered. The event that
    /// marks the run's end comes with `Done`, or with an earlier `Pending`
    /// step when effects were still outstanding as the run ended, or from
    /// a [`Run::deliver`] made after an answer ended the run.
    Done {
        /// The run's result. `Ok` holds the run's final text, which for a
        /// prompt that declines its task is its reason for declining. `Err`
        /// holds the error that ended the run: a cancel is the error whose
        /// code is `ErrorCode::Canceled`, and any other error is a failure.
        /// An `Err` never holds a caller code, one in the 8xx family.
        result: Result<String, Error>,
        /// The events reported since the previous step, in order, less
        /// those [`Run::deliver`] already returned.
        events: Vec<Event>,
        /// The main chain's unread messages, oldest first: still in its
        /// inbox when the run ended.
        unread: Vec<String>,
    },
}

/// One effect a step issued, which the caller performs and answers
/// through [`Run::resume`].
#[derive(Debug)]
#[non_exhaustive]
pub struct IssuedEffect {
    /// The effect's id, which the caller passes back with its answer.
    pub id: EffectId,
    /// The provenance of the task that built the effect.
    pub provenance: Provenance,
    /// The outside work the run asks for.
    pub effect: Effect,
}

/// One run of one prompt, which the caller drives through
/// [`step`](Self::step) and [`resume`](Self::resume), and cancels through
/// the flag it supplies with
/// [`RunParams::with_cancel`](super::RunParams::with_cancel).
///
/// `Run` is `Send`: one caller drives it at a time, and the thread may
/// change between calls. It holds its prompt through an `Arc`, so the
/// caller can parse a prompt once and run it many times.
pub struct Run {
    /// The scheduler that steps every chain of the run.
    scheduler: Box<Scheduler>,
}

impl fmt::Debug for Run {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Run")
            .field("phase", &self.scheduler.phase_name())
            .field("cancel", self.scheduler.cancel_handle())
            .finish()
    }
}

impl Run {
    /// Builds a run of `prompt` with the arguments `args` and the params
    /// `params`. `args` is the text of one JSON object, such as `{}` for
    /// a run with nothing to pass.
    #[must_use]
    pub fn new(prompt: Arc<Prompt>, args: &str, params: RunParams) -> Run {
        Self::from_state(ChainState::root(prompt, args, params))
    }

    /// [`Run::new`], with `edit` applied to the assembled state before the
    /// run starts: how a test fills in state that the params cannot.
    #[cfg(test)]
    pub(crate) fn new_for_test(
        prompt: Arc<Prompt>,
        args: &str,
        params: RunParams,
        edit: impl FnOnce(ChainState) -> ChainState,
    ) -> Run {
        Self::from_state(edit(ChainState::root(prompt, args, params)))
    }

    /// Builds the run over its assembled state.
    #[must_use]
    fn from_state(state: ChainState) -> Run {
        Run {
            scheduler: Box::new(Scheduler::new(state)),
        }
    }

    /// Advances the run until it needs an answer, and returns the effects
    /// it issued and the events it reported.
    ///
    /// Calling `step` again after it has returned [`Step::Done`] returns
    /// [`Step::Done`] with [`ErrorCode::Internal`](runvil_types::ErrorCode::Internal).
    pub fn step(&mut self) -> Step {
        self.scheduler.step()
    }

    /// Delivers the answer to one effect the run issued.
    ///
    /// Effects may be answered in any order, each exactly once. A
    /// [`Vfs`](Effect::Vfs) effect takes [`EffectAnswer::Vfs`] for
    /// [`VfsAsker::Lua`] and [`EffectAnswer::VfsReceipt`] for
    /// [`VfsAsker::Tool`]. Answering a non-withdrawn awaited effect with
    /// [`EffectAnswer::Dropped`] resumes its waiting chain with
    /// [`ErrorCode::Canceled`](runvil_types::ErrorCode::Canceled) (which Lua
    /// `pcall` can catch while the run's cancel handle stays clear; for
    /// `VfsAsker::Tool` it leaves the tool call open). A wrong variant, a
    /// `Vfs` / `VfsReceipt` mismatch, an unknown id, or a duplicate answer
    /// ends the run with [`ErrorCode::Internal`](runvil_types::ErrorCode::Internal).
    /// After [`Step::Done`], `resume` is a no-op.
    pub fn resume(&mut self, id: EffectId, answer: EffectAnswer) {
        self.scheduler.resume(id, answer);
    }

    /// Queues `text` for the main chain's inbox and returns `(prior_events,
    /// inbox_event)`. Record `prior_events` first (events emitted by answers
    /// resumed since the previous `step`), then `inbox_event` when `Some`.
    /// When the run is `Done`, ending without room, or reaches the stamp
    /// limit, `inbox_event` is `None` and `text` is returned in `unread` at
    /// completion (or ignored after `Done`).
    pub fn deliver(&mut self, text: String) -> (Vec<Event>, Option<Event>) {
        self.scheduler.queue_message(text)
    }

    /// Reports one file request of an open tool call: the tool behind the
    /// `ToolCall` effect `call` asks for `op`.
    ///
    /// Returns `Ok(Some(id))` with the `EffectId` that the next `step` lists
    /// (which may already appear in `withdrawn`). Do not perform the operation
    /// until `step` issues it. Returns `Ok(None)` when no effect is issued:
    /// `call` was withdrawn, the run is already `Done`, stamps ran out, or
    /// `call` is unknown/closed/not a tool call (which schedules `Internal` on
    /// the next `step` unless a result is already decided).
    ///
    /// # Errors
    /// Returns [`VfsError::PermissionDenied`] when a tool whose
    /// descriptor leaves `changes_files` false requests a mutating file
    /// operation, issuing no `Vfs` effect.
    pub fn request_file(
        &mut self,
        call: EffectId,
        op: VfsOp,
    ) -> std::result::Result<Option<EffectId>, runvil_vfs::VfsError> {
        self.scheduler.request_file(call, op)
    }

    /// Whether the run's result is decided: it has reported its end
    /// event, or found at its first step that it cannot start. For the
    /// suites that pin when a run is decided apart from what its steps
    /// return.
    #[cfg(test)]
    pub(crate) fn decided_for_test(&self) -> bool {
        self.scheduler.decided()
    }

    /// The scheduler behind the run, for the suites that inspect its
    /// arena.
    #[cfg(test)]
    pub(crate) fn scheduler_for_test(&mut self) -> &mut Scheduler {
        &mut self.scheduler
    }

    /// The run's model-turn counter, for the suites that count turns.
    #[cfg(test)]
    pub(crate) fn turns_for_test(&self) -> u32 {
        self.scheduler.turns_for_test()
    }

    /// The run's store, for the suites that read what the run's `store`
    /// calls left in it. No production code hands the store out.
    #[cfg(test)]
    pub(crate) fn store_for_test(&self) -> runvil_vfs::Store {
        self.scheduler.store_for_test()
    }
}

/// The identifier of one in-flight effect, which pairs an issued
/// [`Effect`] with its [`EffectAnswer`].
///
/// The id is opaque. The run allocates it from a run-wide counter, so the
/// same effect may get a different id in another run. Ids order by issue
/// within a run: an effect issued later has a greater id.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct EffectId(pub(crate) u64);

impl EffectId {
    /// Returns the id as a raw number. The caller can use it as a key, for
    /// example in its log or its task table. The number is meaningful only
    /// within the run that issued it.
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }
}

impl std::fmt::Display for EffectId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// One catalog Pack's tools for each set of a section entry, in order: the
/// tools the section offered from the Pack, or the tools the Pack's render
/// returned for them. A set the section did not offer the Pack into is
/// empty. A render effect and its answer hold each tool's [`ToolDescriptor`],
/// and the effect's record holds each tool's [`ToolId`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct PackToolSets<T> {
    /// The Pack.
    pub pack: PackId,
    /// The Pack's tools for the Static Set, which every model round of the
    /// section entry advertises.
    pub static_set: Vec<T>,
    /// The Pack's tools for the Dynamic Set, which the model reaches
    /// through the Engine's two discovery tools.
    pub dynamic_set: Vec<T>,
}

impl<T> PackToolSets<T> {
    /// Builds the Pack `pack`'s tools: `static_set` for the Static Set and
    /// `dynamic_set` for the Dynamic Set.
    #[must_use]
    pub fn new(pack: PackId, static_set: Vec<T>, dynamic_set: Vec<T>) -> PackToolSets<T> {
        PackToolSets {
            pack,
            static_set,
            dynamic_set,
        }
    }
}

/// Who asked for the operation of an [`Effect::Vfs`]. The asker settles
/// the files the operation works on: the prompt's Lua works on its
/// chain's store, and a tool call works on the filesystem the caller gave
/// the run.
///
/// Closed on purpose, like [`Effect`]: the caller's `match` names every
/// asker and needs no wildcard arm. A new asker breaks every caller's
/// build, rather than reaching a caller that gives its effect the answer
/// of another asker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VfsAsker {
    /// A `store` call of the prompt's Lua, on the store made for this
    /// chain.
    Lua {
        /// Which store the operation is on: the id of the chain the store
        /// was made for. That is the root chain's id, `0`, for the store
        /// the run starts with, and for a store an `execute` made, the id
        /// of the chain that runs the executed prompt. Two operations on
        /// one path are on the same file only when this id is the same.
        store: ChainId,
    },
    /// The open tool call with this id, on the filesystem the caller gave
    /// the run.
    Tool {
        /// The id of the tool call's [`ToolCall`](Effect::ToolCall)
        /// effect.
        call: EffectId,
    },
}

/// What a run's record keeps of the outcome of a file operation that a
/// tool call asked for: a count where the outcome holds content.
///
/// The caller hands the tool the whole [`VfsOutcome`] and answers the
/// effect with the receipt, so the run holds no copy of the bytes of a
/// read. The tool's own result is the answer of its
/// [`ToolCall`](Effect::ToolCall) effect.
///
/// The enum is `#[non_exhaustive]`, so a `match` on it outside this crate
/// needs a wildcard arm.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum VfsReceipt {
    /// The operation succeeded and returned nothing.
    Done,
    /// The operation returned this many bytes: the text of a `Read` or a
    /// `ReadNumbered`, or the bytes of a `ReadRange`.
    Bytes(u64),
    /// The operation returned this many items: the entries of a `List`,
    /// or the paths of a `Glob`.
    Count(u64),
    /// Whether the path of an `Exists` exists.
    Bool(bool),
    /// The metadata of the path of a `Stat`.
    Stat(Stat),
}

impl VfsReceipt {
    /// Returns the receipt of `outcome`: the outcome itself where it is a
    /// stat, a bool, or nothing, and the count of its bytes, entries, or
    /// paths otherwise.
    #[must_use]
    pub fn of(outcome: &VfsOutcome) -> VfsReceipt {
        let count = |len: usize| u64::try_from(len).unwrap_or(u64::MAX);
        match outcome {
            VfsOutcome::Text(text) => VfsReceipt::Bytes(count(text.len())),
            VfsOutcome::Bytes(bytes) => VfsReceipt::Bytes(count(bytes.len())),
            VfsOutcome::Paths(paths) => VfsReceipt::Count(count(paths.len())),
            VfsOutcome::Entries(entries) => VfsReceipt::Count(count(entries.len())),
            VfsOutcome::Bool(flag) => VfsReceipt::Bool(*flag),
            VfsOutcome::Stat(stat) => VfsReceipt::Stat(stat.clone()),
            VfsOutcome::Unit => VfsReceipt::Done,
        }
    }
}

/// One piece of work the Engine asks the caller to perform.
///
/// The enum is closed on purpose: it has no `#[non_exhaustive]`, so the
/// caller's `match` names every kind and needs no wildcard arm. A new
/// effect kind breaks every caller's build, rather than reaching a caller
/// that cannot perform it.
#[derive(Debug)]
pub enum Effect {
    /// One model round: send `messages` to the model with `tools`
    /// advertised, using the options `binding` freezes. A nested
    /// `models.infer` round sends one user message with an empty tool
    /// list, and the Engine consumes only its completed reply.
    Chat {
        /// The binding the round runs under.
        binding: ModelBinding,
        /// The conversation to send, in wire order.
        messages: runvil_context::Projection,
        /// The earlier round whose request this one extends, the previous
        /// send of the same section's `messages` list, with how many
        /// leading messages this request shares with that round's request.
        /// `None` on a section's first send and on a nested `models.infer`
        /// round.
        after: Option<(InferenceRoundId, u64)>,
        /// The tools advertised to the model for this round.
        tools: Vec<Arc<ToolDescriptor>>,
        /// The round's id and origin. The caller needs to forward live
        /// deltas only for a round whose origin is
        /// [`InferenceRoundOrigin::Chat`](runvil_types::InferenceRoundOrigin::Chat).
        /// The effect's record keeps the id and drops the origin, because
        /// the request sent to the model is the same for either origin.
        round: InferenceRound,
        /// The section `entry` and its validated `static_set` and
        /// `dynamic_set`, in binding order, on every loop round. Each
        /// member is the effective `ToolDescriptor` with its `id`, model `alias`,
        /// `vendor`, `script_callable` and adhoc `stop` flag. Only the
        /// Static Set goes to the model as `tools`. [`Effect::record`]
        /// keeps just those wire names. `None` for `models.infer`.
        frozen_tools: Option<Value>,
    },
    /// The render of the catalog Packs a section entry offered, issued at
    /// the entry's first loop round before that round's request is
    /// built.
    Render {
        /// The section entry, the value its Lua reads as `sys.id`, which
        /// the origin of each of the entry's tool calls also names.
        entry: String,
        /// The binding the entry's first round runs under.
        binding: ModelBinding,
        /// Each offered catalog Pack once, in the order its first tool was
        /// offered, with the tools the section offered from it into each
        /// set.
        offered: Vec<PackToolSets<ToolDescriptor>>,
    },
    /// One call to a Pack's tool: a run catalog tool, or a tool only the
    /// model sees, from the section entry's render.
    ToolCall {
        /// The tool's stable live identity.
        tool: ToolId,
        /// The tool's wire name for a model call, or its id for a script call.
        alias: String,
        /// The call's arguments.
        args: Value,
        /// Who made the call: the section and its entry, and the
        /// section's script or the model whose round asked for it.
        origin: ToolCallOrigin,
        /// The model of the round that asked for the call; `None` for a
        /// script call.
        model: Option<ModelDescriptor>,
        /// Whether a caller-driven cooperative stop leaves the call in flight,
        /// from the binding the call resolved to: the run catalog's flag for
        /// a catalog tool, and the flag the section entry's render gave a tool
        /// only the model sees. Canceling through `CancelHandle::cancel` tears
        /// down every chain and withdraws every outstanding effect, including
        /// calls with `survives_stop: true`.
        survives_stop: bool,
    },
    /// One file operation, which the caller performs with
    /// [`Access::perform`] on `access`. `asker` says who asked for it, and
    /// with that which files it works on and which answer it takes.
    Vfs {
        /// Who asked for the operation.
        asker: VfsAsker,
        /// The access the operation runs on: the chain's view of its
        /// store, or the tool call's own access.
        access: Arc<Access>,
        /// The validated operation.
        op: VfsOp,
    },
    /// One sleep of `duration`, which the Engine uses as the timeout
    /// behind a timed wait.
    Timer {
        /// How long the sleep lasts.
        duration: Duration,
    },
}

/// One value's serde wire form. Every type recorded here serializes
/// infallibly (strings, numbers, and JSON values), so the `Null` fallback
/// is unreachable in practice and stands only so the projection stays
/// total.
fn wire_value<T: Serialize>(value: &T) -> Value {
    serde_json::to_value(value).unwrap_or(Value::Null)
}

fn vfs_receipt_record(receipt: &VfsReceipt) -> Value {
    match receipt {
        VfsReceipt::Done => Value::from("Done"),
        VfsReceipt::Bytes(count) => json!({ "Bytes": count }),
        VfsReceipt::Count(count) => json!({ "Count": count }),
        VfsReceipt::Bool(flag) => json!({ "Bool": flag }),
        VfsReceipt::Stat(stat) => json!({ "Stat": wire_value(stat) }),
    }
}

impl Effect {
    /// Returns the effect's record: the same request with its live handles
    /// removed, as the JSON value that a run log stores and a replay
    /// compares. A Chat record keeps the requested settings at top level
    /// and the locally resolved options under `effective`. During playback
    /// this can be null when the current deployment is unknown or would
    /// reject the request.
    #[must_use]
    pub fn record(&self) -> Value {
        match self {
            Effect::Chat {
                binding,
                messages,
                after,
                tools,
                round,
                frozen_tools: _,
            } => {
                let invocation = binding.invocation();
                let (after, keep) = match *after {
                    Some((after, keep)) => (Some(after), keep),
                    None => (None, 0),
                };
                let kept = usize::try_from(keep).unwrap_or(usize::MAX);
                let effective = binding
                    .effective_options(chat_has_tools(messages, tools))
                    .ok();
                let messages: Vec<Value> = messages.iter().skip(kept).map(wire_value).collect();
                let tools: Vec<Cow<'_, str>> = tools
                    .iter()
                    .map(|tool| tool.effective_wire_name())
                    .collect();
                json!({
                    "Chat": {
                        "round": round.id,
                        "alias": binding.alias(),
                        "after": after,
                        "keep": keep,
                        "messages": messages,
                        "tools": tools,
                        "temperature": invocation.temperature.map(SamplingTemperature::get),
                        "max_tokens": invocation.max_tokens.map(std::num::NonZeroU32::get),
                        "thinking": invocation.thinking,
                        "effort": invocation.effort,
                        "thinking_budget": invocation.thinking_budget,
                        "effective": effective,
                    }
                })
            }
            Effect::Render {
                entry,
                binding,
                offered,
            } => {
                let offered: Vec<Value> = offered
                    .iter()
                    .map(|sets| {
                        let static_set: Vec<Cow<'_, str>> = sets
                            .static_set
                            .iter()
                            .map(ToolDescriptor::qualified_name)
                            .collect();
                        let dynamic_set: Vec<Cow<'_, str>> = sets
                            .dynamic_set
                            .iter()
                            .map(ToolDescriptor::qualified_name)
                            .collect();
                        json!({
                            "pack": sets.pack,
                            "static_set": static_set,
                            "dynamic_set": dynamic_set,
                        })
                    })
                    .collect();
                json!({
                    "Render": {
                        "alias": binding.alias(),
                        "entry": entry,
                        "offered": offered,
                    }
                })
            }
            Effect::ToolCall {
                tool,
                alias,
                args,
                origin,
                ..
            } => json!({
                "ToolCall": {
                    "tool": tool,
                    "alias": alias,
                    "args": args,
                    "origin": wire_value(origin),
                }
            }),
            Effect::Vfs { asker, op, .. } => match asker {
                VfsAsker::Lua { store } => json!({
                    "Vfs": {
                        "store": store.to_string(),
                        "op": wire_value(op),
                    }
                }),
                VfsAsker::Tool { call } => json!({
                    "Vfs": {
                        "call": call.get(),
                        "op": wire_value(op),
                    }
                }),
            },
            Effect::Timer { duration } => json!({
                "Timer": {
                    "seconds": duration.as_secs_f64(),
                }
            }),
        }
    }

    /// Returns the effect's record in the typed test form.
    #[cfg(test)]
    pub(crate) fn to_record(&self) -> EffectRecord {
        match self {
            Effect::Chat {
                binding,
                messages,
                after,
                tools,
                round,
                frozen_tools: _,
            } => {
                let invocation = binding.invocation();
                let (after, keep) = match *after {
                    Some((after, keep)) => (Some(after), keep),
                    None => (None, 0),
                };
                let kept = usize::try_from(keep).unwrap_or(usize::MAX);
                EffectRecord::Chat {
                    round: round.id,
                    alias: binding.alias().to_owned(),
                    after,
                    keep,
                    messages: messages.iter().skip(kept).map(wire_value).collect(),
                    tools: tools
                        .iter()
                        .map(|tool| tool.effective_wire_name().into_owned())
                        .collect(),
                    requested: invocation.clone(),
                    effective: Box::new(
                        binding
                            .effective_options(chat_has_tools(messages, tools))
                            .expect("every issued round has validated options"),
                    ),
                }
            }
            Effect::Render {
                entry,
                binding,
                offered,
            } => EffectRecord::Render {
                alias: binding.alias().to_owned(),
                entry: entry.clone(),
                offered: offered
                    .iter()
                    .map(|sets| {
                        let ids = |tools: &[ToolDescriptor]| {
                            tools
                                .iter()
                                .filter_map(|tool| ToolId::from_tool_info(tool).ok())
                                .collect()
                        };
                        PackToolSets::new(
                            sets.pack.clone(),
                            ids(&sets.static_set),
                            ids(&sets.dynamic_set),
                        )
                    })
                    .collect(),
            },
            Effect::ToolCall {
                tool,
                alias,
                args,
                origin,
                ..
            } => EffectRecord::ToolCall {
                tool: tool.clone(),
                alias: alias.clone(),
                args: args.clone(),
                origin: origin.clone(),
            },
            Effect::Vfs { asker, op, .. } => EffectRecord::Vfs {
                asker: asker.clone(),
                op: op.clone(),
            },
            Effect::Timer { duration } => EffectRecord::Timer {
                seconds: duration.as_secs_f64(),
            },
        }
    }
}

/// The answer to one [`Effect`], including separate answers for fatal
/// render failures and file operations requested by tools, plus
/// [`Dropped`](EffectAnswer::Dropped) for an effect the caller gave up on.
/// Every effect receives exactly one answer.
///
/// Closed on purpose, like [`Effect`]: a new answer kind arrives with a
/// new effect kind, and both break every caller's build.
#[derive(Debug)]
pub enum EffectAnswer {
    /// The model round's completion paired with the resolved dispatch model
    /// descriptor, or its failure.
    Chat(std::result::Result<(Box<InferenceResponse>, Box<ModelDescriptor>), runvil_types::Error>),
    /// Each offered Pack's rendered tools for each set, in the order the
    /// render asked.
    Render(Vec<PackToolSets<ToolDescriptor>>),
    /// Preparation or model binding failed before rendering. Ends the run
    /// without resuming Lua. A Pack declining a render uses [`Self::Dropped`].
    RenderFailed(runvil_types::Error),
    /// The tool's own output or its own failure, before the Engine applies
    /// its trust rule.
    ToolCall(std::result::Result<ToolOutput, runvil_types::Error>),
    /// The answer to a `Vfs` effect that the prompt's Lua asked for: the
    /// whole outcome of the operation on the effect's store view, or the
    /// store's own structured failure. The `store` call resumes with it.
    Vfs(std::result::Result<VfsOutcome, VfsError>),
    /// The answer to a `Vfs` effect that a tool call asked for: the
    /// receipt of the operation's outcome, or the operation's failure.
    VfsReceipt(std::result::Result<VfsReceipt, VfsError>),
    /// The timer fired.
    Timer,
    /// The caller gave up on the effect and dropped it.
    Dropped,
}

impl EffectAnswer {
    /// Returns the answer's record: the parts of its outcome that a log can
    /// hold whole, as a JSON value.
    #[must_use]
    pub fn record(&self) -> Value {
        match self {
            EffectAnswer::Chat(Ok((completion, _))) => {
                let text = completion.visible_text();
                let tool_calls: Vec<_> = completion
                    .iter_pending_calls()
                    .map(ToolCall::name)
                    .collect();
                let reply = (!text.is_empty() || tool_calls.is_empty()).then_some(text);
                json!({
                    "Chat": {
                        "Ok": {
                            "model": completion.model(),
                            "finish_reason": completion.stop_reason().as_str(),
                            "reply": reply,
                            "tool_calls": tool_calls,
                        }
                    }
                })
            }
            EffectAnswer::Chat(Err(error)) => json!({
                "Chat": {
                    "Err": {
                        "kind": error.code.tag(),
                        "message": error.prose,
                    }
                }
            }),
            EffectAnswer::Render(rendered) => json!({ "Render": wire_value(rendered) }),
            EffectAnswer::RenderFailed(error) => json!({
                "RenderFailed": { "kind": error.code.tag(), "message": error.prose }
            }),
            EffectAnswer::ToolCall(Ok(output)) => json!({
                "ToolCall": {
                    "Ok": {
                        "text": output.text(),
                        "trust": wire_value(&output.trust()),
                    }
                }
            }),
            EffectAnswer::ToolCall(Err(error)) => json!({
                "ToolCall": {
                    "Err": {
                        "kind": error.code.tag(),
                        "message": error.prose,
                    }
                }
            }),
            EffectAnswer::Vfs(Ok(outcome)) => json!({
                "Vfs": { "Ok": wire_value(outcome) }
            }),
            EffectAnswer::Vfs(Err(error)) => json!({
                "Vfs": {
                    "Err": {
                        "kind": error.tag(),
                        "message": error.to_string(),
                    }
                }
            }),
            EffectAnswer::VfsReceipt(Ok(receipt)) => json!({
                "VfsReceipt": { "Ok": vfs_receipt_record(receipt) }
            }),
            EffectAnswer::VfsReceipt(Err(error)) => json!({
                "VfsReceipt": {
                    "Err": {
                        "kind": error.tag(),
                        "message": error.to_string(),
                    }
                }
            }),
            EffectAnswer::Timer => Value::from("Timer"),
            EffectAnswer::Dropped => Value::from("Dropped"),
        }
    }

    /// Returns the answer's record in the typed test form.
    #[cfg(test)]
    pub(crate) fn to_record(&self) -> AnswerRecord {
        match self {
            EffectAnswer::Chat(result) => AnswerRecord::Chat(match result {
                Ok((completion, _)) => Ok(ChatAnswerRecord::from(completion.as_ref())),
                Err(error) => Err(FailureRecord::new(error.code.tag(), error.prose.clone())),
            }),
            EffectAnswer::Render(rendered) => AnswerRecord::Render(rendered.clone()),
            EffectAnswer::RenderFailed(error) => AnswerRecord::RenderFailed(FailureRecord::new(
                error.code.tag(),
                error.prose.clone(),
            )),
            EffectAnswer::ToolCall(result) => AnswerRecord::ToolCall(match result {
                Ok(output) => Ok(ToolAnswerRecord::new(output.text(), output.trust())),
                Err(error) => Err(FailureRecord::new(error.code.tag(), error.prose.clone())),
            }),
            EffectAnswer::Vfs(result) => AnswerRecord::Vfs(match result {
                Ok(outcome) => Ok(outcome.clone()),
                Err(error) => Err(FailureRecord::new(error.tag(), error.to_string())),
            }),
            EffectAnswer::VfsReceipt(result) => AnswerRecord::VfsReceipt(match result {
                Ok(receipt) => Ok(receipt.clone()),
                Err(error) => Err(FailureRecord::new(error.tag(), error.to_string())),
            }),
            EffectAnswer::Timer => AnswerRecord::Timer,
            EffectAnswer::Dropped => AnswerRecord::Dropped,
        }
    }
}

#[cfg(test)]
use crate::test_support::scenario_serial::{
    AnswerRecord, ChatAnswerRecord, EffectRecord, FailureRecord, ToolAnswerRecord,
};

#[cfg(test)]
impl EffectRecord {
    pub(crate) fn record(&self) -> Value {
        match self {
            EffectRecord::Chat {
                round,
                alias,
                after,
                keep,
                messages,
                tools,
                requested,
                effective,
            } => json!({
                "Chat": {
                    "round": round,
                    "alias": alias,
                    "after": after,
                    "keep": keep,
                    "messages": messages,
                    "tools": tools,
                    "temperature": requested.temperature.map(SamplingTemperature::get),
                    "max_tokens": requested.max_tokens,
                    "thinking": requested.thinking,
                    "effort": requested.effort,
                    "thinking_budget": requested.thinking_budget,
                    "effective": effective,
                }
            }),
            EffectRecord::Render {
                alias,
                entry,
                offered,
            } => json!({
                "Render": {
                    "alias": alias,
                    "entry": entry,
                    "offered": wire_value(offered),
                }
            }),
            EffectRecord::ToolCall {
                tool,
                alias,
                args,
                origin,
            } => json!({
                "ToolCall": {
                    "tool": tool,
                    "alias": alias,
                    "args": args,
                    "origin": wire_value(origin),
                }
            }),
            EffectRecord::Vfs { asker, op } => match asker {
                VfsAsker::Lua { store } => json!({
                    "Vfs": {
                        "store": store.to_string(),
                        "op": wire_value(op),
                    }
                }),
                VfsAsker::Tool { call } => json!({
                    "Vfs": {
                        "call": call.get(),
                        "op": wire_value(op),
                    }
                }),
            },
            EffectRecord::Timer { seconds } => json!({
                "Timer": {
                    "seconds": seconds,
                }
            }),
        }
    }
}

#[cfg(test)]
impl AnswerRecord {
    pub(crate) fn record(&self) -> Value {
        let err_val = |err: &FailureRecord| {
            json!({
                "kind": err.kind,
                "message": err.message,
            })
        };
        match self {
            AnswerRecord::Chat(Ok(chat)) => json!({
                "Chat": {
                    "Ok": {
                        "model": chat.model,
                        "finish_reason": chat.finish_reason,
                        "reply": chat.reply,
                        "tool_calls": chat.tool_calls,
                    }
                }
            }),
            AnswerRecord::Chat(Err(err)) => json!({ "Chat": { "Err": err_val(err) } }),
            AnswerRecord::Render(rendered) => json!({ "Render": wire_value(rendered) }),
            AnswerRecord::RenderFailed(err) => json!({ "RenderFailed": err_val(err) }),
            AnswerRecord::ToolCall(Ok(tool)) => json!({
                "ToolCall": {
                    "Ok": {
                        "text": tool.text,
                        "trust": wire_value(&tool.trust),
                    }
                }
            }),
            AnswerRecord::ToolCall(Err(err)) => json!({ "ToolCall": { "Err": err_val(err) } }),
            AnswerRecord::Vfs(Ok(outcome)) => {
                json!({ "Vfs": { "Ok": wire_value(outcome) } })
            }
            AnswerRecord::Vfs(Err(err)) => json!({ "Vfs": { "Err": err_val(err) } }),
            AnswerRecord::VfsReceipt(Ok(receipt)) => {
                json!({ "VfsReceipt": { "Ok": vfs_receipt_record(receipt) } })
            }
            AnswerRecord::VfsReceipt(Err(err)) => json!({ "VfsReceipt": { "Err": err_val(err) } }),
            AnswerRecord::Timer => Value::from("Timer"),
            AnswerRecord::Dropped => Value::from("Dropped"),
        }
    }
}

#[cfg(test)]
#[path = "run-tests.rs"]
mod tests;
