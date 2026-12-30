//! Task admission: the slots a task chain takes at its owner and every
//! enclosing ancestor before it runs, and gives back while it waits.

use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::num::NonZeroUsize;

use runvil_engine_types::event::Event;
use runvil_lua::{Answer, Blocked};

use super::chain::{ChainKind, Parked};
use super::{ChainIndex, Scheduler};
use crate::{Result, error};

/// Rank given to resuming chains so every resumption precedes fresh spawns.
const RESUME_RANK: usize = usize::MAX;

/// Priority key for a submission: higher `rank` first (`RESUME_RANK` for
/// resumptions, task depth for fresh spawns), then earlier arrival `seq`.
type Priority = (Reverse<usize>, u64);

/// A queued task chain's spawn record, held on [`Parked::Unstarted`] from
/// spawn until its first admission.
#[derive(Debug)]
pub(super) struct SpawnRecord {
    /// Whether `opts.args` gave the chain its own `args`.
    pub(super) has_own_args: bool,
    /// The spawner's section at spawn, reported as the start event's
    /// section.
    pub(super) section: String,
}

/// One chain in the active admission tree.
///
/// A node stays in [`TaskQueue::nodes`] only while `used > 0`,
/// `!own.is_empty()`, or `live_children > 0`; completed subtrees leave
/// immediately on release or cancellation.
#[derive(Debug)]
struct Node {
    /// Enclosing chain in the task tree (`None` at a root chain).
    parent: Option<ChainIndex>,
    /// Effective concurrency limit (`chains[id].concurrency`).
    limit: NonZeroUsize,
    /// Slots currently held against this chain.
    used: usize,
    /// Child nodes currently stored in [`TaskQueue::nodes`].
    live_children: usize,
    /// Waiting `(chain, holder)` tickets directly under this chain.
    own: BTreeMap<Priority, (ChainIndex, ChainIndex)>,
    /// Best `(priority, owner)` from each open child subtree with an eligible ticket.
    open_children: BTreeMap<Priority, ChainIndex>,
    /// Priority and winning owner registered in the parent's `open_children`
    /// (or [`TaskQueue::open_roots`] when `parent` is `None`).
    published: Option<(Priority, ChainIndex)>,
}

impl Node {
    /// Highest-priority ticket reachable through open chains in this subtree.
    fn best(&self, id: ChainIndex) -> Option<(Priority, ChainIndex)> {
        if self.used >= self.limit.get() {
            return None;
        }
        let own = self.own.first_key_value().map(|(&key, _)| (key, id));
        let child = self
            .open_children
            .first_key_value()
            .map(|(&key, &owner)| (key, owner));
        match (own, child) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    /// Whether this node can be pruned from [`TaskQueue::nodes`].
    fn is_idle(&self) -> bool {
        self.used == 0 && self.own.is_empty() && self.live_children == 0
    }
}

/// Factored task submission queue over the active ancestor tree.
///
/// Both resumptions and fresh spawns submit `(chain, holder)` tickets at
/// `holder`'s owner with a precomputed `rank`. Each open node publishes its
/// best reachable ticket up to `open_roots`, so [`Self::admit`] pops only
/// tickets that start now and skips full subtrees in constant time.
#[derive(Debug, Default)]
pub(super) struct TaskQueue {
    /// Monotonic sequence stamping ticket arrival order.
    next_seq: u64,
    /// Active ancestor tree nodes, keyed by chain index.
    nodes: BTreeMap<ChainIndex, Node>,
    /// Best `(priority, owner)` from each open root subtree with an eligible ticket.
    open_roots: BTreeMap<Priority, ChainIndex>,
    /// Waiting `chain -> (owner, priority)` index for cancellation.
    waiting: BTreeMap<ChainIndex, (ChainIndex, Priority)>,
    /// Task chains holding slots now, mapped to their owner chain.
    holding: BTreeMap<ChainIndex, ChainIndex>,
    /// Candidate pops performed across [`Self::admit`] calls in tests.
    #[cfg(test)]
    admit_steps: usize,
}

impl TaskQueue {
    /// Ensures `id` and every enclosing ancestor exist in `nodes`.
    fn ensure_node(
        &mut self,
        id: ChainIndex,
        lookup: impl Fn(ChainIndex) -> (Option<ChainIndex>, NonZeroUsize),
    ) {
        if self.nodes.contains_key(&id) {
            return;
        }
        let mut missing = Vec::new();
        let mut cur = id;
        while !self.nodes.contains_key(&cur) {
            let (parent, limit) = lookup(cur);
            missing.push((cur, parent, limit));
            let Some(next) = parent else {
                break;
            };
            cur = next;
        }
        for (chain, parent, limit) in missing.into_iter().rev() {
            if let Some(p_node) = parent.and_then(|p| self.nodes.get_mut(&p)) {
                p_node.live_children += 1;
            }
            self.nodes.insert(
                chain,
                Node {
                    parent,
                    limit,
                    used: 0,
                    live_children: 0,
                    own: BTreeMap::new(),
                    open_children: BTreeMap::new(),
                    published: None,
                },
            );
        }
    }

    /// Replaces `old` with `next` in a parent or root best-ticket map.
    fn update_published(
        map: &mut BTreeMap<Priority, ChainIndex>,
        old: Option<(Priority, ChainIndex)>,
        next: Option<(Priority, ChainIndex)>,
    ) {
        if old == next {
            return;
        }
        if let Some((old_key, _)) = old {
            map.remove(&old_key);
        }
        if let Some((next_key, owner)) = next {
            map.insert(next_key, owner);
        }
    }

    /// Recomputes `id`'s published ticket, prunes `id` when idle, updates its
    /// parent or `open_roots`, and returns `id`'s parent.
    fn sync_node(&mut self, id: ChainIndex) -> Option<ChainIndex> {
        let node = self.nodes.get_mut(&id)?;
        let next = node.best(id);
        let old = std::mem::replace(&mut node.published, next);
        let parent = node.parent;
        let idle = node.is_idle();
        if idle {
            self.nodes.remove(&id);
        }
        if old != next || idle {
            if let Some(p) = parent {
                if let Some(p_node) = self.nodes.get_mut(&p) {
                    Self::update_published(&mut p_node.open_children, old, next);
                    if idle {
                        p_node.live_children -= 1;
                    }
                }
            } else {
                Self::update_published(&mut self.open_roots, old, next);
            }
        }
        parent
    }

    /// Propagates ticket or limit changes upward from `start` until the
    /// published key stabilizes on a live node.
    fn refresh(&mut self, start: ChainIndex) {
        let mut cur = Some(start);
        while let Some(id) = cur {
            let Some(node) = self.nodes.get(&id) else {
                return;
            };
            if node.published == node.best(id) && !node.is_idle() {
                return;
            }
            cur = self.sync_node(id);
        }
    }

    /// Charges one slot at `start` and every enclosing ancestor.
    fn charge(&mut self, start: ChainIndex) {
        let mut cur = Some(start);
        while let Some(id) = cur {
            if let Some(node) = self.nodes.get_mut(&id) {
                node.used += 1;
            }
            cur = self.sync_node(id);
        }
    }

    /// Releases one slot at `start` and every enclosing ancestor, pruning idle
    /// nodes bottom-up.
    fn uncharge(&mut self, start: ChainIndex) {
        let mut cur = Some(start);
        while let Some(id) = cur {
            if let Some(node) = self.nodes.get_mut(&id) {
                node.used -= 1;
            }
            cur = self.sync_node(id);
        }
    }

    /// Submits `(chain, holder)` under `owner` at priority `rank`.
    pub(super) fn submit(
        &mut self,
        owner: ChainIndex,
        rank: usize,
        chain: ChainIndex,
        holder: ChainIndex,
        lookup: impl Fn(ChainIndex) -> (Option<ChainIndex>, NonZeroUsize),
    ) {
        if self.waiting.contains_key(&chain) {
            return;
        }
        let key = (Reverse(rank), self.next_seq);
        self.next_seq += 1;
        self.ensure_node(owner, lookup);
        self.waiting.insert(chain, (owner, key));
        if let Some(node) = self.nodes.get_mut(&owner) {
            node.own.insert(key, (chain, holder));
        }
        self.refresh(owner);
    }

    /// Admits every queued chain that can take its slots now, in priority order.
    pub(super) fn admit(&mut self) -> Vec<ChainIndex> {
        let mut out = Vec::new();
        while let Some((&key, &owner)) = self.open_roots.first_key_value() {
            #[cfg(test)]
            {
                self.admit_steps += 1;
            }
            let Some((chain, holder)) = self.nodes.get_mut(&owner).and_then(|n| n.own.remove(&key))
            else {
                break;
            };
            self.waiting.remove(&chain);
            if self.holding.insert(holder, owner).is_none() {
                self.charge(owner);
            } else {
                self.refresh(owner);
            }
            out.push(chain);
        }
        out
    }

    /// Removes `chain`'s waiting ticket if present, returning whether one was removed.
    pub(super) fn cancel(&mut self, chain: ChainIndex) -> bool {
        let Some((owner, key)) = self.waiting.remove(&chain) else {
            return false;
        };
        if let Some(node) = self.nodes.get_mut(&owner) {
            node.own.remove(&key);
        }
        self.refresh(owner);
        true
    }

    /// Whether `holder` currently holds its admission slots.
    pub(super) fn is_holding(&self, holder: ChainIndex) -> bool {
        self.holding.contains_key(&holder)
    }

    /// Releases `holder`'s slots.
    pub(super) fn release(&mut self, holder: ChainIndex) {
        if let Some(owner) = self.holding.remove(&holder) {
            self.uncharge(owner);
        }
    }

    /// Drops a waiting ticket and any held slots for an aborted chain.
    pub(super) fn drop_aborted(&mut self, id: ChainIndex) {
        self.cancel(id);
        self.release(id);
    }

    /// Updates `id`'s cached concurrency ceiling when `tasks.concurrency` changes it.
    pub(super) fn set_limit(&mut self, id: ChainIndex, limit: NonZeroUsize) {
        if let Some(node) = self.nodes.get_mut(&id) {
            node.limit = limit;
            self.refresh(id);
        }
    }

    /// Clears every waiting ticket and held slot during run teardown.
    pub(super) fn clear(&mut self) {
        self.nodes.clear();
        self.open_roots.clear();
        self.waiting.clear();
        self.holding.clear();
    }

    /// Marks `holder` holding slots under `owner`, for stall tests.
    #[cfg(test)]
    pub(super) fn hold_for_test(
        &mut self,
        holder: ChainIndex,
        owner: ChainIndex,
        lookup: impl Fn(ChainIndex) -> (Option<ChainIndex>, NonZeroUsize),
    ) {
        if self.holding.insert(holder, owner).is_none() {
            self.ensure_node(owner, lookup);
            self.charge(owner);
        }
    }
}

impl Scheduler {
    /// Admits every queued chain that can take a slot now, in [`TaskQueue::admit`] order.
    pub(super) fn admit(&mut self) -> Result<()> {
        for id in self.admission.admit() {
            match self.chains[id].parked.take() {
                Some(Parked::Unstarted(record)) => self.admit_chain(id, &record)?,
                Some(Parked::Simple(Blocked::Queued)) | None => self.ready.push_back(id),
                other => {
                    self.chains[id].parked = other;
                    self.ready.push_back(id);
                }
            }
        }
        Ok(())
    }

    /// Starts one newly admitted task chain.
    fn admit_chain(&mut self, id: ChainIndex, record: &SpawnRecord) -> Result<()> {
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

    /// Releases `id`'s task slots when it parks on a task wait or an inbox wait.
    pub(super) fn park_for_wait(&mut self, id: ChainIndex, waits_on_tasks: bool) {
        if waits_on_tasks && let Some(holder) = self.chains[id].slot_owner {
            self.admission.release(holder);
        }
    }

    /// Submits `id` to retake its task slots if its task gave them back.
    pub(super) fn wake_for_slots(&mut self, id: ChainIndex) -> Result<bool> {
        let Some(holder) = self.chains[id].slot_owner else {
            return Ok(false);
        };
        if self.admission.is_holding(holder) {
            return Ok(false);
        }
        let ChainKind::Task { owner } = self.chains[holder].kind else {
            return Err(error::make_internal_error(
                "a resumed chain's slots belong to an admitted task",
            ));
        };
        if self.chains[holder].is_unstarted() {
            return Err(error::make_internal_error(
                "a resumed chain's slots belong to an admitted task",
            ));
        }
        let chains = &self.chains;
        self.admission.submit(owner, RESUME_RANK, id, holder, |c| {
            (chains[c].kind.enclosing(), chains[c].concurrency)
        });
        Ok(true)
    }

    /// Delivers its answer to a chain parked on a task wait or an inbox wait.
    pub(super) fn wake_from_wait(&mut self, id: ChainIndex, answer: Result<Answer>) -> Result<()> {
        self.chains[id].deliver(answer)?;
        if self.wake_for_slots(id)? {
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
