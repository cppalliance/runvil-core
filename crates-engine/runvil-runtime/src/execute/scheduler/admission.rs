//! Task admission: the slots a task chain takes at its owner and every
//! enclosing ancestor before it runs, and gives back while it waits.

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet, VecDeque};
use std::num::NonZeroUsize;

use runvil_engine_types::event::Event;
use runvil_lua::{Answer, Blocked};

use super::chain::{ChainArena, ChainKind, Parked};
use super::tasks::TaskArena;
use super::{ChainIndex, Scheduler};
use crate::{Result, error};

/// A queued task chain's spawn record, held from spawn until its
/// admission.
#[derive(Debug)]
pub(super) struct SpawnRecord {
    /// Whether `opts.args` gave the chain its own `args`.
    pub(super) has_own_args: bool,
    /// The spawner's section at spawn, reported as the start event's
    /// section.
    pub(super) section: String,
}

/// One chain an admission pass admitted, for the scheduler to apply.
#[derive(Debug)]
enum Admit {
    /// A chain parked on a task wait or an inbox wait took its slots back.
    Resumed(ChainIndex),
    /// A queued task chain took its slots for the first time, with the
    /// spawn record its start event reports.
    Started(ChainIndex, SpawnRecord),
}

/// A read-only view of the chain tree, as admission reads it.
#[derive(Clone, Copy)]
pub(super) struct ChainTree<'a> {
    /// The chain arena.
    pub(super) chains: &'a ChainArena,
    /// The task arena, which records each task chain's owner.
    pub(super) tasks: &'a TaskArena,
}

impl ChainTree<'_> {
    /// What kind of chain `id` is.
    fn kind(&self, id: ChainIndex) -> &ChainKind {
        &self.chains[id].kind
    }

    /// The most tasks `id` may have admitted at once.
    pub(super) fn limit(&self, id: ChainIndex) -> NonZeroUsize {
        self.chains[id].concurrency
    }

    /// The call parent blocked on `id`, when it is a `call` child.
    fn call_parent(&self, id: ChainIndex) -> Option<ChainIndex> {
        self.chains[id].kind.parent()
    }

    /// The chain enclosing `id` in the task tree.
    pub(super) fn enclosing(&self, id: ChainIndex) -> Option<ChainIndex> {
        let chain = &self.chains[id];
        match chain.kind {
            ChainKind::Task => self.tasks.owner_of(&chain.task),
            ChainKind::Call { parent } => Some(parent),
            ChainKind::Root => None,
        }
    }

    /// The chains a slot the task chain `id` holds counts against: its
    /// owner and every enclosing ancestor.
    fn ancestors(&self, id: ChainIndex) -> impl Iterator<Item = ChainIndex> + '_ {
        std::iter::successors(self.enclosing(id), |at| self.enclosing(*at))
    }

    /// Counts one slot the task chain `id` holds into `used`, at its owner
    /// and every enclosing ancestor.
    fn count_slot(&self, used: &mut [usize], id: ChainIndex) {
        for ancestor in self.ancestors(id) {
            used[ancestor.index()] += 1;
        }
    }

    /// Whether `id` can take its slots with the slots `used`: a free slot at
    /// its owner and at every enclosing ancestor.
    fn can_admit(&self, used: &[usize], id: ChainIndex) -> bool {
        self.ancestors(id)
            .all(|ancestor| used[ancestor.index()] < self.limit(ancestor).get())
    }
}

/// The run's admission state: the chains waiting for slots and the chains
/// holding them.
#[derive(Debug, Default)]
pub(super) struct Admission {
    /// Chains parked on a task wait or an inbox wait that gave their
    /// admission slots back, waiting to take them again.
    resuming: VecDeque<ChainIndex>,
    /// Freshly spawned task chains waiting for admission, in spawn order.
    spawned: VecDeque<(ChainIndex, SpawnRecord)>,
    /// The task chains holding their admission slots now.
    holding: HashSet<ChainIndex>,
    /// Each call chain parked on a task wait or an inbox wait that gave
    /// back its nearest holding ancestor's slots, with that ancestor.
    gave_back: HashMap<ChainIndex, ChainIndex>,
}

impl Admission {
    /// Queues the freshly spawned task chain `id` with its spawn record.
    pub(super) fn enqueue_spawn(&mut self, id: ChainIndex, record: SpawnRecord) {
        self.spawned.push_back((id, record));
    }

    /// Whether `id` is a spawn waiting for its first admission.
    pub(super) fn is_queued(&self, id: ChainIndex) -> bool {
        self.spawned.iter().any(|(queued, _)| *queued == id)
    }

    /// Plans one admission pass over every queued chain that can take a
    /// slot now.
    fn plan(&mut self, tree: &ChainTree<'_>) -> Result<Vec<Admit>> {
        if self.resuming.is_empty() && self.spawned.is_empty() {
            return Ok(Vec::new());
        }
        let mut used = vec![0; tree.chains.len()];
        for &holder in &self.holding {
            tree.count_slot(&mut used, holder);
        }
        let mut resumed: Vec<(ChainIndex, ChainIndex)> = Vec::new();
        let mut kept_resuming: VecDeque<ChainIndex> = VecDeque::new();
        for &id in &self.resuming {
            let holder = self.gave_back.get(&id).copied().unwrap_or(id);
            if !tree.can_admit(&used, holder) {
                kept_resuming.push_back(id);
                continue;
            }
            if !matches!(tree.kind(holder), ChainKind::Task) || self.is_queued(holder) {
                return Err(error::make_internal_error(
                    "a resumed chain's slots belong to an admitted task",
                ));
            }
            tree.count_slot(&mut used, holder);
            resumed.push((id, holder));
        }
        let mut started_order: Vec<usize> = Vec::new();
        if !self.spawned.is_empty() {
            let mut ranked: Vec<(Reverse<usize>, usize)> = self
                .spawned
                .iter()
                .enumerate()
                .map(|(queue_index, (id, _))| (Reverse(tree.ancestors(*id).count()), queue_index))
                .collect();
            ranked.sort_unstable();
            for (_, queue_index) in ranked {
                let id = self.spawned[queue_index].0;
                if !tree.can_admit(&used, id) {
                    continue;
                }
                if !matches!(tree.kind(id), ChainKind::Task) {
                    return Err(error::make_internal_error("a queued chain backs a task"));
                }
                tree.count_slot(&mut used, id);
                started_order.push(queue_index);
            }
        }
        if resumed.is_empty() && started_order.is_empty() {
            return Ok(Vec::new());
        }
        let mut admitted = Vec::with_capacity(resumed.len() + started_order.len());
        for (id, holder) in resumed {
            self.holding.insert(holder);
            self.gave_back.remove(&id);
            admitted.push(Admit::Resumed(id));
        }
        self.resuming = kept_resuming;
        for &queue_index in &started_order {
            let (id, record) = &mut self.spawned[queue_index];
            let record = SpawnRecord {
                has_own_args: record.has_own_args,
                section: std::mem::take(&mut record.section),
            };
            self.holding.insert(*id);
            admitted.push(Admit::Started(*id, record));
        }
        started_order.sort_unstable();
        for queue_index in started_order.into_iter().rev() {
            self.spawned.remove(queue_index);
        }
        Ok(admitted)
    }

    /// Parks `id` on a task wait or an inbox wait.
    pub(super) fn park(&mut self, id: ChainIndex, tree: &ChainTree<'_>, waits_on_tasks: bool) {
        if !waits_on_tasks {
            return;
        }
        if self.holding.remove(&id) {
            return;
        }
        let mut at = tree.call_parent(id);
        while let Some(ancestor) = at {
            if self.holding.remove(&ancestor) {
                self.gave_back.insert(id, ancestor);
                return;
            }
            at = tree.call_parent(ancestor);
        }
    }

    /// Wakes `id` from a task wait or an inbox wait, and reports whether it
    /// was queued to take its slots back.
    fn wake(&mut self, id: ChainIndex, tree: &ChainTree<'_>) -> bool {
        let requeue = match tree.kind(id) {
            ChainKind::Call { .. } => self.gave_back.contains_key(&id),
            ChainKind::Task => !self.holding.contains(&id),
            ChainKind::Root => false,
        };
        if requeue {
            self.resuming.push_back(id);
        }
        requeue
    }

    /// Reclaims `id`'s admission slots unconditionally for a timer firing or
    /// drop, bypassing [`ChainTree::can_admit`].
    pub(super) fn reclaim_for_timer(&mut self, id: ChainIndex, tree: &ChainTree<'_>) {
        self.resuming.retain(|queued| *queued != id);
        self.reclaim_slots_for_timer(id, tree);
    }

    /// Removes `id` from `resuming` and reclaims its slots unconditionally
    /// when a timer fires or drops while `id` is `Parked::Simple(Blocked::Queued)`
    /// between wait rounds. Returns `true` when `id` was waiting in `resuming`.
    pub(super) fn reclaim_resuming_for_timer(
        &mut self,
        id: ChainIndex,
        tree: &ChainTree<'_>,
    ) -> bool {
        let Some(pos) = self.resuming.iter().position(|queued| *queued == id) else {
            return false;
        };
        self.resuming.remove(pos);
        self.reclaim_slots_for_timer(id, tree);
        true
    }

    /// Restores `id`'s slot holding (or its call-chain ancestor's) without
    /// touching `resuming`.
    fn reclaim_slots_for_timer(&mut self, id: ChainIndex, tree: &ChainTree<'_>) {
        match tree.kind(id) {
            ChainKind::Root => {}
            ChainKind::Task => {
                if !self.is_queued(id) {
                    self.holding.insert(id);
                }
            }
            ChainKind::Call { .. } => {
                if let Some(holder) = self.gave_back.remove(&id) {
                    self.holding.insert(holder);
                }
            }
        }
    }

    /// Releases `id`'s slots at its chain end.
    pub(super) fn release(&mut self, id: ChainIndex) {
        self.holding.remove(&id);
    }

    /// Drops an aborted chain.
    pub(super) fn drop_aborted(&mut self, id: ChainIndex) {
        self.resuming.retain(|queued| *queued != id);
        self.spawned.retain(|(queued, _)| *queued != id);
        self.holding.remove(&id);
        self.gave_back.remove(&id);
    }

    /// Drops every queued chain and every held slot: the run's teardown.
    pub(super) fn clear(&mut self) {
        self.resuming.clear();
        self.spawned.clear();
        self.holding.clear();
        self.gave_back.clear();
    }

    /// Marks the task chain `id` holding its slots, so a test can fill a
    /// chain's slots with tasks that never run.
    #[cfg(test)]
    pub(super) fn hold_for_test(&mut self, id: ChainIndex) {
        self.holding.insert(id);
    }
}

impl Scheduler {
    /// Admits every queued task that can take a slot now, applying each
    /// admission [`Admission::plan`] made, in its order.
    pub(super) fn admit(&mut self) -> Result<()> {
        let tree = ChainTree {
            chains: &self.chains,
            tasks: &self.tasks,
        };
        for admit in self.admission.plan(&tree)? {
            match admit {
                Admit::Resumed(id) => {
                    self.chains[id].parked = None;
                    self.ready.push_back(id);
                }
                Admit::Started(id, record) => self.admit_chain(id, &record)?,
            }
        }
        Ok(())
    }

    /// Starts one admitted task chain.
    fn admit_chain(&mut self, id: ChainIndex, record: &SpawnRecord) -> Result<()> {
        self.chains[id].parked = None;
        let chain = &self.chains[id];
        let Some((owner, target)) = self.tasks.owner_and_target(&chain.task) else {
            return Err(error::make_internal_error("a task chain has an entry"));
        };
        let has_own_args = record.has_own_args;
        self.chains[owner]
            .ctx
            .emitter()
            .emit(&record.section, |section, provenance| Event::TaskStarted {
                section,
                provenance,
                task: chain.task.clone(),
                target: target.to_owned(),
                args: has_own_args.then(|| serde_json::Value::clone(chain.ctx.args())),
                item: chain.seed.item.as_deref().cloned(),
                index: chain.seed.index,
                var: (*chain.var).clone(),
            });
        for text in self.inboxes.queued(&chain.task) {
            chain
                .ctx
                .emitter()
                .emit(chain.section_name(), |section, provenance| {
                    Event::InboxMessage {
                        section,
                        provenance,
                        text: text.to_owned(),
                    }
                });
        }
        self.ready.push_back(id);
        Ok(())
    }

    /// Delivers its answer to a chain parked on a task wait or an inbox
    /// wait.
    pub(super) fn wake_from_wait(&mut self, id: ChainIndex, answer: Result<Answer>) -> Result<()> {
        self.chains[id].deliver(answer)?;
        let tree = ChainTree {
            chains: &self.chains,
            tasks: &self.tasks,
        };
        if self.admission.wake(id, &tree) {
            self.chains[id].parked = Some(Parked::Simple(Blocked::Queued));
        } else {
            self.ready.push_back(id);
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "admission-tests.rs"]
mod tests;
