//! Test-only hooks over the scheduler's private state.
#![cfg(test)]

use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use runvil_engine_types::ids::{ChainId, TaskId};
use runvil_lua::{Answer, Request, ToolSet};
use runvil_vfs::{Origin, VfsOp};

use crate::Result;
use crate::execute::context::empty_args;
use crate::execute::run::EffectId;
use crate::section_path::{SectionIndex, SectionPos};

use super::chain::{CallDepth, ChainKind};
use super::tasks::TaskBacking;
pub(crate) use super::tasks::TaskState;
use super::{ChainIndex, Scheduler};

impl Scheduler {
    /// Shrinks the chain-count bound so a test can drive the
    /// [`start_chain`](Self::start_chain) overflow path.
    pub(crate) fn set_max_chains_for_test(&mut self, limit: usize) {
        self.chains.set_max_for_test(limit);
    }

    /// Fills every admission slot of the chain at arena index `chain` with
    /// a task it owns whose chain holds its slot but never runs or ends, so
    /// a test can leave a queued task that no slot will ever admit.
    pub(crate) fn wedge_admission_for_test(&mut self, chain: u32) {
        let (owner, _) = self
            .chains
            .iter()
            .nth(chain as usize)
            .expect("the wedged chain is in the arena");
        for _ in 0..self.chains[owner].concurrency.get() {
            let lineage = self.chains[owner]
                .next_child_id()
                .expect("the wedged chain has a child id left");
            let task = TaskId::from(lineage.clone());
            let access = self
                .run_scope()
                .expect("the run holds its scope handle")
                .spawn(
                    self.chains[owner]
                        .access()
                        .expect("the wedged chain holds its access"),
                    Origin::at("wedge", self.ctx.prompt().frontmatter().name(), 1),
                )
                .expect("the wedged chain's access forks");
            let exec = access.id();
            let child_ctx = self.ctx.with_task(task.clone(), None);
            let wedge = self
                .start_chain(
                    lineage,
                    child_ctx,
                    self.models()
                        .expect("the running chain has prepared models")
                        .assigned_default(),
                    Arc::new(access),
                    SectionPos::top(SectionIndex::FIRST),
                    ChainKind::Task { owner },
                    empty_args(),
                    CallDepth::ROOT,
                    NonZeroUsize::MIN,
                )
                .expect("the arena has room for the wedge");
            self.tasks.insert(
                task,
                TaskBacking::Chain { chain: wedge, exec },
                owner,
                "wedge".to_owned(),
                None,
            );
            let chains = &self.chains;
            self.admission.hold_for_test(wedge, owner, |c| {
                (chains[c].kind.enclosing(), chains[c].concurrency)
            });
        }
    }

    /// Orphans `effect` through the abort path a chain end, a cancel, or an
    /// abandonment takes for an effect its chain leaves in flight.
    pub(crate) fn abort_effect_for_test(&mut self, effect: EffectId) {
        self.abort_effect(effect);
    }

    /// Whether `effect` is recorded as orphaned.
    pub(crate) fn orphaned_for_test(&self, effect: EffectId) -> bool {
        self.effects.is_orphaned(effect)
    }

    /// The state of one task's entry, or `None` when no task with that id
    /// was ever started.
    pub(crate) fn task_state_for_test(&self, task: &TaskId) -> Option<TaskState> {
        self.tasks.state_of(task)
    }

    /// How many messages wait in `task`'s inbox.
    pub(crate) fn queued_for_test(&self, task: &TaskId) -> usize {
        self.inboxes.queued(task).count()
    }

    /// The tool set of the run's own prompt.
    pub(crate) fn tool_set_for_test(&self) -> &ToolSet {
        self.ctx.tool_set()
    }

    /// The model-turn counter of the run's ambient context.
    pub(crate) fn turns_for_test(&self) -> u32 {
        self.ctx.turns().load(Ordering::Relaxed)
    }

    /// The root chain's store.
    pub(crate) fn store_for_test(&self) -> runvil_vfs::Store {
        self.ctx
            .store()
            .expect("the scheduler's own state keeps the root chain's store")
            .store
            .clone()
    }

    /// The id of the store each chain still holds, in the order the
    /// chains started.
    pub(crate) fn held_stores_for_test(&self) -> Vec<String> {
        self.chains
            .iter()
            .filter_map(|(_, chain)| chain.ctx.store().ok())
            .map(|held| held.made_for.to_string())
            .collect()
    }

    /// Starts a chain over the top-level slice at `index` and returns the
    /// section name the chain reports before its first entry.
    pub(crate) fn name_before_first_entry_for_test(&mut self, index: usize) -> Result<String> {
        let id = self.start_probe_chain(index)?;
        Ok(self.chains[id].section_name().to_owned())
    }

    /// Starts a chain that has entered no section, so it holds no
    /// suspended block, and answers it through the inline path and then
    /// a wait's wake, returning what each delivery reported.
    pub(crate) fn answer_unsuspended_for_test(&mut self) -> Result<[Result<()>; 2]> {
        let id = self.start_probe_chain(0)?;
        let inline = self.answer_inline(id, Ok(Answer::Note));
        let woken = self.wake_from_wait(id, Ok(Answer::Note));
        Ok([inline, woken])
    }

    /// Delivers `Note` and then `Concurrency(1)` to the chain at arena
    /// index 0 with no resume between them.
    pub(crate) fn deliver_twice_for_test(&mut self) -> ([Result<()>; 2], bool) {
        let (id, _) = self
            .chains
            .iter()
            .next()
            .expect("the run has started a chain");
        let first = self.chains[id].deliver(Ok(Answer::Note));
        let second = self.chains[id].deliver(Ok(Answer::Concurrency(1)));
        let holds_first = matches!(
            self.chains[id]
                .entered
                .as_ref()
                .and_then(|entered| entered.running.as_ref())
                .and_then(|running| running.answer.as_ref()),
            Some(Ok(Answer::Note))
        );
        ([first, second], holds_first)
    }

    /// Ends the run's scope, then dispatches `op` again for the chain at
    /// arena index 0.
    pub(crate) fn dispatch_store_past_the_scopes_end_for_test(&mut self, op: VfsOp) -> Result<()> {
        let (id, _) = self
            .chains
            .iter()
            .next()
            .expect("the run has started a chain");
        self.end_scope();
        self.dispatch(id, Request::Store { op })
    }

    /// The lineage of each chain in `self` that still holds per-chain
    /// payloads, in start order.
    pub(crate) fn retained_chain_payloads_for_test(&self) -> Vec<String> {
        self.chains
            .iter()
            .filter(|(_, chain)| {
                !chain.var.is_null()
                    || !chain
                        .ctx
                        .args()
                        .as_object()
                        .is_some_and(serde_json::Map::is_empty)
                    || chain.selection.lock().is_ok_and(|s| s.is_some())
                    || chain.anchor.has_data_for_test()
                    || chain.seed.item.is_some()
                    || chain.seed.index.is_some()
                    || chain.walk.has_below_for_test()
                    || chain.parked.is_some()
            })
            .map(|(_, chain)| chain.lineage.to_string())
            .collect()
    }

    /// Starts a root chain over the top-level slice at `index` under a fresh
    /// access, entering no section.
    fn start_probe_chain(&mut self, index: usize) -> Result<ChainIndex> {
        let access = self
            .ctx
            .vfs()
            .acquire(Origin::at(
                "probe",
                self.ctx.prompt().frontmatter().name(),
                1,
            ))
            .map_err(|cause| crate::error::make_files_error(&cause))?;
        self.start_chain(
            ChainId::root(),
            self.ctx.clone(),
            self.models()?.assigned_default(),
            Arc::new(access),
            SectionPos::top(SectionIndex::new(index)),
            ChainKind::Root,
            empty_args(),
            CallDepth::ROOT,
            NonZeroUsize::MIN,
        )
    }
}
