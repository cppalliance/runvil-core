//! Engine-only helpers for scope clock snapshots, outside both facade crates.

pub use crate::handle::ClockSnapshot;
use crate::{ExecId, ScopeHandle};

/// Captures `id`'s vector clock at a reply point and advances `id`'s own
/// clock so work `id` performs afterward remains unordered with its owner
/// until a later join.
#[must_use]
pub fn snapshot_scope(scope: &ScopeHandle, id: ExecId) -> Option<ClockSnapshot> {
    scope.snapshot(id)
}

/// Merges a captured [`ClockSnapshot`] into `owner`'s happens-before clock
/// without including work the child performed after the snapshot.
pub fn join_snapshot(scope: &ScopeHandle, owner: ExecId, snapshot: &ClockSnapshot) {
    scope.join_snapshot(owner, snapshot);
}
