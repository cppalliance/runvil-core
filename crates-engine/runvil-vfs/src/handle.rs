//! The cloneable handle, the RAII capability, the store, and the
//! happens-before claims ledger.
//!
//! [`VfsRef`] is the public handle: an `Arc`-shared volume pairing one
//! backend with the claims ledger, behind poison-safe locks. [`Access`]
//! is the RAII capability vended by [`VfsRef::acquire`]: it canonicalizes
//! paths at receipt, consults the handle's policy, admits the operation,
//! and locks the backend's access object per call.

mod claims;
pub(crate) use claims::path_segments;
mod scope;
#[cfg(test)]
mod tests;

use std::any::Any;
use std::fmt::{self, Write as _};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::error::{PathReason, VfsError};
use crate::glob::validate_glob_pattern;
use crate::memory::MemoryBackend;
use crate::observe::{OpEvent, OpSink, Origin};
use crate::path::{VfsPath, canonicalize, canonicalize_absolute};
use crate::real::RealBackend;
use crate::router::{Mounts, Router, VfsRefBuilder, mount_matches, rejoin};
use crate::stat::{Entry, FileType, Stat};
use crate::traits::{AcquireContext, AllowAll, ExecId, Op, Policy, Verdict, Vfs, VfsAccess};
use crate::vfs_op::{VfsOp, VfsOutcome};
use claims::Claims;
pub(crate) use scope::Scope;
pub use scope::{ClockSnapshot, ScopeHandle};

/// Which mount prefixes of one handle fold case.
#[derive(Clone, Default)]
pub(crate) struct CaseFolds {
    /// Each mount prefix, canonical, and whether the paths it serves fold.
    mounts: Arc<[(String, bool)]>,
    /// Whether any prefix folds: when none does, keys are the paths.
    any: bool,
}

impl CaseFolds {
    /// The folds of `backend` mounted at `prefix`.
    pub(crate) fn of(prefix: &str, backend: &dyn Any) -> CaseFolds {
        if let Some(real) = backend.downcast_ref::<RealBackend>() {
            return CaseFolds::from_mounts(vec![(prefix.to_owned(), real.folds_case())]);
        }
        if let Some(handle) = backend.downcast_ref::<VfsRef>() {
            let moved = handle
                .volume
                .folds
                .mounts
                .iter()
                .map(|(inner, folds)| (rejoin(prefix, inner), *folds))
                .collect();
            return CaseFolds::from_mounts(moved);
        }
        CaseFolds::from_mounts(vec![(prefix.to_owned(), false)])
    }

    /// These folds and `other`'s, as one mount table holding both.
    pub(crate) fn with(&self, other: &CaseFolds) -> CaseFolds {
        let mut mounts: Vec<(String, bool)> =
            Vec::with_capacity(self.mounts.len() + other.mounts.len());
        mounts.extend(
            self.mounts
                .iter()
                .filter(|(prefix, _)| other.mounts.iter().all(|(theirs, _)| theirs != prefix))
                .cloned(),
        );
        mounts.extend(other.mounts.iter().cloned());
        CaseFolds::from_mounts(mounts)
    }

    /// The claim key of `path`.
    pub(crate) fn key(&self, path: &VfsPath) -> VfsPath {
        if !self.any {
            return path.clone();
        }
        let text = path.as_str();
        let serving = self
            .mounts
            .iter()
            .filter(|(prefix, _)| mount_matches(prefix, text))
            .max_by_key(|(prefix, _)| prefix.len());
        let Some((prefix, true)) = serving else {
            return path.clone();
        };
        let (kept, below) = text.split_at(if prefix == "/" { 0 } else { prefix.len() });
        let folded = below.to_lowercase();
        if folded == below {
            return path.clone();
        }
        VfsPath::from_canonical(&format!("{kept}{folded}"))
    }

    fn from_mounts(mounts: Vec<(String, bool)>) -> CaseFolds {
        let any = mounts.iter().any(|(_, folds)| *folds);
        CaseFolds {
            mounts: mounts.into(),
            any,
        }
    }
}

/// One mounted filesystem instance: its backend and the ledger of who is
/// touching what.
struct Volume {
    backend: Arc<Mutex<Box<dyn Vfs>>>,
    fresh_default: AtomicBool,
    claims: Arc<Claims>,
    checks_claims: bool,
    sink: Option<OpSink>,
    folds: CaseFolds,
}

/// A cloneable handle to a virtual filesystem: one backend, and the
/// policy consulted on every operation.
#[derive(Clone)]
pub struct VfsRef {
    volume: Arc<Volume>,
    policy: Arc<dyn Policy + Sync>,
}

impl fmt::Debug for VfsRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VfsRef").finish_non_exhaustive()
    }
}

/// The default handle has one mount: an empty in-memory backend at `/`.
impl Default for VfsRef {
    fn default() -> VfsRef {
        let files = VfsRef::builder().mount("/", MemoryBackend::new()).build();
        files.volume.fresh_default.store(true, Ordering::Relaxed);
        files
    }
}

impl VfsRef {
    /// Whether this is the sole handle to an unused default memory volume.
    ///
    /// Explicit backends, builders and overlays always return `false`.
    /// Acquiring access through any clone permanently ends freshness, even
    /// if that access is later closed. This check never queries a backend.
    #[must_use]
    pub fn is_fresh_default(&self) -> bool {
        Arc::strong_count(&self.volume) == 1 && self.volume.fresh_default.load(Ordering::Acquire)
    }

    /// Returns a handle over `backend` with the [`AllowAll`] policy.
    #[must_use]
    pub fn new(backend: impl Vfs + 'static) -> VfsRef {
        Self::with_policy(backend, AllowAll)
    }

    /// Returns a handle over `backend` that consults `policy` on every
    /// operation.
    #[must_use]
    pub(crate) fn with_policy(
        backend: impl Vfs + 'static,
        policy: impl Policy + Sync + 'static,
    ) -> VfsRef {
        let folds = CaseFolds::of("/", &backend);
        VfsRef {
            volume: Arc::new(Volume {
                backend: Arc::new(Mutex::new(Box::new(backend))),
                fresh_default: AtomicBool::new(false),
                claims: Arc::new(Claims::new()),
                checks_claims: false,
                sink: None,
                folds,
            }),
            policy: Arc::new(policy),
        }
    }

    /// Returns a builder for installing mounts.
    #[must_use]
    pub fn builder() -> VfsRefBuilder {
        VfsRefBuilder::new()
    }

    /// Returns a new handle that mounts `backend` at `prefix` on top of
    /// this handle's namespace.
    ///
    /// # Panics
    /// Panics when `prefix` is not an absolute virtual path or is the root.
    #[must_use]
    #[track_caller]
    pub fn overlay(&self, prefix: &str, backend: impl Vfs + 'static) -> VfsRef {
        let canonical = match canonicalize_absolute(prefix) {
            Ok(canonical) => canonical,
            Err(err) => panic!("invalid overlay prefix {prefix:?}: {err}"),
        };
        assert!(
            canonical.as_str() != "/",
            "an overlay at / would replace the base entirely; use VfsRef::new instead"
        );
        let folds = self
            .volume
            .folds
            .with(&CaseFolds::of(canonical.as_str(), &backend));
        let mut mounts = Mounts::new();
        mounts.insert(
            VfsPath::root().to_buf(),
            Arc::new(Mutex::new(Box::new(self.clone()))),
        );
        mounts.insert(canonical.to_buf(), Arc::new(Mutex::new(Box::new(backend))));
        VfsRef {
            volume: Arc::new(Volume {
                backend: Arc::new(Mutex::new(Box::new(Router::new(mounts)))),
                fresh_default: AtomicBool::new(false),
                claims: Arc::clone(&self.volume.claims),
                checks_claims: self.volume.checks_claims,
                sink: self.volume.sink.as_ref().map(Arc::clone),
                folds,
            }),
            policy: Arc::clone(&self.policy),
        }
    }

    /// Acquires an `Access` capability for a new serial thread of execution.
    ///
    /// # Errors
    /// Returns an error when the backend refuses to acquire the identity.
    pub fn acquire(&self, origin: Origin) -> Result<Access, VfsError> {
        self.acquire_with(
            &AcquireContext::new(ExecId::vend(), Scope::start()),
            Some(origin),
        )
    }

    /// Acquires an `Access` capability for a new serial thread of
    /// execution, beside the [`ScopeHandle`] on the scope it starts.
    ///
    /// # Errors
    /// Returns an error when the backend refuses to acquire the identity.
    pub fn acquire_scope(&self, origin: Origin) -> Result<(Access, ScopeHandle), VfsError> {
        let access = self.acquire(origin)?;
        let scope = ScopeHandle::new(&access.scope);
        Ok((access, scope))
    }

    fn acquire_with(
        &self,
        cx: &AcquireContext,
        origin: Option<Origin>,
    ) -> Result<Access, VfsError> {
        self.acquire_access(cx, || origin, false)
    }

    fn acquire_access(
        &self,
        cx: &AcquireContext,
        origin: impl FnOnce() -> Option<Origin>,
        store_view: bool,
    ) -> Result<Access, VfsError> {
        if self.volume.fresh_default.load(Ordering::Relaxed) {
            self.volume.fresh_default.store(false, Ordering::Release);
        }
        let scope = self.join_scope(cx)?;
        let inner = match self.backend().acquire(cx) {
            Ok(inner) => inner,
            Err(err) => {
                scope.release(cx.id());
                return Err(err);
            }
        };
        Ok(Access {
            id: cx.id(),
            origin: origin(),
            store_view,
            volume: Arc::clone(&self.volume),
            policy: Arc::clone(&self.policy),
            scope,
            inner: Mutex::new(inner),
            released: false,
        })
    }

    fn join_scope(&self, cx: &AcquireContext) -> Result<Arc<Scope>, VfsError> {
        let scope = Arc::clone(cx.scope());
        scope.attach(cx.id(), &VfsPath::root())?;
        if self.volume.checks_claims {
            self.volume.claims.register_scope(&scope);
        }
        Ok(scope)
    }

    pub(crate) fn from_router(
        router: Router,
        policy: Arc<dyn Policy + Sync>,
        sink: Option<OpSink>,
        folds: CaseFolds,
        checks_claims: bool,
    ) -> VfsRef {
        VfsRef {
            volume: Arc::new(Volume {
                backend: Arc::new(Mutex::new(Box::new(router))),
                fresh_default: AtomicBool::new(false),
                claims: Arc::new(Claims::new()),
                checks_claims,
                sink,
                folds,
            }),
            policy,
        }
    }

    fn backend(&self) -> MutexGuard<'_, Box<dyn Vfs>> {
        self.volume
            .backend
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

impl Vfs for VfsRef {
    fn acquire(&mut self, cx: &AcquireContext) -> Result<Box<dyn VfsAccess>, VfsError> {
        Ok(Box::new(HandleAccess(self.acquire_with(cx, None)?)))
    }

    fn release(&mut self, id: ExecId) -> Result<(), VfsError> {
        let _ = id;
        Ok(())
    }

    fn read_only(&self) -> bool {
        self.backend().read_only()
    }
}

struct HandleAccess(Access);

impl VfsAccess for HandleAccess {
    fn read(&self, path: &VfsPath) -> Result<Vec<u8>, VfsError> {
        self.0.read(path.as_str())
    }

    fn read_range(&self, path: &VfsPath, offset: u64, len: u64) -> Result<Vec<u8>, VfsError> {
        self.0.read_range(path.as_str(), offset, len)
    }

    fn write(&mut self, path: &VfsPath, contents: &[u8]) -> Result<(), VfsError> {
        self.0.write(path.as_str(), contents)
    }

    fn append(&mut self, path: &VfsPath, contents: &[u8]) -> Result<(), VfsError> {
        self.0.append(path.as_str(), contents)
    }

    fn remove(&mut self, path: &VfsPath, recursive: bool) -> Result<(), VfsError> {
        self.0.remove_present(path.as_str(), recursive)
    }

    fn exists(&self, path: &VfsPath) -> Result<bool, VfsError> {
        self.0.exists(path.as_str())
    }

    fn glob(&self, pattern: &str) -> Result<Vec<String>, VfsError> {
        self.0.glob(pattern)
    }

    fn glob_kind(&self, pattern: &str, dirs_only: bool) -> Result<Vec<String>, VfsError> {
        self.0.glob_pattern(pattern, dirs_only)
    }

    fn list(&self, path: &VfsPath) -> Result<Vec<Entry>, VfsError> {
        self.0.list(path.as_str())
    }

    fn stat(&self, path: &VfsPath) -> Result<Stat, VfsError> {
        self.0.stat(path.as_str())
    }

    fn mkdir(&mut self, path: &VfsPath, recursive: bool) -> Result<(), VfsError> {
        self.0.mkdir(path.as_str(), recursive)
    }

    fn rename(&mut self, from: &VfsPath, to: &VfsPath) -> Result<(), VfsError> {
        self.0.rename(from.as_str(), to.as_str())
    }

    fn copy(&mut self, from: &VfsPath, to: &VfsPath) -> Result<(), VfsError> {
        self.0.copy(from.as_str(), to.as_str())
    }

    fn str_replace(&mut self, path: &VfsPath, old: &str, new: &str) -> Result<(), VfsError> {
        self.0.str_replace(path.as_str(), old, new)
    }

    fn close(&mut self) -> Result<(), VfsError> {
        self.0.release()
    }
}

/// A capability that performs filesystem operations through a `VfsRef`
/// as one identity.
#[must_use = "an acquire dropped immediately is a bug: the capability is its identity, which ends with it"]
pub struct Access {
    id: ExecId,
    origin: Option<Origin>,
    store_view: bool,
    volume: Arc<Volume>,
    policy: Arc<dyn Policy + Sync>,
    scope: Arc<Scope>,
    inner: Mutex<Box<dyn VfsAccess>>,
    released: bool,
}

impl fmt::Debug for Access {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Access")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

impl Access {
    /// Drops this access's reference to its identity, as dropping the
    /// access does, and reports what the release failed to do.
    ///
    /// # Errors
    /// Returns the first failure among the backend sessions' releases.
    pub fn close(mut self) -> Result<(), VfsError> {
        self.release()
    }

    fn release(&mut self) -> Result<(), VfsError> {
        if std::mem::replace(&mut self.released, true) {
            return Ok(());
        }
        let session = self
            .inner
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
            .close()
            .map_err(|err| self.relativize(err));
        self.scope.release(self.id);
        let backend = self.backend().release(self.id);
        session.and(backend)
    }

    pub(crate) fn spawn(&self, origin: Origin) -> Result<Access, VfsError> {
        let root = VfsPath::root();
        self.scope.refuse_if_closed(&root)?;
        let id = ExecId::vend();
        self.scope.fork(self.id, id, &root)?;
        let inner = match self
            .backend()
            .acquire(&AcquireContext::new(id, Arc::clone(&self.scope)))
        {
            Ok(inner) => inner,
            Err(err) => {
                self.scope.release(id);
                return Err(err);
            }
        };
        Ok(Access {
            id,
            origin: Some(origin),
            store_view: self.store_view,
            volume: Arc::clone(&self.volume),
            policy: Arc::clone(&self.policy),
            scope: Arc::clone(&self.scope),
            inner: Mutex::new(inner),
            released: false,
        })
    }

    /// The identity every operation through this capability is attributed to.
    #[must_use]
    pub const fn id(&self) -> ExecId {
        self.id
    }

    fn admit(
        &self,
        claim: impl FnOnce(&Claims, &Scope, ExecId, &VfsPath) -> Result<(), VfsError>,
        path: &VfsPath,
    ) -> Result<(), VfsError> {
        self.scope
            .refuse_if_closed(path)
            .and_then(|()| {
                if self.volume.checks_claims {
                    claim(
                        &self.volume.claims,
                        &self.scope,
                        self.id,
                        &self.claim_key(path),
                    )
                } else {
                    self.scope.view(self.id, path).map(drop)
                }
            })
            .map_err(|err| self.relativize(err))
    }

    fn claim_key(&self, path: &VfsPath) -> VfsPath {
        self.volume.folds.key(path)
    }

    fn relativize(&self, err: VfsError) -> VfsError {
        if self.store_view {
            relativize_error(err)
        } else {
            err
        }
    }

    fn gate(&self, op: Op, path: &str) -> Result<VfsPath, VfsError> {
        if self.store_view {
            validate_store_path(path)?;
        }
        let path = canonicalize(path)?;
        self.check_policy(op, &path)
            .map_err(|err| self.relativize(err))?;
        Ok(path)
    }

    fn gate_parts(&self, from: &VfsPath, to: &VfsPath) -> Result<(), VfsError> {
        self.check_policy(Op::Read, from)
            .and_then(|()| self.check_policy(Op::Write, to))
            .map_err(|err| self.relativize(err))
    }

    fn check_policy(&self, op: Op, path: &VfsPath) -> Result<(), VfsError> {
        match self.policy.check(op, path) {
            Verdict::Allow => Ok(()),
            Verdict::Deny(reason) => Err(VfsError::PermissionDenied {
                path: path.to_string(),
                reason,
            }),
            Verdict::Ask(reason) => Err(VfsError::ApprovalRequired {
                path: path.to_string(),
                reason,
            }),
        }
    }

    fn check_descendants(&self, op: Op, root: &VfsPath) -> Result<(), VfsError> {
        let descendants = self.with_inner(|inner| collect_descendants(inner, root))?;
        for path in descendants {
            self.check_policy(op, &path)
                .map_err(|err| self.relativize(err))?;
        }
        Ok(())
    }

    fn fire(&self, op: Op, path: &VfsPath) {
        let (Some(sink), Some(origin)) = (&self.volume.sink, &self.origin) else {
            return;
        };
        sink(OpEvent { op, path, origin });
    }

    fn with_inner<R>(
        &self,
        f: impl FnOnce(&mut dyn VfsAccess) -> Result<R, VfsError>,
    ) -> Result<R, VfsError> {
        let mut guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        f(guard.as_mut()).map_err(|err| self.relativize(err))
    }

    fn backend(&self) -> MutexGuard<'_, Box<dyn Vfs>> {
        self.volume
            .backend
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn gate_one<R>(
        &self,
        op: Op,
        path: &str,
        claim: fn(&Claims, &Scope, ExecId, &VfsPath) -> Result<(), VfsError>,
        run: impl FnOnce(&mut dyn VfsAccess, &VfsPath) -> Result<R, VfsError>,
    ) -> Result<R, VfsError> {
        let path = self.gate(op, path)?;
        self.admit(claim, &path)?;
        self.fire(op, &path);
        self.with_inner(|inner| run(inner, &path))
    }

    fn gate_two(
        &self,
        op: Op,
        from: &str,
        to: &str,
        claim: fn(&Claims, &Scope, ExecId, &VfsPath, &VfsPath) -> Result<(), VfsError>,
        run: impl FnOnce(&mut dyn VfsAccess, &VfsPath, &VfsPath) -> Result<(), VfsError>,
    ) -> Result<(), VfsError> {
        let from = self.gate(op, from)?;
        let to = self.gate(op, to)?;
        self.gate_parts(&from, &to)?;
        let to_key = self.claim_key(&to);
        self.admit(
            |claims, scope, id, from_key| claim(claims, scope, id, from_key, &to_key),
            &from,
        )?;
        self.fire(op, &from);
        self.fire(op, &to);
        self.with_inner(|inner| run(inner, &from, &to))
    }

    /// Runs `op`, one operation of the list, and returns its outcome.
    ///
    /// # Errors
    /// Returns the error of the method the operation names.
    pub fn perform(&self, op: &VfsOp) -> Result<VfsOutcome, VfsError> {
        let done = |()| VfsOutcome::Unit;
        match op {
            VfsOp::Write { path, contents } => self.write(path, contents).map(done),
            VfsOp::Append { path, contents } => self.append(path, contents).map(done),
            VfsOp::Read { path, start, end } => {
                read_lines(self, path, *start, *end, LineNumbers::Omitted).map(VfsOutcome::Text)
            }
            VfsOp::ReadNumbered { path, start, end } => {
                read_lines(self, path, *start, *end, LineNumbers::Prefixed).map(VfsOutcome::Text)
            }
            VfsOp::StrReplace { path, old, new } => self.str_replace(path, old, new).map(done),
            VfsOp::Delete { path } => self.remove(path, false).map(|_| VfsOutcome::Unit),
            VfsOp::Glob { pattern } => self.glob(pattern).map(VfsOutcome::Paths),
            VfsOp::Exists { path } => self.exists(path).map(VfsOutcome::Bool),
            VfsOp::Stat { path } => self.stat(path).map(VfsOutcome::Stat),
            VfsOp::List { path } => self.list(path).map(VfsOutcome::Entries),
            VfsOp::ReadRange { path, offset, len } => {
                self.read_range(path, *offset, *len).map(VfsOutcome::Bytes)
            }
            VfsOp::Mkdir { path, recursive } => self.mkdir(path, *recursive).map(done),
            VfsOp::Remove { path, recursive } => self.remove_present(path, *recursive).map(done),
            VfsOp::Rename { from, to } => self.rename(from, to).map(done),
            VfsOp::Copy { from, to } => self.copy(from, to).map(done),
        }
    }

    /// Reads the bytes of the file at `path`, exactly as stored.
    ///
    /// # Errors
    /// Returns an error when the policy denies the read, on a claim conflict, or when the backend fails.
    pub fn read(&self, path: &str) -> Result<Vec<u8>, VfsError> {
        self.gate_one(Op::Read, path, Claims::claim_read, |inner, path| {
            inner.read(path)
        })
    }

    /// Reads the file at `path` as UTF-8 text.
    ///
    /// # Errors
    /// Returns an error under the same conditions as `Access::read`, or when the file's contents are not UTF-8.
    pub fn read_string(&self, path: &str) -> Result<String, VfsError> {
        let bytes = self.read(path)?;
        String::from_utf8(bytes).map_err(|err| VfsError::NotUtf8 {
            path: path.to_owned(),
            valid_up_to: err.utf8_error().valid_up_to(),
        })
    }

    /// Reads up to `len` bytes of the file at `path`, starting at byte `offset`.
    ///
    /// # Errors
    /// Returns an error when the policy denies the read, on a claim conflict, or when the backend fails.
    pub fn read_range(&self, path: &str, offset: u64, len: u64) -> Result<Vec<u8>, VfsError> {
        self.gate_one(Op::Read, path, Claims::claim_read, |inner, path| {
            inner.read_range(path, offset, len)
        })
    }

    /// Creates or overwrites the file at `path` with `contents`.
    ///
    /// # Errors
    /// Returns an error when the policy denies the write, on a claim conflict, or when the backend fails.
    pub fn write(&self, path: &str, contents: &[u8]) -> Result<(), VfsError> {
        self.gate_one(Op::Write, path, Claims::claim_write, |inner, path| {
            inner.write(path, contents)
        })
    }

    /// Appends `contents` to the file at `path`, creating the file if it is absent.
    ///
    /// # Errors
    /// Returns an error when the policy denies the append, on a claim conflict, or when the backend fails.
    pub fn append(&self, path: &str, contents: &[u8]) -> Result<(), VfsError> {
        self.gate_one(Op::Append, path, Claims::claim_write, |inner, path| {
            inner.append(path, contents)
        })
    }

    /// Replaces the single occurrence of `old` with `new` in the file at `path`.
    ///
    /// # Errors
    /// Returns an error when `old` is empty, when the policy denies the write or read, on a claim conflict, when `old` occurs zero times or more than once, or when the backend fails.
    pub fn str_replace(&self, path: &str, old: &str, new: &str) -> Result<(), VfsError> {
        if self.store_view {
            validate_store_path(path)?;
        }
        if old.is_empty() {
            return Err(VfsError::Anchor {
                path: path.to_owned(),
                anchor: String::new(),
                count: 0,
            });
        }
        let path = self.gate(Op::Write, path)?;
        self.check_policy(Op::Read, &path)
            .map_err(|err| self.relativize(err))?;
        self.admit(Claims::claim_write, &path)?;
        self.fire(Op::Write, &path);
        self.with_inner(|inner| inner.str_replace(&path, old, new))
    }

    /// Removes the file, link, or directory at `path`.
    /// Returns `true` on removal and `false` if the path was already absent.
    ///
    /// # Errors
    /// Returns an error when the policy denies the delete, on a claim conflict, or when the backend fails.
    pub fn remove(&self, path: &str, recursive: bool) -> Result<bool, VfsError> {
        match self.remove_present(path, recursive) {
            Ok(()) => Ok(true),
            Err(VfsError::NotFound { .. }) => Ok(false),
            Err(err) => Err(err),
        }
    }

    fn remove_present(&self, path: &str, recursive: bool) -> Result<(), VfsError> {
        let path = self.gate(Op::Delete, path)?;
        if recursive {
            self.check_descendants(Op::Delete, &path)?;
        }
        let claim = if recursive {
            Claims::claim_subtree
        } else {
            Claims::claim_write
        };
        self.admit(claim, &path)?;
        self.fire(Op::Delete, &path);
        self.with_inner(|inner| inner.remove(&path, recursive))
    }

    /// Reports whether anything exists at `path`.
    ///
    /// # Errors
    /// Returns an error when the policy denies the check, on a claim conflict, or when the backend fails.
    pub fn exists(&self, path: &str) -> Result<bool, VfsError> {
        self.gate_one(Op::Exists, path, Claims::claim_read, |inner, path| {
            inner.exists(path)
        })
    }

    /// Returns the sorted paths of the files, or of the directories, that match `pattern`.
    /// The pattern as written may contain up to 1,024 bytes, including any slashes.
    ///
    /// # Errors
    /// Returns an error when the pattern is malformed, when the policy denies the glob, on a claim conflict, or when the backend fails.
    pub fn glob(&self, pattern: &str) -> Result<Vec<String>, VfsError> {
        if pattern.is_empty() {
            return Err(VfsError::InvalidPath {
                path: pattern.to_owned(),
                reason: PathReason::Empty,
            });
        }
        if let Err(reason) = validate_glob_pattern(pattern) {
            return Err(VfsError::InvalidPath {
                path: pattern.to_owned(),
                reason,
            });
        }
        let dirs_only = pattern.ends_with('/');
        let stripped = pattern.trim_end_matches('/');
        let pattern = if stripped.is_empty() { "/" } else { stripped };
        self.glob_pattern(pattern, dirs_only)
    }

    fn glob_pattern(&self, pattern: &str, dirs_only: bool) -> Result<Vec<String>, VfsError> {
        let relative = !pattern.starts_with('/');
        let mut matches =
            self.gate_one(Op::Glob, pattern, Claims::claim_glob, |inner, claimed| {
                inner.glob_kind(claimed.as_str(), dirs_only)
            })?;
        if relative {
            relativize_matches(&mut matches);
        }
        Ok(matches)
    }

    /// Lists the entries of the directory at `path`.
    ///
    /// # Errors
    /// Returns an error when the policy denies the list, on a claim conflict, or when the backend fails.
    pub fn list(&self, path: &str) -> Result<Vec<Entry>, VfsError> {
        self.gate_one(Op::List, path, Claims::claim_list, |inner, path| {
            inner.list(path)
        })
    }

    /// Returns metadata for `path`.
    ///
    /// # Errors
    /// Returns an error when the policy denies the stat, on a claim conflict, or when the backend fails.
    pub fn stat(&self, path: &str) -> Result<Stat, VfsError> {
        self.gate_one(Op::Stat, path, Claims::claim_read, |inner, path| {
            inner.stat(path)
        })
    }

    /// Creates the directory at `path`.
    ///
    /// # Errors
    /// Returns an error when the policy denies the mkdir, on a claim conflict, or when the backend fails.
    pub fn mkdir(&self, path: &str, recursive: bool) -> Result<(), VfsError> {
        self.gate_one(Op::Mkdir, path, Claims::claim_write, |inner, path| {
            inner.mkdir(path, recursive)
        })
    }

    /// Renames or moves `from` to `to`.
    ///
    /// # Errors
    /// Returns an error when the policy denies the rename, on a claim conflict, or when the backend fails.
    pub fn rename(&self, from: &str, to: &str) -> Result<(), VfsError> {
        let from = self.gate(Op::Rename, from)?;
        let to = self.gate(Op::Rename, to)?;
        self.gate_parts(&from, &to)?;
        self.check_descendants(Op::Rename, &from)?;
        let to_key = self.claim_key(&to);
        self.admit(
            |claims, scope, id, from_key| {
                Claims::claim_rename(claims, scope, id, from_key, &to_key)
            },
            &from,
        )?;
        self.fire(Op::Rename, &from);
        self.fire(Op::Rename, &to);
        self.with_inner(|inner| inner.rename(&from, &to))
    }

    /// Copies the file at `from` to `to`.
    ///
    /// # Errors
    /// Returns an error when the policy denies the copy, on a claim conflict, or when the backend fails.
    pub fn copy(&self, from: &str, to: &str) -> Result<(), VfsError> {
        self.gate_two(Op::Copy, from, to, Claims::claim_copy, |inner, from, to| {
            inner.copy(from, to)
        })
    }
}

fn collect_descendants(
    inner: &mut dyn VfsAccess,
    root: &VfsPath,
) -> Result<Vec<VfsPath>, VfsError> {
    match inner.stat(root) {
        Ok(stat) if stat.file_type == FileType::Directory => {}
        Ok(_) | Err(VfsError::NotFound { .. }) => return Ok(Vec::new()),
        Err(err) => return Err(err),
    }
    let mut found = Vec::new();
    let mut stack = vec![root.clone()];
    while let Some(dir) = stack.pop() {
        for entry in inner.list(&dir)? {
            let raw = if dir.as_str() == "/" {
                format!("/{}", entry.name)
            } else {
                format!("{}/{}", dir.as_str(), entry.name)
            };
            let child = VfsPath::from_canonical(&raw);
            if entry.stat.file_type == FileType::Directory {
                stack.push(child.clone());
            }
            found.push(child);
        }
    }
    found.sort_by(|left, right| left.as_str().cmp(right.as_str()));
    Ok(found)
}

impl Drop for Access {
    fn drop(&mut self) {
        // lint-allow(drop-call-result): Drop cannot propagate release errors
        let _ = self.release();
    }
}

/// Whether a text read prefixes each line with its absolute line number.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LineNumbers {
    Omitted,
    Prefixed,
}

/// Converts `bound` to the unsigned type of `most`: a negative bound becomes
/// zero, and a bound above `most` becomes `most`.
pub(crate) fn bound_in<T: TryFrom<i64>>(bound: i64, most: T) -> T {
    T::try_from(bound.max(0)).unwrap_or(most)
}

pub(crate) fn line_bound(bound: i64) -> usize {
    bound_in(bound, usize::MAX)
}

fn strip_line_ending(line: &str) -> &str {
    line.strip_suffix("\r\n")
        .or_else(|| line.strip_suffix('\n'))
        .unwrap_or(line)
}

const START_REQUIRED: &str = "start is required when end is given";
const START_TOO_LOW: &str = "start must be at least 1";
const END_BEFORE_START: &str = "end must not be before start";

/// Returns the exact static reason for a recorded line range failure.
#[must_use]
pub fn canonical_range_reason(value: &str) -> Option<&'static str> {
    [START_REQUIRED, START_TOO_LOW, END_BEFORE_START]
        .into_iter()
        .find(|reason| *reason == value)
}

/// Reads the file at `path` through `access` under optional line bounds,
/// numbering the lines as `numbers` says.
fn read_lines(
    access: &Access,
    path: &str,
    start: Option<i64>,
    end: Option<i64>,
    numbers: LineNumbers,
) -> Result<String, VfsError> {
    let (start, end) = match start {
        None if end.is_some() => {
            return Err(VfsError::InvalidRange {
                path: path.to_owned(),
                reason: START_REQUIRED,
            });
        }
        None if numbers == LineNumbers::Omitted => return access.read_string(path),
        None => (1, None),
        Some(start) => (line_bound(start), end.map(line_bound)),
    };
    let contents = access.read_string(path)?;
    if start == 0 {
        return Err(VfsError::InvalidRange {
            path: path.to_owned(),
            reason: START_TOO_LOW,
        });
    }
    let mut line_count = 0usize;
    let mut offset = 0usize;
    let mut start_byte = 0usize;
    let mut end_byte = 0usize;
    let requested_end = end.unwrap_or(usize::MAX);
    for line in contents.split_inclusive('\n') {
        line_count += 1;
        if line_count == start {
            start_byte = offset;
        }
        offset += line.len();
        if line_count >= start && line_count <= requested_end {
            end_byte = offset;
        }
    }
    if start > line_count {
        return Ok(String::new());
    }
    let effective_end = end.unwrap_or(line_count).min(line_count);
    if effective_end < start {
        return Err(VfsError::InvalidRange {
            path: path.to_owned(),
            reason: END_BEFORE_START,
        });
    }
    let slice = &contents[start_byte..end_byte];
    match numbers {
        LineNumbers::Omitted => Ok(strip_line_ending(slice).to_owned()),
        LineNumbers::Prefixed => {
            if slice.is_empty() {
                return Ok(String::new());
            }
            let count = effective_end - start + 1;
            let width = (effective_end.ilog10() as usize) + 1;
            let mut out = String::with_capacity(slice.len() + count * (width + 2));
            for (index, line) in slice.split_inclusive('\n').enumerate() {
                if index > 0 {
                    out.push('\n');
                }
                let number = start + index;
                let text = strip_line_ending(line);
                let _ = write!(out, "{number:>width$}| {text}");
            }
            Ok(out)
        }
    }
}

/// Strip one leading slash in place, keeping each backend string's buffer.
fn relativize_matches(matches: &mut [String]) {
    for matched in matches {
        if matched.starts_with('/') {
            matched.remove(0);
        }
    }
}

fn strip_root(matched: &str) -> Option<String> {
    matched.strip_prefix('/').map(str::to_owned)
}

const MAX_STORE_PATH_BYTES: usize = 1024;

/// Checks a relative path under the same rules as a store view.
///
/// # Errors
///
/// Returns [`VfsError::InvalidPath`] with the first rule the path breaks.
pub fn validate_store_path(raw: &str) -> Result<(), VfsError> {
    let reject = |reason| {
        Err(VfsError::InvalidPath {
            path: raw.to_owned(),
            reason,
        })
    };
    if raw.is_empty() {
        return reject(PathReason::Empty);
    }
    if raw.len() > MAX_STORE_PATH_BYTES {
        return reject(PathReason::TooLong);
    }
    if raw.starts_with('/') {
        return reject(PathReason::Absolute);
    }
    if raw.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return reject(PathReason::Control);
    }
    if raw.contains('\\') {
        return reject(PathReason::Backslash);
    }
    if raw.contains(':') {
        return reject(PathReason::ReservedName);
    }
    for segment in raw.split('/') {
        if segment.is_empty() {
            return reject(PathReason::EmptySegment);
        }
        if segment == "." || segment == ".." {
            return reject(PathReason::Traversal);
        }
        if segment.ends_with('.') || segment.ends_with(' ') {
            return reject(PathReason::UnsafeSuffix);
        }
        if is_reserved_device_name(segment) {
            return reject(PathReason::ReservedName);
        }
    }
    Ok(())
}

fn is_reserved_device_name(segment: &str) -> bool {
    let base = segment.split('.').next().unwrap_or(segment);
    let upper = base.to_ascii_uppercase();
    matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || is_numbered_device(&upper, "COM")
        || is_numbered_device(&upper, "LPT")
}

fn is_numbered_device(name: &str, prefix: &str) -> bool {
    name.strip_prefix(prefix).is_some_and(|rest| {
        let mut digits = rest.chars();
        matches!(
            (digits.next(), digits.next()),
            (Some('0'..='9' | '\u{b9}' | '\u{b2}' | '\u{b3}'), None)
        )
    })
}

fn relativize_error(err: VfsError) -> VfsError {
    respell_error(err, |path| {
        strip_root(path).unwrap_or_else(|| path.to_owned())
    })
}

fn respell_error(err: VfsError, logical: impl Fn(&str) -> String) -> VfsError {
    let respell_detail = |path: &str, detail: &str| {
        let mapped = logical(path);
        let detail = detail.replace(path, &mapped);
        (mapped, detail)
    };
    match err {
        VfsError::NotFound { path } => VfsError::NotFound {
            path: logical(&path),
        },
        VfsError::AlreadyExists { path } => VfsError::AlreadyExists {
            path: logical(&path),
        },
        VfsError::NotADirectory { path } => VfsError::NotADirectory {
            path: logical(&path),
        },
        VfsError::IsADirectory { path } => VfsError::IsADirectory {
            path: logical(&path),
        },
        VfsError::DirectoryNotEmpty { path } => VfsError::DirectoryNotEmpty {
            path: logical(&path),
        },
        VfsError::NotUtf8 { path, valid_up_to } => VfsError::NotUtf8 {
            path: logical(&path),
            valid_up_to,
        },
        VfsError::InvalidPath { path, reason } => VfsError::InvalidPath {
            path: logical(&path),
            reason,
        },
        VfsError::InvalidRange { path, reason } => VfsError::InvalidRange {
            path: logical(&path),
            reason,
        },
        VfsError::Anchor {
            path,
            anchor,
            count,
        } => VfsError::Anchor {
            path: logical(&path),
            anchor,
            count,
        },
        VfsError::PermissionDenied { path, reason } => {
            let (path, reason) = respell_detail(&path, &reason);
            VfsError::PermissionDenied { path, reason }
        }
        VfsError::ApprovalRequired { path, reason } => {
            let (path, reason) = respell_detail(&path, &reason);
            VfsError::ApprovalRequired { path, reason }
        }
        VfsError::ScopeEnded { path } => VfsError::ScopeEnded {
            path: logical(&path),
        },
        VfsError::ReadOnly { path } => VfsError::ReadOnly {
            path: logical(&path),
        },
        VfsError::OutsideRoot { path, detail } => {
            let (path, detail) = respell_detail(&path, &detail);
            VfsError::OutsideRoot { path, detail }
        }
        VfsError::RootProtected { path } => VfsError::RootProtected {
            path: logical(&path),
        },
        VfsError::CrossMount { path, detail } => {
            let (path, detail) = respell_detail(&path, &detail);
            VfsError::CrossMount { path, detail }
        }
        VfsError::Io {
            path,
            kind,
            raw_os_error,
            message,
        } => VfsError::Io {
            path: logical(&path),
            kind,
            raw_os_error,
            message,
        },
        VfsError::Unsupported { path, detail } => {
            let (path, detail) = respell_detail(&path, &detail);
            VfsError::Unsupported { path, detail }
        }
        VfsError::Conflict { path, detail } => {
            let (path, detail) = respell_detail(&path, &detail);
            VfsError::Conflict { path, detail }
        }
        VfsError::Backend { message } => VfsError::Backend { message },
    }
}

/// A store: an empty set of files in memory, under a claims ledger of its own.
#[derive(Clone)]
pub struct Store(VfsRef);

impl fmt::Debug for Store {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Store").finish_non_exhaustive()
    }
}

impl Default for Store {
    fn default() -> Store {
        Store::new()
    }
}

impl Store {
    /// Returns a new, empty store.
    #[must_use]
    pub fn new() -> Store {
        Store(
            VfsRef::builder()
                .mount("/", MemoryBackend::new())
                .checking_claims()
                .build(),
        )
    }

    /// Returns a view of this store under `access`'s identity and scope.
    ///
    /// # Errors
    /// Returns [`VfsError::ScopeEnded`] when `access`'s scope or tool call has ended.
    pub fn view(&self, access: &Access) -> Result<Access, VfsError> {
        let cx = AcquireContext::new(access.id, Arc::clone(&access.scope));
        self.0.acquire_access(&cx, || access.origin.clone(), true)
    }
}
