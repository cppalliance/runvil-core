//! The effect table: every effect the run issued that the caller has not
//! answered yet, and the step's outgoing queue.
//!
//! Every issued effect is answered exactly once. An answer to an orphan,
//! an effect whose chain stopped waiting, is discarded. An answer for an
//! id the run never issued, or a second answer to one effect, is reported
//! to the scheduler, which fails the run loudly rather than passing it
//! silently. An effect issued in a step goes out with that step even when
//! the run's end orphaned it in the same step, because the caller still
//! owes it an answer. The step also lists the effects withdrawn since the
//! last step, in id order: every effect orphaned while the run goes on, of
//! every kind, and every outstanding effect once the run's end tears it
//! down.
//!
//! An awaited entry holds what its chain asked for, in the terms
//! `apply_answer` needs to turn the caller's raw [`EffectAnswer`] into the
//! chain's protocol [`Answer`] and emit the round's events. The effect
//! itself holds none of this: it describes the work, the continuation
//! describes what the work means to the chain.
//!
//! A file operation that an open tool call asks for is keyed under the
//! chain that awaits the call, though no chain waits on it: the chain's
//! end withdraws it with the call, and its answer resumes nothing.
//!
//! [`EffectAnswer`]: super::EffectAnswer
//! [`Answer`]: super::Answer

use std::collections::HashMap;
use std::sync::Arc;

use runvil_engine_types::ids::{Provenance, TaskId};
use runvil_lua::{ScriptReport, ToolBinding};
use runvil_types::{
    Error, ErrorCode, InferenceRound, InferenceRoundId, InferenceRoundOrigin, ModelBinding,
};
use runvil_vfs::{Access, ExecId, VfsOp};

use super::{ChainIndex, Scheduler};
use crate::execute::run::{Effect, EffectId, IssuedEffect, VfsAsker};
use crate::execute::{LiveWork, PreparedEffect};

/// Which store operation a chain yielded, stored in [`Continuation::Vfs`]
/// without cloning the operation's paths or byte buffers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum StoreOp {
    Write,
    Append,
    Read,
    ReadNumbered,
    StrReplace,
    Delete,
    Glob,
    Exists,
    Other,
}

impl StoreOp {
    /// Classifies `op` by variant alone so the continuation never clones its
    /// payload.
    pub(super) fn from_op(op: &VfsOp) -> Self {
        match op {
            VfsOp::Write { .. } => Self::Write,
            VfsOp::Append { .. } => Self::Append,
            VfsOp::Read { .. } => Self::Read,
            VfsOp::ReadNumbered { .. } => Self::ReadNumbered,
            VfsOp::StrReplace { .. } => Self::StrReplace,
            VfsOp::Delete { .. } => Self::Delete,
            VfsOp::Glob { .. } => Self::Glob,
            VfsOp::Exists { .. } => Self::Exists,
            VfsOp::Stat { .. }
            | VfsOp::List { .. }
            | VfsOp::ReadRange { .. }
            | VfsOp::Mkdir { .. }
            | VfsOp::Remove { .. }
            | VfsOp::Rename { .. }
            | VfsOp::Copy { .. } => Self::Other,
        }
    }
}

/// The driver-side half of one issued leaf effect: how its answer resumes
/// the chain awaiting it.
#[derive(Debug)]
pub(super) enum Continuation {
    /// A nested `models.infer`: the completion becomes the round's text,
    /// reported through `report_model_turn` with `origin = infer`. The
    /// round's id waits here for the answer, whose events it stamps, beside
    /// an optional debug request summary captured only when debug reporting
    /// is enabled so failed rounds still emit `Event::Request`.
    Infer {
        round: InferenceRoundId,
        debug_request: Option<Box<serde_json::Value>>,
    },
    /// A `chat` round: the completion is classified against the frozen
    /// sets of the section the chain is parked in and reported as one
    /// model turn. The round's id waits here for the answer, whose events
    /// it stamps, beside an optional debug request summary captured only
    /// when debug reporting is enabled so failed and empty-reply rounds
    /// still emit `Event::Request`.
    Chat {
        round: InferenceRoundId,
        debug_request: Option<Box<serde_json::Value>>,
        // A pending round can be redirected before the provider reports overflow.
        input_limit: Option<u32>,
    },
    /// The render a section entry's first `chat` round issued: the
    /// rendered tools are merged into the entry's frozen sets, with the
    /// offers and the list read back from the parked frame, and the round
    /// is then dispatched under the binding held here. Only the binding
    /// waits here, because a handle round's binding exists nowhere in VM
    /// state, and resolving the section's model again could pick a
    /// default another chain set meanwhile.
    Render(Box<ModelBinding>),
    /// A bound tool call: the tool's own output goes through the shared
    /// dispatch body (counts already taken at dispatch, then the
    /// succeeded/failed event, the trust rule, and the `ToolResult`).
    ToolCall(ToolCallContinuation),
    /// A [`Vfs`](Effect::Vfs) effect the chain's Lua asked for: the
    /// operation kind the chain yielded, from which the answer's
    /// succeeded/failed observation, its failure's model-facing message,
    /// and its determinism classification render under the
    /// call surface the author used.
    Vfs(StoreOp),
    /// A [`Vfs`](Effect::Vfs) effect an open tool call asked for: its
    /// answer resumes no chain and reports nothing, because the caller
    /// hands the outcome to the tool, whose call the chain still awaits.
    ToolVfs,
    /// The internal timer behind a timed wait, naming the timer's task: the
    /// firing completes that task's entry and wakes its waiting owner; no
    /// chain resumes.
    Timer(TaskId),
}

/// What a bound `tool_call`'s answer is applied with: the binding the call
/// resolved to (its alias, output kind, and trust rules), the coordinates
/// the `ToolResult` reports under, the call's site, and the call's
/// access, whose identity the answer joins.
#[derive(Debug)]
pub(super) struct ToolCallContinuation {
    /// The binding the alias resolved to at dispatch.
    pub(super) binding: ToolBinding,
    /// The turn the call fired in.
    pub(super) report: ScriptReport,
    /// Who asked for the call, and where its answer goes.
    pub(super) site: CallSite,
    /// The call's own access, forked from the chain's at dispatch. Each
    /// file operation the tool asks for is issued with it. The answer, or
    /// the call's abort, ends its identity and joins it back into the
    /// chain.
    pub(super) access: Arc<Access>,
    /// Whether the tool's descriptor permits mutating file operations.
    pub(super) changes_files: bool,
}

impl ToolCallContinuation {
    /// The call's own identity, which its answer or its abort ends.
    pub(super) fn exec(&self) -> ExecId {
        self.access.id()
    }
}

/// Who asked for one tool call, and where its answer goes. Only a
/// model-issued call carries a call id, and only a batched one a slot.
#[derive(Debug)]
pub(super) enum CallSite {
    /// A script's `tools.call`, under the turn counter at dispatch. The
    /// answer resumes the chain directly, classified by the binding's
    /// declared output kind, and reports under no call id.
    Script,
    /// A model-issued call sent alone, under the turn of the round that
    /// requested it. The answer resumes the chain directly as content
    /// under the model's call id.
    Model { call_id: String, turn: u32 },
    /// A model-issued call sent in a `tool_calls` batch, under the round's
    /// turn. The answer fills `slot` of the batch the chain is parked on.
    Batch {
        call_id: String,
        turn: u32,
        slot: usize,
    },
}

impl CallSite {
    /// The model's call id, or `None` for a script call.
    pub(super) fn call_id(&self) -> Option<&str> {
        match self {
            Self::Script => None,
            Self::Model { call_id, .. } | Self::Batch { call_id, .. } => Some(call_id.as_str()),
        }
    }

    /// The turn of the round that requested a model-issued call, or
    /// `None` for a script call.
    pub(super) fn turn(&self) -> Option<u32> {
        match self {
            Self::Script => None,
            Self::Model { turn, .. } | Self::Batch { turn, .. } => Some(*turn),
        }
    }
}

/// An awaited effect's entry: the chain awaiting it and how its answer
/// resumes that chain.
#[derive(Debug)]
pub(super) struct Pending {
    /// The awaiting chain: for a timer, the owner whose wait the timer
    /// serves, which need not be suspended.
    pub(super) chain: ChainIndex,
    /// How the answer is applied.
    pub(super) resume: Continuation,
}

/// What an answer finds in the table on arrival.
#[derive(Debug)]
pub(super) enum Arrival {
    /// A chain awaits the answer: its entry, taken out of the table.
    Awaited(Pending),
    /// The chain stopped waiting before the caller answered, so the answer
    /// is discarded.
    Orphaned,
    /// The run never issued the id, or its answer already arrived.
    Unknown,
}

/// What a file request finds of the effect it names as its tool call.
#[derive(Debug)]
pub(super) enum Asking {
    /// A chain awaits the tool call: that chain, the call's access, and
    /// whether the tool declares `changes_files`.
    Awaited(ChainIndex, Arc<Access>, bool),
    /// The chain stopped waiting on the effect, so the request is
    /// discarded. The entry keeps no kind, so the effect may be one that
    /// was no tool call.
    Orphaned,
    /// The id names no outstanding tool call: the run never issued it,
    /// its answer already arrived, or a chain awaits it as an effect of
    /// another kind.
    NotACall,
}

/// The effect table and the step's outgoing queue.
#[derive(Default)]
pub(super) struct EffectTable {
    /// All effects from this table share one run-local identity.
    issuer: Arc<()>,
    /// One entry per issued effect the caller has not answered yet, keyed
    /// by the effect's id: `Some(pending)` while its chain waits, and
    /// `None` once the chain stopped waiting (orphaned). An entry leaves
    /// when its answer arrives.
    outstanding: HashMap<EffectId, Option<Pending>>,
    /// The effects issued since the step began, in issue order, each with
    /// the provenance of the task that built it; the step returns them.
    issued: Vec<IssuedEffect>,
    /// Effects withdrawn since the last step, drained into
    /// `Step::Pending`.
    withdrawn: Vec<EffectId>,
    /// The next effect id: a run-wide counter, so every effect the run
    /// issues has a distinct in-flight handle.
    next_effect: u64,
    /// The next round id: a run-wide counter numbering the model rounds
    /// in dispatch order, chat and nested-infer rounds alike.
    next_round: u64,
}

impl EffectTable {
    /// Issues one leaf effect for `chain` under `provenance`: allocates its
    /// id, queues it for the step's return, and records `chain` awaiting it
    /// with `resume`, the rule its answer is applied by.
    pub(super) fn issue(
        &mut self,
        chain: ChainIndex,
        provenance: Provenance,
        effect: Effect,
        resume: Continuation,
    ) -> EffectId {
        // Replay depends on numbering effects in issue order, before asynchronous work can finish out of order.
        let id = EffectId(self.next_effect);
        self.next_effect += 1;
        self.issued.push(IssuedEffect {
            id,
            provenance,
            effect,
            issuer: Arc::clone(&self.issuer),
        });
        self.outstanding.insert(id, Some(Pending { chain, resume }));
        id
    }

    /// Numbers the model round about to be issued with `origin`: the run's
    /// next round id, in dispatch order.
    pub(super) fn number_round(&mut self, origin: InferenceRoundOrigin) -> InferenceRound {
        let id = InferenceRoundId::new(self.next_round);
        self.next_round += 1;
        InferenceRound { id, origin }
    }

    /// Takes `id`'s entry out of the table as its answer arrives.
    pub(super) fn arrive(&mut self, id: EffectId) -> Arrival {
        match self.outstanding.remove(&id) {
            Some(Some(pending)) => Arrival::Awaited(pending),
            Some(None) => Arrival::Orphaned,
            None => Arrival::Unknown,
        }
    }

    /// What a file request finds of `call`, the effect it names as its
    /// tool call, which stays in the table.
    pub(super) fn asking(&self, call: EffectId) -> Asking {
        match self.outstanding.get(&call) {
            Some(Some(Pending {
                chain,
                resume: Continuation::ToolCall(held),
            })) => Asking::Awaited(*chain, Arc::clone(&held.access), held.changes_files),
            Some(None) => Asking::Orphaned,
            Some(Some(_)) | None => Asking::NotACall,
        }
    }

    /// Orphans `id`, whose chain stopped waiting, and lists it as
    /// withdrawn: the caller still owes the answer, which is discarded on
    /// arrival. Only a tool call has an identity to end, so only a tool
    /// call returns its chain and identity; a `chat` round, an `infer`, a
    /// render, a file operation, and a timer return `None`. An id with no
    /// entry stays unknown, so an answer for it still fails loudly, and an
    /// orphan stays as it is.
    pub(super) fn orphan(&mut self, id: EffectId) -> Option<(ChainIndex, ExecId)> {
        let entry = self.outstanding.get_mut(&id)?;
        let Pending { chain, resume } = entry.take()?;
        self.withdrawn.push(id);
        match resume {
            Continuation::ToolCall(call) => Some((chain, call.exec())),
            Continuation::Infer { .. }
            | Continuation::Chat { .. }
            | Continuation::Render(_)
            | Continuation::Vfs(_)
            | Continuation::ToolVfs
            | Continuation::Timer(_) => None,
        }
    }

    /// Orphans every awaited effect at the run's teardown and withdraws
    /// every outstanding effect, the earlier orphans included, so the
    /// caller may drop all it holds. No identity is returned, because
    /// those end when the run's scope closes.
    pub(super) fn orphan_all(&mut self) {
        self.withdrawn.clear();
        for (id, entry) in &mut self.outstanding {
            *entry = None;
            self.withdrawn.push(*id);
        }
    }

    /// The effects `chain` awaits, in issue order.
    pub(super) fn awaited_by(&self, chain: ChainIndex) -> Vec<EffectId> {
        let mut effects: Vec<EffectId> = self
            .outstanding
            .iter()
            .filter(|(_, entry)| matches!(entry, Some(pending) if pending.chain == chain))
            .map(|(effect, _)| *effect)
            .collect();
        effects.sort_unstable();
        effects
    }

    /// Each live chat with the chain waiting for it, in table traversal order.
    pub(super) fn awaited_chats(&self) -> impl Iterator<Item = (ChainIndex, EffectId)> + '_ {
        self.outstanding
            .iter()
            .filter_map(|(id, entry)| match entry {
                Some(Pending {
                    chain,
                    resume: Continuation::Chat { .. },
                }) => Some((*chain, *id)),
                _ => None,
            })
    }

    /// Whether any chain awaits an effect's answer.
    pub(super) fn has_awaited(&self) -> bool {
        self.outstanding.iter().any(|(_, entry)| entry.is_some())
    }

    /// Whether every issued effect has had its answer, the orphans'
    /// included.
    pub(super) fn all_answered(&self) -> bool {
        self.outstanding.is_empty()
    }

    /// Takes the step's outgoing queue: the effects issued since the step
    /// began, in issue order, and the effects withdrawn since the last
    /// step that still owe their answer, in id order.
    pub(super) fn take_step(&mut self) -> (Vec<IssuedEffect>, Vec<EffectId>) {
        let issued = std::mem::take(&mut self.issued);
        let mut withdrawn = std::mem::take(&mut self.withdrawn);
        withdrawn.retain(|id| self.outstanding.contains_key(id));
        withdrawn.sort_unstable();
        (issued, withdrawn)
    }

    /// Whether `id` is recorded as orphaned.
    #[cfg(test)]
    pub(super) fn is_orphaned(&self, id: EffectId) -> bool {
        matches!(self.outstanding.get(&id), Some(None))
    }
}

impl Scheduler {
    /// Preparation borrows the continuation. Only an answer consumes it.
    pub(in crate::execute) fn prepare_live(
        &self,
        issued: IssuedEffect,
    ) -> crate::Result<PreparedEffect> {
        let id = issued.id;
        let invalid =
            |reason| Error::from_text(ErrorCode::InvalidValue, format!("effect {id} {reason}"));
        if !Arc::ptr_eq(&issued.issuer, &self.effects.issuer) {
            return Err(invalid("belongs to another run"));
        }
        let pending = match self.effects.outstanding.get(&id) {
            Some(Some(pending)) => pending,
            Some(None) => return Err(invalid("was withdrawn")),
            None => return Err(invalid("is not outstanding")),
        };
        let work = match (issued.effect, &pending.resume) {
            (
                Effect::Chat {
                    binding,
                    messages,
                    tools,
                    round,
                    ..
                },
                continuation,
            ) if matches!((round.origin, continuation),
                (InferenceRoundOrigin::Infer, Continuation::Infer { round: expected, .. })
                | (InferenceRoundOrigin::Chat, Continuation::Chat { round: expected, .. })
                if *expected == round.id
            ) =>
            {
                self.live_chat(pending.chain, &binding, messages, &tools, round)
            }
            (
                Effect::Render {
                    binding,
                    entry,
                    offered,
                },
                Continuation::Render(_),
            ) => self.live_render(pending.chain, &binding, entry, offered),
            (
                Effect::ToolCall {
                    tool,
                    alias,
                    args,
                    origin,
                    model,
                    survives_stop,
                },
                Continuation::ToolCall(_),
            ) => LiveWork::ToolCall {
                tool,
                alias,
                args,
                origin,
                model,
                survives_stop,
            },
            (
                Effect::Vfs {
                    asker: asker @ VfsAsker::Lua { .. },
                    access,
                    op,
                },
                Continuation::Vfs(_),
            )
            | (
                Effect::Vfs {
                    asker: asker @ VfsAsker::Tool { .. },
                    access,
                    op,
                },
                Continuation::ToolVfs,
            ) => LiveWork::Vfs { asker, access, op },
            (Effect::Timer { duration }, Continuation::Timer(_)) => LiveWork::Timer { duration },
            _ => return Err(invalid("does not match its waiting continuation")),
        };
        Ok(PreparedEffect {
            id,
            provenance: issued.provenance,
            work,
        })
    }
}

#[cfg(test)]
mod tests {
    //! Tests for the effect table alone, one rule each.

    use std::sync::Arc;
    use std::time::Duration;

    use runvil_engine_types::ids::{ChainId, Provenance, TaskId};
    use runvil_lua::{ScriptReport, ToolBinding};
    use runvil_types::{InferenceRoundId, ToolId};
    use runvil_vfs::{ExecId, Origin, VfsRef};
    use serde_json::json;

    use super::super::ChainIndex;
    use super::{Arrival, Asking, CallSite, Continuation, EffectTable, ToolCallContinuation};
    use crate::execute::run::{Effect, EffectId};

    fn chain(raw: u32) -> ChainIndex {
        ChainIndex::for_test(raw)
    }

    fn provenance() -> Provenance {
        Provenance::new(TaskId::from(ChainId::root()), 0)
    }

    fn timer() -> Effect {
        Effect::Timer {
            duration: Duration::from_secs(1),
        }
    }

    /// Issues a timer for `chain`: the simplest effect to build.
    fn issue_timer(table: &mut EffectTable, chain: ChainIndex) -> EffectId {
        table.issue(
            chain,
            provenance(),
            timer(),
            Continuation::Timer(TaskId::from(ChainId::root().child(0))),
        )
    }

    /// Issues a `chat` round for `chain`. The table reads only the
    /// continuation, so the effect itself is a timer's.
    fn issue_round(table: &mut EffectTable, chain: ChainIndex) -> EffectId {
        table.issue(
            chain,
            provenance(),
            timer(),
            Continuation::Chat {
                round: InferenceRoundId::new(0),
                debug_request: None,
                input_limit: None,
            },
        )
    }

    /// Issues a script tool call for `chain` under a fresh identity and returns
    /// the effect's id with that identity.
    fn issue_tool_call(table: &mut EffectTable, chain: ChainIndex) -> (EffectId, ExecId) {
        let access = VfsRef::default()
            .acquire(Origin::new("effects-test"))
            .expect("the default backend acquires");
        let exec = access.id();
        let tool = ToolId::parse("example/test/echo").expect("a fixture id is a tool id");
        let info = tool
            .clone()
            .into_tool_info("echo", json!({ "type": "object" }));
        let binding = ToolBinding::new("echo", tool, Arc::new(info));
        let resume = Continuation::ToolCall(ToolCallContinuation {
            binding,
            report: ScriptReport { turn: 0 },
            site: CallSite::Script,
            access: Arc::new(access),
            changes_files: false,
        });
        (table.issue(chain, provenance(), timer(), resume), exec)
    }

    #[test]
    fn effect_table_matches_the_shared_lean_trace() {
        fn id(raw: &str) -> EffectId {
            EffectId(raw.parse().expect("a numeric effect id in the trace"))
        }

        fn ids(raw: &str) -> Vec<EffectId> {
            if raw == "-" {
                Vec::new()
            } else {
                raw.split(',').map(id).collect()
            }
        }

        let mut table = EffectTable::default();
        let trace = include_str!(concat!(
            "../../../../../lean/Runvil/crates-engine/",
            "runvil-runtime/src/execute/scheduler/effects/traces.txt"
        ));
        assert!(!trace.is_empty());
        for (index, line) in trace.lines().enumerate() {
            let at = format!("traces.txt line {} ({line})", index + 1);
            match line.split_ascii_whitespace().collect::<Vec<_>>().as_slice() {
                ["issue", expected] => {
                    assert_eq!(issue_timer(&mut table, chain(0)), id(expected), "{at}");
                }
                ["orphan", effect] => {
                    table.orphan(id(effect));
                }
                ["orphan_all"] => table.orphan_all(),
                ["arrive", effect, expected] => {
                    let actual = match table.arrive(id(effect)) {
                        Arrival::Awaited(_) => "awaited",
                        Arrival::Orphaned => "orphaned",
                        Arrival::Unknown => "unknown",
                    };
                    assert_eq!(actual, *expected, "{at}");
                }
                ["step", issued, withdrawn, answered] => {
                    let (batch, removed) = table.take_step();
                    let sent: Vec<_> = batch.into_iter().map(|effect| effect.id).collect();
                    assert_eq!(sent, ids(issued), "{at}");
                    assert_eq!(removed, ids(withdrawn), "{at}");
                    assert_eq!(table.all_answered().to_string(), *answered, "{at}");
                }
                _ => panic!("invalid effect trace at {at}"),
            }
        }
    }

    #[test]
    fn a_file_request_finds_an_awaited_tool_call_with_its_chain_and_its_access() {
        let mut table = EffectTable::default();
        let (call, exec) = issue_tool_call(&mut table, chain(4));
        let Asking::Awaited(awaiting, access, changes_files) = table.asking(call) else {
            panic!("the call is awaited");
        };
        assert_eq!(awaiting, chain(4));
        assert_eq!(access.id(), exec, "the access is the call's own");
        assert!(!changes_files);
        assert!(
            matches!(table.arrive(call), Arrival::Awaited(_)),
            "the lookup left the call in the table"
        );
    }

    #[test]
    fn a_file_request_finds_no_call_in_an_orphan_another_kind_or_an_unknown_id() {
        let mut table = EffectTable::default();
        let (orphan, _) = issue_tool_call(&mut table, chain(0));
        table.orphan(orphan);
        assert!(matches!(table.asking(orphan), Asking::Orphaned));
        let withdrawn_round = issue_round(&mut table, chain(0));
        table.orphan(withdrawn_round);
        assert!(
            matches!(table.asking(withdrawn_round), Asking::Orphaned),
            "a withdrawn effect keeps no kind, so one that was no tool call reads as one that was"
        );
        let round = issue_round(&mut table, chain(0));
        assert!(
            matches!(table.asking(round), Asking::NotACall),
            "a model round is no tool call"
        );
        let file = table.issue(chain(0), provenance(), timer(), Continuation::ToolVfs);
        assert!(
            matches!(table.asking(file), Asking::NotACall),
            "a tool's file operation is no tool call"
        );
        let (answered, _) = issue_tool_call(&mut table, chain(0));
        assert!(matches!(table.arrive(answered), Arrival::Awaited(_)));
        assert!(
            matches!(table.asking(answered), Asking::NotACall),
            "an answered call is gone"
        );
        assert!(matches!(table.asking(EffectId(99)), Asking::NotACall));
    }

    #[test]
    fn a_tools_file_operation_is_awaited_by_the_calls_chain_and_orphans_with_no_identity() {
        let mut table = EffectTable::default();
        let (call, _) = issue_tool_call(&mut table, chain(2));
        let file = table.issue(chain(2), provenance(), timer(), Continuation::ToolVfs);
        assert_eq!(table.awaited_by(chain(2)), [call, file]);
        assert_eq!(table.orphan(file), None, "it has no identity of its own");
        let (_, withdrawn) = table.take_step();
        assert_eq!(withdrawn, [file]);
    }

    #[test]
    fn an_issued_effect_is_awaited_until_its_one_answer_arrives() {
        let mut table = EffectTable::default();
        let effect = issue_timer(&mut table, chain(3));
        assert!(table.has_awaited());
        assert!(!table.all_answered());
        let Arrival::Awaited(pending) = table.arrive(effect) else {
            panic!("the first answer finds its chain awaiting it");
        };
        assert_eq!(pending.chain, chain(3));
        assert!(matches!(pending.resume, Continuation::Timer(_)));
        assert!(!table.has_awaited());
        assert!(table.all_answered());
    }

    #[test]
    fn an_orphans_answer_is_discarded_on_arrival() {
        let mut table = EffectTable::default();
        let effect = issue_timer(&mut table, chain(0));
        assert_eq!(table.orphan(effect), None, "a timer has no call identity");
        assert!(!table.has_awaited(), "no chain awaits an orphan");
        assert!(
            !table.all_answered(),
            "the caller still owes the orphan's answer"
        );
        assert!(matches!(table.arrive(effect), Arrival::Orphaned));
        assert!(table.all_answered());
    }

    #[test]
    fn an_unknown_id_and_a_second_answer_are_reported() {
        let mut table = EffectTable::default();
        assert!(
            matches!(table.arrive(EffectId(7)), Arrival::Unknown),
            "the table never issued 7"
        );
        let answered = issue_timer(&mut table, chain(0));
        assert!(matches!(table.arrive(answered), Arrival::Awaited(_)));
        assert!(matches!(table.arrive(answered), Arrival::Unknown));
        let orphan = issue_timer(&mut table, chain(0));
        table.orphan(orphan);
        assert!(matches!(table.arrive(orphan), Arrival::Orphaned));
        assert!(
            matches!(table.arrive(orphan), Arrival::Unknown),
            "an orphan takes one answer too"
        );
    }

    #[test]
    fn orphaning_an_id_that_is_not_outstanding_records_nothing() {
        let mut table = EffectTable::default();
        let (answered, _) = issue_tool_call(&mut table, chain(0));
        assert!(matches!(table.arrive(answered), Arrival::Awaited(_)));
        assert_eq!(table.orphan(answered), None);
        assert_eq!(table.orphan(EffectId(9)), None);
        let (_, withdrawn) = table.take_step();
        assert!(withdrawn.is_empty(), "{withdrawn:?}");
        assert!(
            matches!(table.arrive(answered), Arrival::Unknown),
            "orphaning an answered id leaves it unknown"
        );
        assert!(matches!(table.arrive(EffectId(9)), Arrival::Unknown));
    }

    #[test]
    fn every_orphaned_effect_is_withdrawn_in_id_order() {
        let mut table = EffectTable::default();
        let timer = issue_timer(&mut table, chain(0));
        let (first, first_exec) = issue_tool_call(&mut table, chain(1));
        let round = issue_round(&mut table, chain(2));
        let (second, second_exec) = issue_tool_call(&mut table, chain(1));
        assert_eq!(table.orphan(second), Some((chain(1), second_exec)));
        assert_eq!(table.orphan(round), None, "a round has no call identity");
        assert_eq!(table.orphan(timer), None, "a timer has no call identity");
        assert_eq!(table.orphan(first), Some((chain(1), first_exec)));
        let (_, withdrawn) = table.take_step();
        assert_eq!(
            withdrawn,
            [timer, first, round, second],
            "the timer and the round are withdrawn beside the calls"
        );
        assert_eq!(
            table.orphan(round),
            None,
            "an orphan orphaned again stays as it is"
        );
        let (_, withdrawn) = table.take_step();
        assert!(
            withdrawn.is_empty(),
            "a step lists only the effects orphaned since the last one: {withdrawn:?}"
        );
    }

    #[test]
    fn an_effect_orphaned_in_its_own_step_still_goes_out_with_that_step() {
        let mut table = EffectTable::default();
        let effect = issue_timer(&mut table, chain(0));
        table.orphan_all();
        let (issued, _) = table.take_step();
        let ids: Vec<EffectId> = issued.iter().map(|issued| issued.id).collect();
        assert_eq!(ids, [effect], "the caller still owes this effect an answer");
        let (issued, _) = table.take_step();
        assert!(issued.is_empty(), "an effect goes out with one step only");
    }

    #[test]
    fn teardown_orphans_every_awaited_effect_and_withdraws_every_outstanding_one() {
        let mut table = EffectTable::default();
        let earlier = issue_timer(&mut table, chain(2));
        let (call, _) = issue_tool_call(&mut table, chain(0));
        let timer = issue_timer(&mut table, chain(1));
        let answered = issue_timer(&mut table, chain(1));
        assert_eq!(table.orphan(earlier), None);
        assert!(matches!(table.arrive(answered), Arrival::Awaited(_)));
        table.orphan(call);
        table.orphan_all();
        let (_, withdrawn) = table.take_step();
        assert_eq!(
            withdrawn,
            [earlier, call, timer],
            "every effect still owed an answer, an earlier orphan included, once each, in id order"
        );
        assert!(!table.has_awaited());
        assert!(matches!(table.arrive(earlier), Arrival::Orphaned));
        assert!(matches!(table.arrive(call), Arrival::Orphaned));
        assert!(matches!(table.arrive(timer), Arrival::Orphaned));
        assert!(table.all_answered());
    }

    #[test]
    fn a_step_lists_no_withdrawal_already_answered() {
        let mut table = EffectTable::default();
        let (answered, _) = issue_tool_call(&mut table, chain(0));
        let (owed, _) = issue_tool_call(&mut table, chain(0));
        table.orphan(answered);
        table.orphan(owed);
        assert!(matches!(table.arrive(answered), Arrival::Orphaned));
        let (_, withdrawn) = table.take_step();
        assert_eq!(withdrawn, [owed], "the caller already answered {answered}");
    }

    #[test]
    fn awaited_chats_yields_only_unanswered_live_rounds() {
        let mut table = EffectTable::default();
        let first = issue_round(&mut table, chain(2));
        issue_timer(&mut table, chain(0));
        let orphan = issue_round(&mut table, chain(1));
        let second = issue_round(&mut table, chain(3));
        table.orphan(orphan);
        let mut chats: Vec<_> = table.awaited_chats().collect();
        chats.sort_unstable_by_key(|(id, _)| id.index());
        assert_eq!(chats, [(chain(2), first), (chain(3), second)]);
        assert!(matches!(table.arrive(first), Arrival::Awaited(_)));
        assert!(table.awaited_chats().eq([(chain(3), second)]));
    }

    #[test]
    fn awaited_by_lists_one_chains_awaited_effects_in_issue_order() {
        let mut table = EffectTable::default();
        let mut expected = Vec::new();
        for _ in 0..16 {
            expected.push(issue_timer(&mut table, chain(0)));
            issue_timer(&mut table, chain(1));
        }
        let orphan = expected.remove(3);
        table.orphan(orphan);
        assert_eq!(table.awaited_by(chain(0)), expected);
    }
}
