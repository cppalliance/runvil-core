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

/// Usage during one plan. Every task counts against the root, so keep
/// its count inline. Only charged ancestors need other counters.
#[derive(Default)]
struct SlotCounts {
    root: usize,
    others: HashMap<ChainIndex, usize>,
}

impl SlotCounts {
    /// Charges one slot to an ancestor.
    fn charge(&mut self, id: ChainIndex) {
        if id.index() == 0 {
            self.root += 1;
        } else {
            *self.others.entry(id).or_default() += 1;
        }
    }

    /// Reading a blocked candidate must not allocate counters.
    fn count_at(&self, id: ChainIndex) -> usize {
        if id.index() == 0 {
            self.root
        } else {
            self.others.get(&id).copied().unwrap_or_default()
        }
    }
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

    /// Calls and executes use their task's slots. Follow the live call
    /// path even when a timeout returned through several callers before
    /// the next request. The main walk and its calls are exempt.
    fn slot_owner(&self, mut id: ChainIndex) -> Option<ChainIndex> {
        while let Some(parent) = self.kind(id).parent() {
            id = parent;
        }
        matches!(self.kind(id), ChainKind::Task).then_some(id)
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
    fn count_slot(&self, used: &mut SlotCounts, id: ChainIndex) {
        for ancestor in self.ancestors(id) {
            used.charge(ancestor);
        }
    }

    /// Whether `id` can take its slots with the slots `used`: a free slot at
    /// its owner and at every enclosing ancestor.
    fn can_admit(&self, used: &SlotCounts, id: ChainIndex) -> bool {
        self.ancestors(id)
            .all(|ancestor| used.count_at(ancestor) < self.limit(ancestor).get())
    }
}

/// The run's admission state: the chains waiting for slots and the chains
/// holding them.
#[derive(Debug, Default)]
pub(super) struct Admission {
    /// Each chain waiting to resume and the task whose slots it needs.
    resuming: VecDeque<(ChainIndex, ChainIndex)>,
    /// Freshly spawned task chains waiting for admission, in spawn order.
    spawned: VecDeque<(ChainIndex, SpawnRecord)>,
    /// The task chains holding their admission slots now.
    holding: HashSet<ChainIndex>,
}

impl Admission {
    /// Queues the freshly spawned task chain `id` with its spawn record.
    pub(super) fn enqueue_spawn(&mut self, id: ChainIndex, record: SpawnRecord) {
        self.spawned.push_back((id, record));
    }

    /// Whether `id` is a spawn waiting for its first admission.
    pub(super) fn is_queued(&self, id: ChainIndex) -> bool {
        // Fresh chains have increasing arena indices. Admission and abort
        // only remove entries and preserve the order of the survivors.
        self.spawned
            .binary_search_by_key(&id.index(), |(queued, _)| queued.index())
            .is_ok()
    }

    /// Skip the ranking allocation if no spawn can start. The scan only
    /// takes more slots, so a blocked queue stays blocked for this pass.
    fn rank_spawns(&self, tree: &ChainTree<'_>, used: &SlotCounts) -> Vec<(Reverse<usize>, usize)> {
        if !self.spawned.iter().any(|(id, _)| tree.can_admit(used, *id)) {
            return Vec::new();
        }
        let mut ranked: Vec<_> = self
            .spawned
            .iter()
            .enumerate()
            .map(|(queue_index, (id, _))| (Reverse(tree.ancestors(*id).count()), queue_index))
            .collect();
        ranked.sort_unstable();
        ranked
    }

    /// Plans one admission pass over every queued chain that can take a
    /// slot now.
    fn plan(&mut self, tree: &ChainTree<'_>) -> Result<Vec<Admit>> {
        if self.resuming.is_empty() && self.spawned.is_empty() {
            return Ok(Vec::new());
        }
        let mut used = SlotCounts::default();
        for &holder in &self.holding {
            tree.count_slot(&mut used, holder);
        }
        let mut resumed: Vec<(ChainIndex, ChainIndex)> = Vec::new();
        for &(id, holder) in &self.resuming {
            if !tree.can_admit(&used, holder) {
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
        for (_, queue_index) in self.rank_spawns(tree, &used) {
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
        if resumed.is_empty() && started_order.is_empty() {
            return Ok(Vec::new());
        }
        let mut admitted = Vec::with_capacity(resumed.len() + started_order.len());
        self.commit_resumptions(resumed, &mut admitted);
        for &queue_index in &started_order {
            let (id, record) = &mut self.spawned[queue_index];
            let record = SpawnRecord {
                has_own_args: record.has_own_args,
                section: std::mem::take(&mut record.section),
            };
            self.holding.insert(*id);
            admitted.push(Admit::Started(*id, record));
        }
        self.remove_started(started_order);
        Ok(admitted)
    }

    /// Drop a started prefix directly. Scattered removals use the original
    /// indices in one pass so the same waiting record never shifts twice.
    fn remove_started(&mut self, mut started: Vec<usize>) {
        started.sort_unstable();
        if started.iter().copied().eq(0..started.len()) {
            self.spawned.drain(..started.len());
            return;
        }
        let mut selected = started.into_iter().peekable();
        let mut index = 0;
        self.spawned.retain(|_| {
            let keep = selected.next_if_eq(&index).is_none();
            index += 1;
            keep
        });
    }

    /// After both queues validate, remove the selected pairs in scan
    /// order. A blocked pair cannot become eligible later in this pass.
    fn commit_resumptions(
        &mut self,
        resumed: Vec<(ChainIndex, ChainIndex)>,
        admitted: &mut Vec<Admit>,
    ) {
        if resumed.is_empty() {
            return;
        }
        let mut selected = resumed.into_iter().peekable();
        self.resuming.retain(|ticket| {
            let Some((id, holder)) = selected.next_if_eq(ticket) else {
                return true;
            };
            self.holding.insert(holder);
            admitted.push(Admit::Resumed(id));
            false
        });
        if self.resuming.is_empty() {
            self.resuming = VecDeque::new();
        }
    }

    /// Parks `id` on a task wait or an inbox wait.
    pub(super) fn park(&mut self, id: ChainIndex, tree: &ChainTree<'_>, waits_on_tasks: bool) {
        if waits_on_tasks && let Some(holder) = tree.slot_owner(id) {
            self.holding.remove(&holder);
        }
    }

    /// Queues `id` for normal resumption if its task gave back its slots.
    pub(super) fn wake(&mut self, id: ChainIndex, tree: &ChainTree<'_>) -> bool {
        let Some(holder) = tree.slot_owner(id) else {
            return false;
        };
        if self.holding.contains(&holder) {
            return false;
        }
        self.resuming.push_back((id, holder));
        true
    }

    /// A timer can wake a join between rounds without taking any slots.
    pub(super) fn take_resuming(&mut self, id: ChainIndex) -> bool {
        let Some(pos) = self.resuming.iter().position(|&(queued, _)| queued == id) else {
            return false;
        };
        self.resuming.remove(pos);
        true
    }

    /// Releases `id`'s slots at its chain end.
    pub(super) fn release(&mut self, id: ChainIndex) {
        self.holding.remove(&id);
    }

    /// Drops an aborted chain.
    pub(super) fn drop_aborted(&mut self, id: ChainIndex) {
        self.resuming.retain(|(queued, _)| *queued != id);
        self.spawned.retain(|(queued, _)| *queued != id);
        self.holding.remove(&id);
    }

    /// Drops every queued chain and every held slot: the run's teardown.
    pub(super) fn clear(&mut self) {
        self.resuming.clear();
        self.spawned.clear();
        self.holding.clear();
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
                    if matches!(
                        self.chains[id].parked,
                        Some(Parked::Simple(Blocked::Queued))
                    ) {
                        self.chains[id].parked = None;
                    }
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
