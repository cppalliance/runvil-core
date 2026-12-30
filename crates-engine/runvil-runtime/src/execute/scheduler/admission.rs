//! Task admission: the slots a task chain takes at its owner and every
//! enclosing ancestor before it runs, and gives back while it waits.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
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

/// Priority key for a waiting resumption or fresh spawn.
///
/// Variant order places every resumption ahead of every fresh spawn.
/// Resumptions follow wake arrival order (`seq`). Fresh spawns prefer
/// deeper task nesting (`Reverse(depth)`), breaking ties in spawn order
/// (`seq`). Each arrival takes a distinct `seq`, so keys are unique.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum CandidateKey {
    /// A resumption ticket ordered by arrival sequence.
    Resume(u64),
    /// A fresh spawn ordered by deepest ancestor depth first, then arrival sequence.
    Spawn {
        /// Negated ancestor count so deeper spawns sort first.
        depth: Reverse<usize>,
        /// Arrival sequence for FIFO tie-breaking at equal depth.
        seq: u64,
    },
}

/// One waiting resumption or fresh spawn stored at its enclosing chain.
#[derive(Debug)]
enum CandidateEntry {
    /// A chain waiting to retake its task's slots.
    Resume {
        /// Waking chain to push onto the ready queue.
        chain: ChainIndex,
        /// Task chain whose slots the waking chain retakes.
        holder: ChainIndex,
    },
    /// A fresh task chain waiting for its first slots.
    Spawn {
        /// Task chain to start.
        chain: ChainIndex,
        /// Captured spawn metadata for the start event.
        record: SpawnRecord,
    },
}

/// Resumption keys queued for one waking chain.
#[derive(Debug)]
enum ResumingTickets {
    /// One pending ticket at the holder's enclosing chain.
    One(Option<ChainIndex>, CandidateKey),
    /// Multiple pending tickets in arrival order.
    Many(Vec<(Option<ChainIndex>, CandidateKey)>),
}

/// One candidate provisionally popped during [`Admission::plan`].
struct Staged {
    /// Enclosing chain where the candidate sat (`None` when rootless).
    enclosing: Option<ChainIndex>,
    /// Priority key of the candidate.
    key: CandidateKey,
    /// Popped entry payload.
    entry: CandidateEntry,
    /// Whether this candidate charged a fresh slot along `enclosing`.
    charged: bool,
}

/// One chain in the active admission tree.
///
/// A node stays in `Admission::nodes` only while `used > 0`, `!own.is_empty()`,
/// or `live_children > 0`; completed subtrees are removed on release or abort.
#[derive(Debug)]
struct Node {
    /// Enclosing chain in the task tree (`None` at a root chain).
    parent: Option<ChainIndex>,
    /// Ancestor count for a task directly owned by this chain (`1` at a root).
    depth: usize,
    /// Effective concurrency limit (`chains[id].concurrency`).
    limit: NonZeroUsize,
    /// Slots currently held against this chain.
    used: usize,
    /// Child nodes currently stored in `Admission::nodes`.
    live_children: usize,
    /// Waiting resumptions and spawns directly under this chain.
    own: BTreeMap<CandidateKey, CandidateEntry>,
    /// Best `(key, owner)` from each open child subtree with an eligible candidate.
    open_children: BTreeMap<CandidateKey, ChainIndex>,
    /// Key and winning owner registered in the parent's `open_children`
    /// (or `Admission::open_roots` when `parent` is `None`).
    published: Option<(CandidateKey, ChainIndex)>,
}

impl Node {
    /// Highest-priority candidate reachable through open chains in this subtree.
    fn compute_best(&self, id: ChainIndex) -> Option<(CandidateKey, ChainIndex)> {
        if self.used >= self.limit.get() {
            return None;
        }
        let own = self.own.first_key_value().map(|(&key, _)| (key, id));
        let child = self
            .open_children
            .first_key_value()
            .map(|(&key, &winner)| (key, winner));
        match (own, child) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    /// Whether this node can be pruned from `Admission::nodes`.
    fn is_idle(&self) -> bool {
        self.used == 0 && self.own.is_empty() && self.live_children == 0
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
}

/// The run's admission state: the chains waiting for slots and the chains
/// holding them, indexed over the active ancestor tree so each pass touches
/// only the candidates it admits.
#[derive(Debug, Default)]
pub(super) struct Admission {
    /// Monotonic sequence stamping wake and spawn arrival order.
    next_seq: u64,
    /// Active ancestor tree nodes, keyed by chain index.
    nodes: BTreeMap<ChainIndex, Node>,
    /// Best `(key, owner)` from each open root subtree with an eligible candidate.
    open_roots: BTreeMap<CandidateKey, ChainIndex>,
    /// Waiting candidates whose chain or holder sits at the top of the tree.
    rootless: BTreeMap<CandidateKey, CandidateEntry>,
    /// Pending resumption keys indexed by waking chain.
    queued_resumptions: BTreeMap<ChainIndex, ResumingTickets>,
    /// Queued fresh spawns indexed by task chain, for membership and abort removal.
    queued_spawns: BTreeMap<ChainIndex, (Option<ChainIndex>, CandidateKey)>,
    /// Task chains holding their slots now, mapped to their enclosing chain.
    holding: BTreeMap<ChainIndex, Option<ChainIndex>>,
    /// Candidate inspections performed across [`Self::plan`] calls in tests.
    #[cfg(test)]
    plan_steps: usize,
}

impl Admission {
    /// Hands out the next arrival sequence number.
    fn alloc_seq(&mut self) -> u64 {
        let seq = self.next_seq;
        self.next_seq += 1;
        seq
    }

    /// Ensures `id` and every enclosing ancestor exist in `nodes`, returning
    /// `id`'s ancestor depth.
    fn ensure_node(&mut self, id: ChainIndex, tree: &ChainTree<'_>) -> usize {
        if let Some(node) = self.nodes.get(&id) {
            return node.depth;
        }
        let mut missing = Vec::new();
        let mut cur = id;
        while !self.nodes.contains_key(&cur) {
            missing.push(cur);
            let Some(parent) = tree.enclosing(cur) else {
                break;
            };
            cur = parent;
        }
        let mut depth = 1;
        for chain in missing.into_iter().rev() {
            let parent = tree.enclosing(chain);
            depth = match parent.and_then(|p| self.nodes.get_mut(&p)) {
                Some(p_node) => {
                    p_node.live_children += 1;
                    p_node.depth + 1
                }
                None => 1,
            };
            self.nodes.insert(
                chain,
                Node {
                    parent,
                    depth,
                    limit: tree.limit(chain),
                    used: 0,
                    live_children: 0,
                    own: BTreeMap::new(),
                    open_children: BTreeMap::new(),
                    published: None,
                },
            );
        }
        depth
    }

    /// Replaces `old` with `next` in a parent or root best-candidate map.
    fn update_published_map(
        map: &mut BTreeMap<CandidateKey, ChainIndex>,
        old: Option<(CandidateKey, ChainIndex)>,
        next: Option<(CandidateKey, ChainIndex)>,
    ) {
        if old == next {
            return;
        }
        if let Some((old_key, _)) = old {
            map.remove(&old_key);
        }
        if let Some((next_key, winner)) = next {
            map.insert(next_key, winner);
        }
    }

    /// Recomputes `id`'s published candidate, prunes `id` when idle, updates
    /// its parent or `open_roots`, and returns `id`'s parent.
    fn sync_node(&mut self, id: ChainIndex) -> Option<ChainIndex> {
        let node = self.nodes.get_mut(&id)?;
        let next = node.compute_best(id);
        let old = std::mem::replace(&mut node.published, next);
        let parent = node.parent;
        let idle = node.is_idle();
        if idle {
            self.nodes.remove(&id);
        }
        if old != next || idle {
            if let Some(p) = parent {
                if let Some(p_node) = self.nodes.get_mut(&p) {
                    Self::update_published_map(&mut p_node.open_children, old, next);
                    if idle {
                        p_node.live_children -= 1;
                    }
                }
            } else {
                Self::update_published_map(&mut self.open_roots, old, next);
            }
        }
        parent
    }

    /// Propagates candidate or limit changes upward from `start` until the
    /// published key stabilizes on a live node.
    fn refresh_from(&mut self, start: ChainIndex) {
        let mut cur = Some(start);
        while let Some(id) = cur {
            let Some(node) = self.nodes.get(&id) else {
                return;
            };
            if node.published == node.compute_best(id) && !node.is_idle() {
                return;
            }
            cur = self.sync_node(id);
        }
    }

    /// Charges one slot at `cur` and every enclosing ancestor, refreshing
    /// published candidates bottom-up.
    fn charge_from(&mut self, mut cur: Option<ChainIndex>) {
        while let Some(id) = cur {
            if let Some(node) = self.nodes.get_mut(&id) {
                node.used += 1;
            }
            cur = self.sync_node(id);
        }
    }

    /// Releases one slot at `cur` and every enclosing ancestor, refreshing
    /// published candidates and pruning idle nodes bottom-up.
    fn uncharge_from(&mut self, mut cur: Option<ChainIndex>) {
        while let Some(id) = cur {
            if let Some(node) = self.nodes.get_mut(&id) {
                node.used -= 1;
            }
            cur = self.sync_node(id);
        }
    }

    /// Stores `entry` under `key` at `enclosing`.
    fn insert_entry(
        &mut self,
        enclosing: Option<ChainIndex>,
        key: CandidateKey,
        entry: CandidateEntry,
    ) {
        if let Some(owner) = enclosing {
            if let Some(node) = self.nodes.get_mut(&owner) {
                node.own.insert(key, entry);
            }
        } else {
            self.rootless.insert(key, entry);
        }
    }

    /// Removes `key` from `enclosing` and refreshes ancestors.
    fn remove_candidate(&mut self, enclosing: Option<ChainIndex>, key: CandidateKey) {
        if let Some(owner) = enclosing {
            if let Some(node) = self.nodes.get_mut(&owner) {
                node.own.remove(&key);
            }
            self.refresh_from(owner);
        } else {
            self.rootless.remove(&key);
        }
    }

    /// Highest-priority eligible `(key, enclosing)` across the whole tree.
    fn peek_next(&self) -> Option<(CandidateKey, Option<ChainIndex>)> {
        let tree_best = self
            .open_roots
            .first_key_value()
            .map(|(&key, &owner)| (key, Some(owner)));
        let rootless_best = self.rootless.first_key_value().map(|(&key, _)| (key, None));
        match (tree_best, rootless_best) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    /// Borrows the candidate at `(enclosing, key)`.
    fn peek_entry(
        &self,
        enclosing: Option<ChainIndex>,
        key: CandidateKey,
    ) -> Option<&CandidateEntry> {
        if let Some(owner) = enclosing {
            self.nodes.get(&owner)?.own.get(&key)
        } else {
            self.rootless.get(&key)
        }
    }

    /// Removes and returns the candidate at `(enclosing, key)`.
    fn remove_entry(
        &mut self,
        enclosing: Option<ChainIndex>,
        key: CandidateKey,
    ) -> Option<CandidateEntry> {
        if let Some(owner) = enclosing {
            self.nodes.get_mut(&owner)?.own.remove(&key)
        } else {
            self.rootless.remove(&key)
        }
    }

    /// Restores provisionally popped candidates when [`Self::plan`] aborts on
    /// an internal invariant failure.
    fn rollback(&mut self, staged: Vec<Staged>) {
        for item in staged.into_iter().rev() {
            self.insert_entry(item.enclosing, item.key, item.entry);
            if item.charged {
                self.uncharge_from(item.enclosing);
            } else if let Some(owner) = item.enclosing {
                self.refresh_from(owner);
            }
        }
    }

    /// Removes one committed resumption key from `queued_resumptions`.
    fn remove_resuming_index(&mut self, id: ChainIndex, target_key: CandidateKey) {
        match self.queued_resumptions.remove(&id) {
            None => {}
            Some(ResumingTickets::One(enc, key)) => {
                if key != target_key {
                    self.queued_resumptions
                        .insert(id, ResumingTickets::One(enc, key));
                }
            }
            Some(ResumingTickets::Many(mut list)) => {
                if let Some(pos) = list.iter().position(|&(_, k)| k == target_key) {
                    list.remove(pos);
                }
                if list.len() == 1 {
                    let (enc, k) = list[0];
                    self.queued_resumptions
                        .insert(id, ResumingTickets::One(enc, k));
                } else if !list.is_empty() {
                    self.queued_resumptions
                        .insert(id, ResumingTickets::Many(list));
                }
            }
        }
    }

    /// Updates `id`'s cached concurrency ceiling when `tasks.concurrency`
    /// changes it.
    pub(super) fn set_limit(&mut self, id: ChainIndex, limit: NonZeroUsize) {
        let Some(node) = self.nodes.get_mut(&id) else {
            return;
        };
        node.limit = limit;
        self.refresh_from(id);
    }

    /// Queues the freshly spawned task chain `id` with its spawn record.
    pub(super) fn enqueue_spawn(
        &mut self,
        id: ChainIndex,
        tree: &ChainTree<'_>,
        record: SpawnRecord,
    ) {
        let seq = self.alloc_seq();
        let enclosing = tree.enclosing(id);
        let depth = match enclosing {
            Some(owner) => self.ensure_node(owner, tree),
            None => 0,
        };
        let key = CandidateKey::Spawn {
            depth: Reverse(depth),
            seq,
        };
        self.queued_spawns.insert(id, (enclosing, key));
        self.insert_entry(enclosing, key, CandidateEntry::Spawn { chain: id, record });
        if let Some(owner) = enclosing {
            self.refresh_from(owner);
        }
    }

    /// Whether `id` is a spawn waiting for its first admission.
    pub(super) fn is_queued(&self, id: ChainIndex) -> bool {
        self.queued_spawns.contains_key(&id)
    }

    /// Plans one admission pass over every queued chain that can take a
    /// slot now.
    fn plan(&mut self, tree: &ChainTree<'_>) -> Result<Vec<Admit>> {
        if self.peek_next().is_none() {
            return Ok(Vec::new());
        }
        let mut staged: Vec<Staged> = Vec::new();
        let mut staged_holders: BTreeSet<ChainIndex> = BTreeSet::new();
        while let Some((key, enclosing)) = self.peek_next() {
            #[cfg(test)]
            {
                self.plan_steps += 1;
            }
            match self.peek_entry(enclosing, key) {
                Some(&CandidateEntry::Resume { holder, .. }) => {
                    if !matches!(tree.kind(holder), ChainKind::Task) || self.is_queued(holder) {
                        self.rollback(staged);
                        return Err(error::make_internal_error(
                            "a resumed chain's slots belong to an admitted task",
                        ));
                    }
                }
                Some(&CandidateEntry::Spawn { chain, .. }) => {
                    if !matches!(tree.kind(chain), ChainKind::Task) {
                        self.rollback(staged);
                        return Err(error::make_internal_error("a queued chain backs a task"));
                    }
                }
                None => {
                    self.rollback(staged);
                    return Err(error::make_internal_error(
                        "a published admission key names a queued candidate",
                    ));
                }
            }
            let Some(entry) = self.remove_entry(enclosing, key) else {
                self.rollback(staged);
                return Err(error::make_internal_error(
                    "a published admission key names a queued candidate",
                ));
            };
            let holder = match &entry {
                CandidateEntry::Resume { holder, .. } => *holder,
                CandidateEntry::Spawn { chain, .. } => *chain,
            };
            let charged = !self.holding.contains_key(&holder) && staged_holders.insert(holder);
            if charged {
                self.charge_from(enclosing);
            } else if let Some(owner) = enclosing {
                self.refresh_from(owner);
            }
            staged.push(Staged {
                enclosing,
                key,
                entry,
                charged,
            });
        }
        let mut admitted = Vec::with_capacity(staged.len());
        for item in staged {
            match item.entry {
                CandidateEntry::Resume { chain, holder } => {
                    self.remove_resuming_index(chain, item.key);
                    self.holding.insert(holder, item.enclosing);
                    admitted.push(Admit::Resumed(chain));
                }
                CandidateEntry::Spawn { chain, record } => {
                    self.queued_spawns.remove(&chain);
                    self.holding.insert(chain, item.enclosing);
                    admitted.push(Admit::Started(chain, record));
                }
            }
        }
        Ok(admitted)
    }

    /// Parks `id` on a task wait or an inbox wait.
    pub(super) fn park(&mut self, id: ChainIndex, tree: &ChainTree<'_>, waits_on_tasks: bool) {
        if waits_on_tasks
            && let Some(holder) = tree.slot_owner(id)
            && let Some(enclosing) = self.holding.remove(&holder)
        {
            self.uncharge_from(enclosing);
        }
    }

    /// Queues `id` for normal resumption if its task gave back its slots.
    pub(super) fn wake(&mut self, id: ChainIndex, tree: &ChainTree<'_>) -> bool {
        let Some(holder) = tree.slot_owner(id) else {
            return false;
        };
        if self.holding.contains_key(&holder) {
            return false;
        }
        let seq = self.alloc_seq();
        let key = CandidateKey::Resume(seq);
        let enclosing = tree.enclosing(holder);
        if let Some(owner) = enclosing {
            self.ensure_node(owner, tree);
        }
        match self.queued_resumptions.remove(&id) {
            None => {
                self.queued_resumptions
                    .insert(id, ResumingTickets::One(enclosing, key));
            }
            Some(ResumingTickets::One(first_enc, first_key)) => {
                self.queued_resumptions.insert(
                    id,
                    ResumingTickets::Many(vec![(first_enc, first_key), (enclosing, key)]),
                );
            }
            Some(ResumingTickets::Many(mut list)) => {
                list.push((enclosing, key));
                self.queued_resumptions
                    .insert(id, ResumingTickets::Many(list));
            }
        }
        self.insert_entry(enclosing, key, CandidateEntry::Resume { chain: id, holder });
        if let Some(owner) = enclosing {
            self.refresh_from(owner);
        }
        true
    }

    /// A timer can wake a join between rounds without taking any slots.
    pub(super) fn take_resuming(&mut self, id: ChainIndex) -> bool {
        let ticket = match self.queued_resumptions.remove(&id) {
            None => return false,
            Some(ResumingTickets::One(enclosing, key)) => (enclosing, key),
            Some(ResumingTickets::Many(mut list)) => {
                let first = list.remove(0);
                if list.len() == 1 {
                    let (enc, k) = list[0];
                    self.queued_resumptions
                        .insert(id, ResumingTickets::One(enc, k));
                } else if !list.is_empty() {
                    self.queued_resumptions
                        .insert(id, ResumingTickets::Many(list));
                }
                first
            }
        };
        self.remove_candidate(ticket.0, ticket.1);
        true
    }

    /// Releases `id`'s slots at its chain end.
    pub(super) fn release(&mut self, id: ChainIndex) {
        if let Some(enclosing) = self.holding.remove(&id) {
            self.uncharge_from(enclosing);
        }
    }

    /// Drops an aborted chain.
    pub(super) fn drop_aborted(&mut self, id: ChainIndex) {
        if let Some(tickets) = self.queued_resumptions.remove(&id) {
            match tickets {
                ResumingTickets::One(enclosing, key) => self.remove_candidate(enclosing, key),
                ResumingTickets::Many(list) => {
                    for (enclosing, key) in list {
                        self.remove_candidate(enclosing, key);
                    }
                }
            }
        }
        if let Some((enclosing, key)) = self.queued_spawns.remove(&id) {
            self.remove_candidate(enclosing, key);
        }
        if let Some(enclosing) = self.holding.remove(&id) {
            self.uncharge_from(enclosing);
        }
    }

    /// Drops every queued chain and every held slot: the run's teardown.
    pub(super) fn clear(&mut self) {
        self.nodes.clear();
        self.open_roots.clear();
        self.rootless.clear();
        self.queued_resumptions.clear();
        self.queued_spawns.clear();
        self.holding.clear();
    }

    /// Marks the task chain `id` holding its slots, so a test can fill a
    /// chain's slots with tasks that never run.
    #[cfg(test)]
    pub(super) fn hold_for_test(&mut self, id: ChainIndex, tree: &ChainTree<'_>) {
        let enclosing = tree.enclosing(id);
        if self.holding.insert(id, enclosing).is_none() {
            if let Some(owner) = enclosing {
                self.ensure_node(owner, tree);
            }
            self.charge_from(enclosing);
        }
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
