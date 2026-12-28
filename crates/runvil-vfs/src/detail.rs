//! Engine-only helpers for scopes and clock snapshots, outside the facade crates.

pub use crate::handle::ClockSnapshot;
use crate::{Access, ExecId, Origin, ScopeHandle, VfsError, VfsRef};

/// Acquires an `Access` capability for a new serial thread of execution,
/// beside the [`ScopeHandle`] on the scope it starts.
///
/// # Errors
/// Returns an error when the backend refuses to acquire the identity.
pub fn acquire_scope(vfs: &VfsRef, origin: Origin) -> Result<(Access, ScopeHandle), VfsError> {
    vfs.acquire_scope(origin)
}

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
