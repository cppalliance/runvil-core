//! The mount table and its builder.
//!
//! A `Router` is itself a [`Vfs`], so routers nest; the public concept
//! is "a `VfsRef` with these mounts," expressed through
//! [`VfsRefBuilder`]. Mounts are fixed at build, so the table is
//! immutable and cheap to `Arc`-share. The routing access resolves the
//! longest-prefix mount per operation, strips the mount prefix so each
//! backend sees a rooted path within its own mount, and acquires each
//! backend's access lazily on first touch.
//!
//! A directory that exists only because a mount sits beneath it, such as
//! `/a` for a mount at `/a/b`, is reported as a directory: it exists,
//! stats as a directory, and lists the mount's next path segment beside
//! whatever its serving backend holds, so a listing from the root walks
//! down to every mount.

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::error::VfsError;
use crate::handle::{CaseFolds, VfsRef};
use crate::observe::{OpEvent, OpSink};
use crate::path::{VfsPath, VfsPathBuf, canonicalize_absolute};
use crate::stat::{Entry, FileType, Stat};
use crate::traits::{AcquireContext, AllowAll, ExecId, Policy, Vfs, VfsAccess};

/// One mounted backend behind a shared lock.
type Mounted = Arc<Mutex<Box<dyn Vfs>>>;

/// The mount table: backends at canonical prefixes, longest prefix
/// wins. Immutable after construction, so it is cheap to `Arc`-share
/// with every routing access the router vends.
pub(crate) type Mounts = BTreeMap<VfsPathBuf, Mounted>;

/// Poison-safe lock on a mounted backend.
fn lock(backend: &Mounted) -> MutexGuard<'_, Box<dyn Vfs>> {
    backend.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Whether the mount at `prefix` serves `path`: the root mount serves
/// everything; any other mount serves itself and its descendants.
pub(crate) fn mount_matches(prefix: &str, path: &str) -> bool {
    if prefix == "/" {
        return true;
    }
    path == prefix
        || path
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// Resolves the longest-prefix mount serving `path`.
fn resolve<'m>(mounts: &'m Mounts, path: &str) -> Option<(&'m VfsPathBuf, &'m Mounted)> {
    mounts
        .iter()
        .filter(|(prefix, _)| mount_matches(prefix.as_str(), path))
        .max_by_key(|(prefix, _)| prefix.as_str().len())
}

/// The path a mounted backend sees: the mount prefix stripped, rooted
/// at the mount. The mount itself is its own root.
fn strip_mount<'a>(prefix: &str, path: &'a str) -> &'a str {
    if prefix == "/" {
        return path;
    }
    match path.strip_prefix(prefix) {
        Some("") => "/",
        Some(rest) => rest,
        None => path, // unreachable: resolve() matched the prefix
    }
}

/// A root mount sees the original path. A matching non-root mount removes
/// whole components from a canonical path, leaving either `/` or a canonical
/// suffix. Only that shorter path needs a new owner.
fn mount_path<'a>(prefix: &VfsPathBuf, path: &'a VfsPath) -> Cow<'a, VfsPath> {
    if prefix.as_str() == "/" {
        Cow::Borrowed(path)
    } else {
        Cow::Owned(VfsPath::from_canonical(strip_mount(
            prefix.as_str(),
            path.as_str(),
        )))
    }
}

/// Restores the mount prefix on a path a backend returned, so callers
/// see full virtual paths.
pub(crate) fn rejoin(prefix: &str, path: &str) -> String {
    if prefix == "/" {
        return path.to_owned();
    }
    if path == "/" {
        return prefix.to_owned();
    }
    format!("{prefix}{path}")
}

/// Restore the backend's structured path, including a failing parent or
/// destination. Keep opaque explanations and non-path values as supplied.
fn mounted_error(prefix: &str, mut error: VfsError) -> VfsError {
    if prefix != "/"
        && let Some((path, _)) = error.path_fields()
        && path.starts_with('/')
    {
        if path == "/" {
            path.clear();
            path.push_str(prefix);
        } else {
            path.insert_str(0, prefix);
        }
    }
    error
}

/// The mount table. Backends install at prefixes; longest prefix wins.
/// A Router is itself a [`Vfs`], so routers nest. Crate-private: the
/// public concept is "a `VfsRef` with these mounts," expressed through
/// [`VfsRefBuilder`]; privacy enforces mounts-fixed-at-construction,
/// since nobody outside the crate can hold one.
pub(crate) struct Router {
    mounts: Arc<Mounts>,
}

impl Router {
    pub(crate) fn new(mounts: Mounts) -> Router {
        Router {
            mounts: Arc::new(mounts),
        }
    }
}

impl Vfs for Router {
    fn acquire(&mut self, cx: &AcquireContext) -> Result<Box<dyn VfsAccess>, VfsError> {
        Ok(Box::new(RoutingAccess {
            cx: cx.clone(),
            mounts: Arc::clone(&self.mounts),
            acquired: RefCell::new(BTreeMap::new()),
        }))
    }

    fn release(&mut self, id: ExecId) -> Result<(), VfsError> {
        let _ = id;
        Ok(())
    }
}

/// One identity's session with the router. Resolves the longest-prefix
/// mount per operation and acquires each backend's access lazily on
/// first touch of that mount.
struct RoutingAccess {
    /// The caller's context, passed to each mount's lazy acquire.
    cx: AcquireContext,
    mounts: Arc<Mounts>,
    /// Per-mount sessions, keyed by mount prefix. `RefCell` because
    /// read-only trait methods take `&self`; the enclosing capability
    /// serializes every call, so the cell is never contended.
    acquired: RefCell<BTreeMap<VfsPathBuf, Box<dyn VfsAccess>>>,
}

impl RoutingAccess {
    /// Resolves the mount serving `path`.
    fn mount_for(&self, path: &VfsPath) -> Result<(&VfsPathBuf, &Mounted), VfsError> {
        resolve(&self.mounts, path.as_str()).ok_or_else(|| VfsError::NotFound {
            path: path.to_string(),
        })
    }

    /// Runs `op` against the session of the resolved `(prefix, backend)`,
    /// acquiring that session on first touch.
    fn with_resolved<R>(
        &self,
        prefix: &VfsPathBuf,
        backend: &Mounted,
        op: impl FnOnce(&mut dyn VfsAccess) -> Result<R, VfsError>,
    ) -> Result<R, VfsError> {
        let mut acquired = self.acquired.borrow_mut();
        let session = if let Some(session) = acquired.get_mut(prefix) {
            session
        } else {
            let session = lock(backend).acquire(&self.cx)?;
            acquired.entry(prefix.clone()).or_insert(session)
        };
        op(session.as_mut()).map_err(|error| mounted_error(prefix.as_str(), error))
    }

    /// Resolves `path`'s mount once, strips the mount prefix, and runs `op`.
    fn read_mount<R>(
        &self,
        path: &VfsPath,
        op: impl FnOnce(&mut dyn VfsAccess, &VfsPath) -> Result<R, VfsError>,
    ) -> Result<R, VfsError> {
        let (prefix, backend) = self.mount_for(path)?;
        let stripped = mount_path(prefix, path);
        self.with_resolved(prefix, backend, |session| op(session, &stripped))
    }

    /// Resolves `path`'s mount once, checks that it is writable, strips the
    /// mount prefix, and runs `op`.
    fn write_mount<R>(
        &self,
        path: &VfsPath,
        op: impl FnOnce(&mut dyn VfsAccess, &VfsPath) -> Result<R, VfsError>,
    ) -> Result<R, VfsError> {
        let (prefix, backend) = self.mount_for(path)?;
        Self::ensure_writable(backend, path)?;
        let stripped = mount_path(prefix, path);
        self.with_resolved(prefix, backend, |session| op(session, &stripped))
    }

    fn ensure_writable(backend: &Mounted, path: &VfsPath) -> Result<(), VfsError> {
        if lock(backend).read_only() {
            return Err(VfsError::ReadOnly {
                path: path.to_string(),
            });
        }
        Ok(())
    }

    /// Resolves both paths of a two-path operation, checking write flags and
    /// same-mount requirement before running `op`.
    fn two_path_mount<R>(
        &self,
        from: &VfsPath,
        to: &VfsPath,
        op_name: &str,
        write_from: bool,
        op: impl FnOnce(&mut dyn VfsAccess, &VfsPath, &VfsPath) -> Result<R, VfsError>,
    ) -> Result<R, VfsError> {
        let (from_prefix, from_backend) = self.mount_for(from)?;
        if write_from {
            Self::ensure_writable(from_backend, from)?;
        }
        let (to_prefix, to_backend) = self.mount_for(to)?;
        Self::ensure_writable(to_backend, to)?;
        if from_prefix != to_prefix {
            return Err(VfsError::CrossMount {
                path: from.to_string(),
                detail: format!(
                    "{op_name} needs one mount, but {from} is served by the mount at {from_prefix} \
                     and {to} by the mount at {to_prefix}"
                ),
            });
        }
        let from_stripped = mount_path(from_prefix, from);
        let to_stripped = mount_path(to_prefix, to);
        self.with_resolved(from_prefix, from_backend, |session| {
            op(session, &from_stripped, &to_stripped)
        })
    }

    /// The names of the directories that `path` has only because a mount
    /// sits beneath it: the next path segment of every mount prefix below
    /// `path`, sorted and without repeats. A mount at `/a/b` gives `/` the
    /// name `a` and `/a` the name `b`, and gives `/a/b` and `/a/b/c` none.
    fn mount_children(&self, path: &VfsPath) -> Vec<String> {
        let below = path.as_str();
        let mut names = BTreeSet::new();
        for prefix in self.mounts.keys() {
            let rest = if below == "/" {
                prefix.as_str().strip_prefix('/')
            } else {
                prefix
                    .as_str()
                    .strip_prefix(below)
                    .and_then(|rest| rest.strip_prefix('/'))
            };
            if let Some(name) = rest.and_then(|rest| rest.split('/').next())
                && !name.is_empty()
            {
                names.insert(name.to_owned());
            }
        }
        names.into_iter().collect()
    }

    /// Runs a glob through the mount serving `pattern` and restores the
    /// mount prefix on every match.
    fn glob_through(
        &self,
        pattern: &str,
        glob: impl FnOnce(&mut dyn VfsAccess, &str) -> Result<Vec<String>, VfsError>,
    ) -> Result<Vec<String>, VfsError> {
        let canonical = canonicalize_absolute(pattern)?;
        let (prefix, backend) = self.mount_for(&canonical)?;
        let scoped = strip_mount(prefix.as_str(), canonical.as_str());
        let mut matches = self.with_resolved(prefix, backend, |session| glob(session, scoped))?;
        if prefix.as_str() != "/" {
            for path in &mut matches {
                *path = rejoin(prefix.as_str(), path);
            }
        }
        Ok(matches)
    }
}

impl VfsAccess for RoutingAccess {
    fn read(&self, path: &VfsPath) -> Result<Vec<u8>, VfsError> {
        self.read_mount(path, |session, stripped| session.read(stripped))
    }

    fn read_range(&self, path: &VfsPath, offset: u64, len: u64) -> Result<Vec<u8>, VfsError> {
        self.read_mount(path, |session, stripped| {
            session.read_range(stripped, offset, len)
        })
    }

    fn write(&mut self, path: &VfsPath, contents: &[u8]) -> Result<(), VfsError> {
        self.write_mount(path, |session, stripped| session.write(stripped, contents))
    }

    fn append(&mut self, path: &VfsPath, contents: &[u8]) -> Result<(), VfsError> {
        self.write_mount(path, |session, stripped| session.append(stripped, contents))
    }

    fn remove(&mut self, path: &VfsPath, recursive: bool) -> Result<(), VfsError> {
        self.write_mount(path, |session, stripped| {
            session.remove(stripped, recursive)
        })
    }

    fn exists(&self, path: &VfsPath) -> Result<bool, VfsError> {
        match self.read_mount(path, |session, stripped| session.exists(stripped)) {
            Ok(false) | Err(VfsError::NotFound { .. }) if !self.mount_children(path).is_empty() => {
                Ok(true)
            }
            served => served,
        }
    }

    fn glob(&self, pattern: &str) -> Result<Vec<String>, VfsError> {
        self.glob_through(pattern, |session, scoped| session.glob(scoped))
    }

    fn glob_kind(&self, pattern: &str, dirs_only: bool) -> Result<Vec<String>, VfsError> {
        self.glob_through(pattern, |session, scoped| {
            session.glob_kind(scoped, dirs_only)
        })
    }

    fn list(&self, path: &VfsPath) -> Result<Vec<Entry>, VfsError> {
        let served = self.read_mount(path, |session, stripped| session.list(stripped));
        let children = self.mount_children(path);
        if children.is_empty() {
            return served;
        }
        let mut entries = match served {
            Ok(entries) => entries,
            Err(VfsError::NotFound { .. }) => Vec::new(),
            Err(other) => return Err(other),
        };
        let before = entries.len();
        for name in children {
            if entries.iter().all(|entry| entry.name != name) {
                entries.push(Entry::new(name, Stat::new(FileType::Directory, 0)));
            }
        }
        if entries.len() != before {
            entries.sort_by(|left, right| left.name.cmp(&right.name));
        }
        Ok(entries)
    }

    fn stat(&self, path: &VfsPath) -> Result<Stat, VfsError> {
        match self.read_mount(path, |session, stripped| session.stat(stripped)) {
            Err(VfsError::NotFound { .. }) if !self.mount_children(path).is_empty() => {
                Ok(Stat::new(FileType::Directory, 0))
            }
            served => served,
        }
    }

    fn mkdir(&mut self, path: &VfsPath, recursive: bool) -> Result<(), VfsError> {
        self.write_mount(path, |session, stripped| session.mkdir(stripped, recursive))
    }

    fn rename(&mut self, from: &VfsPath, to: &VfsPath) -> Result<(), VfsError> {
        self.two_path_mount(
            from,
            to,
            "rename",
            true,
            |session, from_stripped, to_stripped| session.rename(from_stripped, to_stripped),
        )
    }

    fn copy(&mut self, from: &VfsPath, to: &VfsPath) -> Result<(), VfsError> {
        self.two_path_mount(
            from,
            to,
            "copy",
            false,
            |session, from_stripped, to_stripped| session.copy(from_stripped, to_stripped),
        )
    }

    fn str_replace(&mut self, path: &VfsPath, old: &str, new: &str) -> Result<(), VfsError> {
        self.write_mount(path, |session, stripped| {
            session.str_replace(stripped, old, new)
        })
    }

    fn symlink(&mut self, target: &VfsPath, link: &VfsPath) -> Result<(), VfsError> {
        self.write_mount(link, |session, stripped| session.symlink(target, stripped))
    }

    fn read_link(&self, path: &VfsPath) -> Result<VfsPathBuf, VfsError> {
        self.read_mount(path, |session, stripped| session.read_link(stripped))
    }

    fn chmod(&mut self, path: &VfsPath, mode: u32) -> Result<(), VfsError> {
        self.write_mount(path, |session, stripped| session.chmod(stripped, mode))
    }

    fn close(&mut self) -> Result<(), VfsError> {
        let mut outcome = Ok(());
        for (prefix, mut session) in std::mem::take(self.acquired.get_mut()) {
            let closed = session.close();
            drop(session);
            let released = match self.mounts.get(&prefix) {
                Some(backend) => lock(backend).release(self.cx.id()),
                None => Ok(()),
            };
            outcome = outcome.and(closed).and(released);
        }
        outcome
    }
}

impl Drop for RoutingAccess {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

/// A builder that mounts backends at path prefixes and then builds a
/// [`VfsRef`] over them.
///
/// The mount table is fixed for good when [`VfsRefBuilder::build`]
/// runs, so it is cheap to share through an `Arc`.
pub struct VfsRefBuilder {
    mounts: Mounts,
    policy: Option<Arc<dyn Policy + Sync>>,
    sink: Option<OpSink>,
    folds: CaseFolds,
    /// Whether the built handle checks claims. Only this crate sets it,
    /// for a store.
    checks_claims: bool,
}

impl fmt::Debug for VfsRefBuilder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VfsRefBuilder").finish_non_exhaustive()
    }
}

impl VfsRefBuilder {
    pub(crate) fn new() -> VfsRefBuilder {
        VfsRefBuilder {
            mounts: BTreeMap::new(),
            policy: None,
            sink: None,
            folds: CaseFolds::default(),
            checks_claims: false,
        }
    }

    /// Makes the built handle check claims, consuming and returning the
    /// builder: each operation through it claims its region, and one that
    /// conflicts with an operation not ordered before it is refused.
    #[must_use]
    pub(crate) fn checking_claims(mut self) -> VfsRefBuilder {
        self.checks_claims = true;
        self
    }

    /// Mounts `backend` at `prefix`, consuming and returning the
    /// builder.
    ///
    /// The root prefix `/` serves the whole namespace. A longer prefix
    /// shadows a shorter one, so the longest matching prefix serves
    /// each path.
    ///
    /// # Panics
    /// Panics when `prefix` is not an absolute virtual path or a mount
    /// already sits at `prefix`: both are construction-time bugs.
    #[must_use]
    #[track_caller]
    pub fn mount(mut self, prefix: &str, backend: impl Vfs + 'static) -> VfsRefBuilder {
        let canonical = self.free_prefix(prefix);
        self.folds = self
            .folds
            .with(&CaseFolds::of(canonical.as_str(), &backend));
        self.mounts
            .insert(canonical, Arc::new(Mutex::new(Box::new(backend))));
        self
    }

    /// Canonicalizes the mount prefix `prefix` and checks that no mount
    /// sits there yet.
    #[track_caller]
    fn free_prefix(&self, prefix: &str) -> VfsPathBuf {
        let canonical = match canonicalize_absolute(prefix) {
            Ok(canonical) => canonical.to_buf(),
            Err(err) => panic!("invalid mount prefix {prefix:?}: {err}"),
        };
        assert!(
            !self.mounts.contains_key(&canonical),
            "a mount already sits at {prefix:?}"
        );
        canonical
    }

    /// Installs the policy consulted on every operation, consuming and
    /// returning the builder. The default is [`AllowAll`].
    ///
    /// [`AllowAll`]: crate::AllowAll
    #[must_use]
    pub fn policy(mut self, policy: impl Policy + Sync + 'static) -> VfsRefBuilder {
        self.policy = Some(Arc::new(policy));
        self
    }

    /// Installs a callback that observes operations, consuming and
    /// returning the builder.
    #[must_use]
    pub fn on_op(mut self, sink: impl Fn(OpEvent<'_>) + Send + Sync + 'static) -> VfsRefBuilder {
        self.sink = Some(Arc::new(sink));
        self
    }

    /// Builds the handle with the installed mounts, policy, and
    /// operation sink.
    #[must_use]
    pub fn build(self) -> VfsRef {
        let policy = self.policy.unwrap_or_else(|| Arc::new(AllowAll));
        VfsRef::from_router(
            Router::new(self.mounts),
            policy,
            self.sink,
            self.folds,
            self.checks_claims,
        )
    }
}

#[cfg(test)]
#[path = "router-tests.rs"]
mod tests;
