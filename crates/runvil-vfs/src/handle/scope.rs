//! Scopes, identities, and [`ScopeHandle`]: the vector-clock state every
//! claims check reads, and the fork and join that order one identity's
//! accesses before another's.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

use super::Access;
#[cfg(doc)]
use super::VfsRef;
use crate::error::VfsError;
use crate::observe::Origin;
use crate::path::VfsPath;
use crate::traits::ExecId;

/// A scope id, vended from a process-wide counter: unique across every
/// handle, because one scope's claims can land in several volumes'
/// ledgers through the mounted-handle forward.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(super) struct ScopeId(u64);

impl ScopeId {
    /// The next scope id: process-wide, so scope ids stay unique across
    /// handles and the mounted-handle forward never aliases two scopes.
    fn vend() -> ScopeId {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        ScopeId(NEXT.fetch_add(1, Ordering::Relaxed))
    }
}

/// One identity's logical time: its own entry in a vector clock, or how
/// much of another identity's activity a clock has seen.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub(super) struct Clock(u64);

impl Clock {
    /// The time before any access: an epoch at it races with nothing in
    /// its own scope, and a slot never written reads as it.
    pub(super) const ZERO: Clock = Clock(0);

    /// An identity's first own entry. It starts at 1, not 0: a sibling
    /// forked before the identity's first access reads a blank slot for
    /// it, which counts as zero, so the first epoch must outrank that or
    /// it would be mistaken for an unseen one.
    const FIRST: Clock = Clock(1);

    /// The entry after this one.
    fn next(self) -> Clock {
        Clock(self.0 + 1)
    }
}

/// A scope: the root identity from [`VfsRef::acquire`] together with
/// every identity forked from it. Every [`Access`] in the scope holds an
/// `Arc` of this, so the scope dies with its last access.
pub(crate) struct Scope {
    /// The scope's id, for the per-ledger registries.
    pub(super) id: ScopeId,
    /// The number of identities whose accesses still live; the scope ends
    /// at zero. An atomic so a claims check on one thread reads another
    /// scope's liveness without taking its lock (which the checker's own
    /// scope lock would deadlock against).
    pub(super) live: AtomicUsize,
    /// Set when the run that owns the scope ends: the scope has ended
    /// however many accesses the caller still holds. Separate from `live`
    /// so a later release still balances the count.
    closed: AtomicBool,
    /// Per-identity state, behind the scope's own lock.
    inner: Mutex<ScopeInner>,
}

pub(super) struct ScopeInner {
    /// One record per identity ever in the scope, keyed by its
    /// [`ExecId`]. A record whose refs hit zero stays: its clock is the
    /// identity's final clock, which a late join still reads. An identity
    /// ended through [`Scope::end`] keeps no seen snapshot, only its own
    /// entry and fork record, so a later join of it merges just those.
    pub(super) identities: HashMap<ExecId, Identity>,
    /// Next deterministic per-scope ordinal, allocated in attach/fork order.
    next_ordinal: u64,
}

/// One identity's happens-before state.
pub(super) struct Identity {
    /// Deterministic per-scope ordinal (0 for the scope's first identity,
    /// incremented on each fresh attach or fork).
    pub(super) ordinal: u64,
    /// The vector clock's shared snapshot: how much of every other
    /// identity's activity the identity has seen, without its own
    /// entry. Children fork this `Arc` read-only, so a fanout shares
    /// one map instead of copying it per arm.
    pub(super) seen: Arc<HashMap<ExecId, Clock>>,
    /// The fork record: the parent identity and its own entry at fork
    /// time, frozen, chained through the parent's own record. A fresh
    /// acquire has none.
    pub(super) forked: Option<Arc<ForkEdge>>,
    /// The identity's own entry: its logical time, advanced once per
    /// admitted access. Outside the shared snapshot so a fork never
    /// copies the map.
    pub(super) own: Clock,
    /// The accesses holding the identity, however many volumes they
    /// touch through a mounted-handle forward.
    pub(super) refs: usize,
    /// Set when the tool call ends or the last access closes. A saved
    /// acquisition context cannot reopen the identity after that point.
    pub(super) ended: bool,
}

impl Identity {
    /// A fresh identity holding one reference, its own entry at
    /// [`Clock::FIRST`].
    fn fresh(
        ordinal: u64,
        seen: Arc<HashMap<ExecId, Clock>>,
        forked: Option<Arc<ForkEdge>>,
    ) -> Identity {
        Identity {
            ordinal,
            seen,
            forked,
            own: Clock::FIRST,
            refs: 1,
            ended: false,
        }
    }

    /// Refuses an operation on `path` once the identity has ended, before
    /// any claim or backend call.
    fn refuse_if_ended(&self, path: &VfsPath) -> Result<(), VfsError> {
        if self.ended {
            return Err(VfsError::ScopeEnded {
                path: path.to_string(),
            });
        }
        Ok(())
    }
}

/// One frozen fork snapshot: the identity forked from and the parent's
/// own entry at that moment. The `prev` link is the parent's own
/// record, so one identity's view of every ancestor is a walk, not a
/// copy.
pub(super) struct ForkEdge {
    /// The parent the identity forked from.
    parent: ExecId,
    /// The parent's own entry at fork time.
    clock: Clock,
    /// The parent's fork record: the previous generation's snapshot.
    prev: Option<Arc<ForkEdge>>,
}

/// An opaque happens-before snapshot captured at a live child's reply point,
/// so a later delivery joins only work up to that reply.
pub struct ClockSnapshot(Box<View>);

impl fmt::Debug for ClockSnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("ClockSnapshot").finish_non_exhaustive()
    }
}

/// One identity's happens-before view at a claim check: its own entry,
/// the frozen fork chain, and the shared seen snapshot, taken together
/// so one check and its record read one epoch.
pub(super) struct View {
    pub(super) id: ExecId,
    pub(super) ordinal: u64,
    pub(super) own: Clock,
    pub(super) seen: Arc<HashMap<ExecId, Clock>>,
    pub(super) forked: Option<Arc<ForkEdge>>,
}

impl View {
    /// How much of `other`'s progress the view has seen: the identity's
    /// own entry for itself, the frozen fork snapshot for an ancestor,
    /// or the shared seen map for everyone else - whichever is newest.
    pub(super) fn seen_clock(&self, other: ExecId) -> Clock {
        if other == self.id {
            return self.own;
        }
        let mut seen = Clock::ZERO;
        let mut edge = self.forked.as_deref();
        while let Some(record) = edge {
            if record.parent == other {
                seen = seen.max(record.clock);
            }
            edge = record.prev.as_deref();
        }
        seen.max(self.seen.get(&other).copied().unwrap_or(Clock::ZERO))
    }
}

impl Scope {
    /// A fresh scope with no identities yet: its first attach makes it
    /// live.
    pub(crate) fn start() -> Arc<Scope> {
        Arc::new(Scope {
            id: ScopeId::vend(),
            live: AtomicUsize::new(0),
            closed: AtomicBool::new(false),
            inner: Mutex::new(ScopeInner {
                identities: HashMap::new(),
                next_ordinal: 0,
            }),
        })
    }

    /// Poison-safe lock on the scope's identities.
    pub(super) fn lock(&self) -> MutexGuard<'_, ScopeInner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether the scope has ended: its run closed it, or every
    /// identity's last access dropped.
    pub(super) fn ended(&self) -> bool {
        self.closed.load(Ordering::Acquire) || self.live.load(Ordering::Acquire) == 0
    }

    /// Ends the scope for good: its claims are ignored from here on, and
    /// every access still held refuses its next operation.
    pub(crate) fn close(&self) {
        self.closed.store(true, Ordering::Release);
    }

    /// Refuses an operation on `path` once the scope is closed, before
    /// any claim or backend call.
    pub(super) fn refuse_if_closed(&self, path: &VfsPath) -> Result<(), VfsError> {
        if self.closed.load(Ordering::Acquire) {
            return Err(VfsError::ScopeEnded {
                path: path.to_string(),
            });
        }
        Ok(())
    }

    /// Adds one access's reference to `id`: the identity registers fresh
    /// on its first access, and a mounted-handle forward or a store view
    /// of an existing identity joins its scope with one more reference.
    pub(super) fn attach(&self, id: ExecId, path: &VfsPath) -> Result<(), VfsError> {
        self.refuse_if_closed(path)?;
        let mut inner = self.lock();
        let ScopeInner {
            identities,
            next_ordinal,
        } = &mut *inner;
        match identities.entry(id) {
            Entry::Occupied(mut entry) => {
                let identity = entry.get_mut();
                identity.refuse_if_ended(path)?;
                identity.refs += 1;
            }
            Entry::Vacant(entry) => {
                let ordinal = *next_ordinal;
                *next_ordinal += 1;
                entry.insert(Identity::fresh(ordinal, Arc::new(HashMap::new()), None));
                self.live.fetch_add(1, Ordering::AcqRel);
            }
        }
        Ok(())
    }

    /// Forks `child` from `parent`: the child shares the parent's seen
    /// snapshot read-only and records the parent's entry as one frozen
    /// fork step, and the parent's entry advances.
    pub(super) fn fork(
        &self,
        parent: ExecId,
        child: ExecId,
        path: &VfsPath,
    ) -> Result<(), VfsError> {
        let mut inner = self.lock();
        let ordinal = inner.next_ordinal;
        #[expect(
            clippy::expect_used,
            reason = "a live access's identity stays registered until its scope is dropped"
        )]
        let parent_identity = inner
            .identities
            .get_mut(&parent)
            .expect("a live access's identity is registered");
        parent_identity.refuse_if_ended(path)?;
        let child_identity = Identity::fresh(
            ordinal,
            Arc::clone(&parent_identity.seen),
            Some(Arc::new(ForkEdge {
                parent,
                clock: parent_identity.own,
                prev: parent_identity.forked.as_ref().map(Arc::clone),
            })),
        );
        parent_identity.own = parent_identity.own.next();
        inner.next_ordinal += 1;
        inner.identities.insert(child, child_identity);
        self.live.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }

    /// Drops one access's reference to `id`; at zero the identity stops
    /// counting as live and, when it was the scope's last, the scope ends
    /// with it.
    pub(super) fn release(&self, id: ExecId) {
        let mut inner = self.lock();
        if let Some(identity) = inner.identities.get_mut(&id) {
            identity.refs -= 1;
            if identity.refs == 0 {
                // A late join still needs the final clock. Keep the record
                // but refuse new attachments under the same lock as attach.
                identity.ended = true;
                self.live.fetch_sub(1, Ordering::AcqRel);
            }
        }
    }

    /// Merges `child`'s final clock into `owner`'s.
    pub(super) fn join(&self, owner: ExecId, child: ExecId) {
        self.lock().merge(owner, child);
    }

    /// Captures `id`'s current clock and advances `id`'s own entry.
    pub(crate) fn snapshot(&self, id: ExecId) -> Option<ClockSnapshot> {
        let mut inner = self.lock();
        let identity = inner.identities.get_mut(&id)?;
        let view = View {
            id,
            ordinal: identity.ordinal,
            own: identity.own,
            seen: Arc::clone(&identity.seen),
            forked: identity.forked.as_ref().map(Arc::clone),
        };
        identity.own = identity.own.next();
        Some(ClockSnapshot(Box::new(view)))
    }

    /// Merges a captured `snapshot` into `owner`'s happens-before clock.
    pub(crate) fn join_snapshot(&self, owner: ExecId, snapshot: &ClockSnapshot) {
        self.lock().merge_view(owner, &snapshot.0);
    }

    /// Ends `child`, the identity of one tool call.
    pub(crate) fn end(&self, owner: Option<ExecId>, child: ExecId) {
        let mut inner = self.lock();
        if let Some(owner) = owner
            && owner != child
            && let [Some(owner_identity), Some(child_identity)] =
                inner.identities.get_disjoint_mut([&owner, &child])
        {
            child_identity.ended = true;
            let child_own = child_identity.own;
            child_identity.own = child_own.next();
            let child_seen = std::mem::take(&mut child_identity.seen);
            let extra_seen = if Arc::ptr_eq(&owner_identity.seen, &child_seen) {
                drop(child_seen);
                None
            } else {
                Some(child_seen)
            };
            merge_into(
                owner,
                owner_identity,
                child,
                child_own,
                child_identity.forked.as_deref(),
                extra_seen.as_ref(),
            );
            return;
        }
        if let Some(child_identity) = inner.identities.get_mut(&child) {
            child_identity.ended = true;
            child_identity.seen = Arc::default();
        }
    }

    /// Check liveness before inspecting descendants for policy. No
    /// clocks or claims are needed until the operation is admitted.
    pub(super) fn check_active(&self, id: ExecId, path: &VfsPath) -> Result<(), VfsError> {
        self.refuse_if_closed(path)?;
        let inner = self.lock();
        let identity = inner
            .identities
            .get(&id)
            .ok_or_else(|| VfsError::ScopeEnded {
                path: path.to_string(),
            })?;
        identity.refuse_if_ended(path)
    }

    /// The identity's happens-before view.
    pub(super) fn view(&self, id: ExecId, path: &VfsPath) -> Result<View, VfsError> {
        let inner = self.lock();
        #[expect(
            clippy::expect_used,
            reason = "a live access's identity stays registered until its scope is dropped"
        )]
        let identity = inner
            .identities
            .get(&id)
            .expect("a live access's identity is registered");
        identity.refuse_if_ended(path)?;
        Ok(View {
            id,
            ordinal: identity.ordinal,
            own: identity.own,
            seen: Arc::clone(&identity.seen),
            forked: identity.forked.as_ref().map(Arc::clone),
        })
    }

    /// Advances `id`'s own entry past its recorded epoch.
    pub(super) fn advance(&self, id: ExecId, tick: Clock) {
        let mut inner = self.lock();
        if let Some(identity) = inner.identities.get_mut(&id) {
            identity.own = identity.own.max(tick.next());
        }
    }
}

impl ScopeInner {
    fn merge(&mut self, owner: ExecId, child: ExecId) {
        if owner == child {
            return;
        }
        let [Some(owner_identity), Some(child_identity)] =
            self.identities.get_disjoint_mut([&owner, &child])
        else {
            return;
        };
        let child_own = child_identity.own;
        child_identity.own = child_own.next();
        merge_into(
            owner,
            owner_identity,
            child,
            child_own,
            child_identity.forked.as_deref(),
            Some(&child_identity.seen),
        );
    }

    fn merge_view(&mut self, owner: ExecId, child_view: &View) {
        if owner == child_view.id {
            return;
        }
        let Some(owner_identity) = self.identities.get_mut(&owner) else {
            return;
        };
        merge_into(
            owner,
            owner_identity,
            child_view.id,
            child_view.own,
            child_view.forked.as_deref(),
            Some(&child_view.seen),
        );
    }
}

fn merge_into(
    owner: ExecId,
    owner_identity: &mut Identity,
    child: ExecId,
    child_own: Clock,
    child_forked: Option<&ForkEdge>,
    child_seen: Option<&Arc<HashMap<ExecId, Clock>>>,
) {
    let same_seen = child_seen.is_some_and(|seen| Arc::ptr_eq(&owner_identity.seen, seen));
    let owner_seen = Arc::make_mut(&mut owner_identity.seen);
    let slot = owner_seen.entry(child).or_insert(Clock::ZERO);
    *slot = (*slot).max(child_own);
    let mut edge = child_forked;
    while let Some(record) = edge {
        if record.parent != owner {
            let slot = owner_seen.entry(record.parent).or_insert(Clock::ZERO);
            *slot = (*slot).max(record.clock);
        }
        edge = record.prev.as_deref();
    }
    if !same_seen && let Some(seen) = child_seen {
        for (&other, &other_clock) in seen.iter() {
            if other == owner {
                continue;
            }
            let slot = owner_seen.entry(other).or_insert(Clock::ZERO);
            if other_clock > *slot {
                *slot = other_clock;
            }
        }
    }
}

/// The authority over one scope, which [`crate::detail::acquire_scope`] returns
/// beside the scope's root [`Access`].
#[derive(Clone)]
pub struct ScopeHandle(Weak<Scope>);

impl fmt::Debug for ScopeHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("ScopeHandle").finish_non_exhaustive()
    }
}

impl ScopeHandle {
    /// The scope handle on `scope`, for the acquisition that started it.
    pub(super) fn new(scope: &Arc<Scope>) -> ScopeHandle {
        ScopeHandle(Arc::downgrade(scope))
    }

    /// Returns the capability for a new concurrent thread of execution,
    /// forked from `parent`.
    ///
    /// # Errors
    /// Returns [`VfsError::ScopeEnded`] when the scope or `parent`'s tool
    /// call has ended, or an error when the backend refuses to acquire the
    /// child's identity.
    ///
    /// # Panics
    /// Panics when `parent` belongs to another scope.
    #[track_caller]
    pub fn spawn(&self, parent: &Access, origin: Origin) -> Result<Access, VfsError> {
        self.assert_governs(parent);
        parent.spawn(origin)
    }

    /// Merges `child`'s final clock into `owner`'s.
    pub fn join(&self, owner: ExecId, child: ExecId) {
        if let Some(scope) = self.0.upgrade() {
            scope.join(owner, child);
        }
    }

    pub(crate) fn snapshot(&self, id: ExecId) -> Option<ClockSnapshot> {
        self.0.upgrade().and_then(|scope| scope.snapshot(id))
    }

    pub(crate) fn join_snapshot(&self, owner: ExecId, snapshot: &ClockSnapshot) {
        if let Some(scope) = self.0.upgrade() {
            scope.join_snapshot(owner, snapshot);
        }
    }

    /// Ends `child`, the identity of one tool call.
    pub fn end_access(&self, owner: Option<ExecId>, child: ExecId) {
        if let Some(scope) = self.0.upgrade() {
            scope.end(owner, child);
        }
    }

    /// Ends the scope.
    pub fn end(&self) {
        if let Some(scope) = self.0.upgrade() {
            scope.close();
        }
    }

    #[track_caller]
    fn assert_governs(&self, access: &Access) {
        assert!(
            self.0
                .upgrade()
                .is_some_and(|scope| Arc::ptr_eq(&scope, &access.scope)),
            "the access belongs to another scope than this scope handle's"
        );
    }
}

#[cfg(test)]
#[path = "scope_handle-tests.rs"]
mod tests;
