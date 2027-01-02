//! Test support: the configurable test backend, the handle and access
//! shortcuts, and the path, context, and origin helpers.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::error::{PathReason, VfsError};
use crate::handle::{Access, Scope, VfsRef};
use crate::memory::MemoryBackend;
use crate::observe::Origin;
use crate::path::{VfsPath, canonicalize_absolute};
use crate::stat::{Entry, FileType, Stat};
use crate::traits::{AcquireContext, ExecId, Op, Vfs, VfsAccess};

/// One call the test backend received, in arrival order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Call {
    Acquire(ExecId),
    Release(ExecId),
    /// An operation on one path or pattern. A two-path operation logs
    /// its source, then its destination.
    Op(Op, String),
}

type AcquireGate = dyn Fn(&AcquireContext) -> Result<(), VfsError> + Send + Sync;
type ReleaseGate = dyn Fn(ExecId) -> Result<(), VfsError> + Send + Sync;
type RemoveOverride = dyn Fn(&VfsPath, bool) -> Result<(), VfsError> + Send + Sync;
type CallLog = Arc<Mutex<Vec<Call>>>;

/// A backend whose storage is a [`MemoryBackend`], whose every call lands
/// in a shared log, and whose operations a closure can replace. Clones
/// share storage, log, and closures, so a test keeps one clone to inspect
/// after mounting another.
#[derive(Clone, Default)]
pub(crate) struct TestFs {
    memory: MemoryBackend,
    calls: CallLog,
    read_only: bool,
    on_acquire: Option<Arc<AcquireGate>>,
    on_release: Option<Arc<ReleaseGate>>,
    on_remove: Option<Arc<RemoveOverride>>,
}

impl TestFs {
    /// A backend holding `files`, written straight to storage, so the
    /// log starts empty.
    #[track_caller]
    pub(crate) fn seeded(files: &[(&str, &str)]) -> TestFs {
        let fs = TestFs::default();
        let mut storage = fs.storage();
        for (name, text) in files {
            if let Err(err) = path(name).and_then(|at| storage.write(&at, text.as_bytes())) {
                panic!("seeding {name}: {err}");
            }
        }
        fs
    }

    /// Reports the backend read-only, so the router refuses mutations.
    #[track_caller]
    pub(crate) fn with_read_only(mut self) -> TestFs {
        self.read_only = true;
        self
    }

    /// Runs `gate` before each acquire: an error refuses the session, and
    /// `Ok` opens one on storage.
    #[track_caller]
    pub(crate) fn on_acquire(
        mut self,
        gate: impl Fn(&AcquireContext) -> Result<(), VfsError> + Send + Sync + 'static,
    ) -> TestFs {
        self.on_acquire = Some(Arc::new(gate));
        self
    }

    /// Runs `gate` after each release reaches storage: an error is the
    /// release's failure.
    #[track_caller]
    pub(crate) fn on_release(
        mut self,
        gate: impl Fn(ExecId) -> Result<(), VfsError> + Send + Sync + 'static,
    ) -> TestFs {
        self.on_release = Some(Arc::new(gate));
        self
    }

    /// Answers every remove with `remove` in place of storage.
    #[track_caller]
    pub(crate) fn on_remove(
        mut self,
        remove: impl Fn(&VfsPath, bool) -> Result<(), VfsError> + Send + Sync + 'static,
    ) -> TestFs {
        self.on_remove = Some(Arc::new(remove));
        self
    }

    /// Every call received so far.
    #[track_caller]
    pub(crate) fn calls(&self) -> Vec<Call> {
        lock(&self.calls).clone()
    }

    /// Every stored file and its bytes, read straight from storage.
    #[track_caller]
    pub(crate) fn files(&self) -> BTreeMap<String, Vec<u8>> {
        let storage = self.storage();
        let names = storage.glob("/**").expect("the match-all pattern is valid");
        let mut files = BTreeMap::new();
        for name in names {
            match path(&name).and_then(|at| storage.read(&at)) {
                Ok(bytes) => {
                    files.insert(name, bytes);
                }
                // The match-all glob also returns directories.
                Err(VfsError::IsADirectory { .. }) => {}
                Err(err) => panic!("reading {name}: {err}"),
            }
        }
        files
    }

    /// A session straight on storage, past the log and the closures.
    #[track_caller]
    fn storage(&self) -> Box<dyn VfsAccess> {
        self.memory
            .clone()
            .acquire(&context())
            .expect("the memory backend always acquires")
    }
}

impl Vfs for TestFs {
    fn acquire(&mut self, cx: &AcquireContext) -> Result<Box<dyn VfsAccess>, VfsError> {
        lock(&self.calls).push(Call::Acquire(cx.id()));
        if let Some(gate) = &self.on_acquire {
            gate(cx)?;
        }
        Ok(Box::new(TestAccess {
            storage: self.memory.acquire(cx)?,
            calls: Arc::clone(&self.calls),
            on_remove: self.on_remove.as_ref().map(Arc::clone),
        }))
    }

    fn release(&mut self, id: ExecId) -> Result<(), VfsError> {
        lock(&self.calls).push(Call::Release(id));
        self.memory.release(id)?;
        match &self.on_release {
            Some(gate) => gate(id),
            None => Ok(()),
        }
    }

    fn read_only(&self) -> bool {
        self.read_only
    }
}

/// One session with a [`TestFs`]. It implements only the required
/// methods, so every provided method runs its `VfsAccess` default.
struct TestAccess {
    storage: Box<dyn VfsAccess>,
    calls: CallLog,
    on_remove: Option<Arc<RemoveOverride>>,
}

impl TestAccess {
    fn log(&self, op: Op, target: &str) {
        lock(&self.calls).push(Call::Op(op, target.to_owned()));
    }
}

impl VfsAccess for TestAccess {
    fn read(&self, path: &VfsPath) -> Result<Vec<u8>, VfsError> {
        self.log(Op::Read, path.as_str());
        self.storage.read(path)
    }

    fn write(&mut self, path: &VfsPath, contents: &[u8]) -> Result<(), VfsError> {
        self.log(Op::Write, path.as_str());
        self.storage.write(path, contents)
    }

    fn append(&mut self, path: &VfsPath, contents: &[u8]) -> Result<(), VfsError> {
        self.log(Op::Append, path.as_str());
        self.storage.append(path, contents)
    }

    fn remove(&mut self, path: &VfsPath, recursive: bool) -> Result<(), VfsError> {
        self.log(Op::Delete, path.as_str());
        match &self.on_remove {
            Some(remove) => remove(path, recursive),
            None => self.storage.remove(path, recursive),
        }
    }

    fn exists(&self, path: &VfsPath) -> Result<bool, VfsError> {
        self.log(Op::Exists, path.as_str());
        self.storage.exists(path)
    }

    fn glob(&self, pattern: &str) -> Result<Vec<String>, VfsError> {
        self.log(Op::Glob, pattern);
        self.storage.glob(pattern)
    }

    fn list(&self, path: &VfsPath) -> Result<Vec<Entry>, VfsError> {
        self.log(Op::List, path.as_str());
        self.storage.list(path)
    }

    fn stat(&self, path: &VfsPath) -> Result<Stat, VfsError> {
        self.log(Op::Stat, path.as_str());
        self.storage.stat(path)
    }

    fn mkdir(&mut self, path: &VfsPath, recursive: bool) -> Result<(), VfsError> {
        self.log(Op::Mkdir, path.as_str());
        self.storage.mkdir(path, recursive)
    }

    fn rename(&mut self, from: &VfsPath, to: &VfsPath) -> Result<(), VfsError> {
        self.log(Op::Rename, from.as_str());
        self.log(Op::Rename, to.as_str());
        self.storage.rename(from, to)
    }

    fn copy(&mut self, from: &VfsPath, to: &VfsPath) -> Result<(), VfsError> {
        self.log(Op::Copy, from.as_str());
        self.log(Op::Copy, to.as_str());
        self.storage.copy(from, to)
    }
}

/// Poison-safe lock on a call log.
fn lock(calls: &Mutex<Vec<Call>>) -> MutexGuard<'_, Vec<Call>> {
    calls.lock().unwrap_or_else(PoisonError::into_inner)
}

/// `s` canonicalized as an absolute virtual path.
#[track_caller]
pub(crate) fn path(s: &str) -> Result<VfsPath, VfsError> {
    canonicalize_absolute(s)
}

/// A fresh identity in a fresh scope, for acquiring a backend directly.
#[track_caller]
pub(crate) fn context() -> AcquireContext {
    AcquireContext::new(ExecId::vend(), Scope::start())
}

/// The origin for tests that ignore origins, positioned at the calling
/// test's line.
#[track_caller]
pub(crate) fn test_origin() -> Origin {
    Origin::new("vfs test")
}

/// A handle with `backend` mounted at `/` that checks claims, as a
/// store's handle does, so a test of the claims code runs over any
/// backend.
#[track_caller]
pub(crate) fn handle(backend: impl Vfs + 'static) -> VfsRef {
    VfsRef::builder()
        .mount("/", backend)
        .checking_claims()
        .build()
}

/// Acquires `vfs` under the test origin.
#[track_caller]
pub(crate) fn access(vfs: &VfsRef) -> Result<Access, VfsError> {
    vfs.acquire(test_origin())
}

/// Asserts that `result` failed and passes `(err, target)` to `check`.
#[track_caller]
fn check_err<T: fmt::Debug>(
    result: Result<T, VfsError>,
    target: &str,
    check: &impl Fn(VfsError, &str),
) {
    match result {
        Err(err) => check(err, target),
        Ok(ok) => panic!("expected an error on {target}, got {ok:?}"),
    }
}

/// Calls every single-path and two-path method on `access` and passes each
/// resulting error and its target path or pattern to `check`.
#[track_caller]
pub(crate) fn assert_all_ops_refused(
    access: &Access,
    file: &str,
    dir: &str,
    pattern: &str,
    check: impl Fn(VfsError, &str),
) {
    check_err(access.read(file), file, &check);
    check_err(access.read_string(file), file, &check);
    check_err(access.read_range(file, 0, 4), file, &check);
    check_err(access.write(file, b"late"), file, &check);
    check_err(access.append(file, b"late"), file, &check);
    check_err(access.str_replace(file, "kept", "late"), file, &check);
    check_err(access.remove(file, false), file, &check);
    check_err(access.exists(file), file, &check);
    check_err(access.glob(pattern), pattern, &check);
    check_err(access.list(dir), dir, &check);
    check_err(access.stat(file), file, &check);
    check_err(access.mkdir(dir, true), dir, &check);
    check_err(access.rename(file, "moved.md"), file, &check);
    check_err(access.copy(file, "copy.md"), file, &check);
}

/// Calls every mutating method on `access` and passes each resulting error to
/// `check`.
#[track_caller]
pub(crate) fn assert_mutations_refused(
    access: &mut dyn VfsAccess,
    kept: &str,
    check: impl Fn(VfsError),
) -> Result<(), VfsError> {
    let kept = path(kept)?;
    for result in [
        access.write(&kept, b"x"),
        access.write(&path("/new.txt")?, b"x"),
        access.append(&kept, b"x"),
        access.remove(&kept, false),
        access.mkdir(&path("/dir")?, false),
        access.rename(&kept, &path("/moved.txt")?),
        access.copy(&kept, &path("/copy.txt")?),
    ] {
        match result {
            Err(err) => check(err),
            Ok(()) => panic!("expected mutation on {kept} to be refused"),
        }
    }
    Ok(())
}

/// Runs the shared capability conformance suite (relative path joins, `..`
/// traversal refusal at root, idempotent `remove`, file vs directory `glob`,
/// root exclusion from directory globs, relative glob results, and pattern
/// validation reasons) against capabilities constructed by `make_access`.
#[track_caller]
pub(crate) fn assert_capability_semantics(
    mut make_access: impl FnMut(&str) -> Result<Access, VfsError>,
) -> Result<(), VfsError> {
    let access = make_access("a_relative_path_joins_onto_the_access_root")?;
    access.write("notes/a.txt", b"hi")?;
    assert_eq!(access.read("/notes/a.txt")?, b"hi");
    assert_eq!(access.read("notes/a.txt")?, b"hi");

    let access = make_access("dotdot_stops_at_the_access_root")?;
    access.write("/drafts/f.txt", b"x")?;
    assert_eq!(access.read("drafts/../drafts/f.txt")?, b"x");
    assert_eq!(
        access.read("../f.txt"),
        Err(VfsError::InvalidPath {
            path: "../f.txt".to_owned(),
            reason: PathReason::Traversal,
        })
    );

    let access = make_access("removing_a_missing_path_is_ok_false")?;
    assert!(!access.remove("missing.txt", false)?);
    access.write("f.txt", b"x")?;
    assert!(access.remove("f.txt", false)?);
    assert!(!access.remove("f.txt", false)?);

    let access = make_access("glob_returns_files_and_trailing_slash_selects_dirs")?;
    access.write("/d/a.txt", b"")?;
    access.write("/d/b.md", b"")?;
    access.write("/d/sub/c.txt", b"")?;
    assert_eq!(access.glob("/d/*")?, vec!["/d/a.txt", "/d/b.md"]);
    assert_eq!(access.glob("/d/*/")?, vec!["/d/sub"]);
    assert_eq!(access.glob("d/*.txt")?, vec!["d/a.txt"]);
    assert_eq!(access.glob("d/*/")?, vec!["d/sub"]);

    let access = make_access("a_directory_glob_never_returns_the_root")?;
    for pattern in ["/", "/*/", "*/", "/**/"] {
        assert_eq!(access.glob(pattern)?, Vec::<String>::new(), "{pattern}");
    }
    access.write("/d/a.txt", b"")?;
    assert_eq!(access.glob("/*/")?, vec!["/d"]);
    assert_eq!(access.glob("*/")?, vec!["d"]);

    let access = make_access("glob_refuses_invalid_patterns_with_their_reasons")?;
    let maximum = "a".repeat(1024);
    let absolute = format!("/{maximum}");
    let over_long = format!("{maximum}a");
    assert!(access.glob(&maximum)?.is_empty());
    for (pattern, reason) in [
        ("", PathReason::Empty),
        ("/a\\b", PathReason::Backslash),
        ("/a/***/b", PathReason::Wildcard),
        ("/a\u{0}b", PathReason::Control),
        (absolute.as_str(), PathReason::TooLong),
        (over_long.as_str(), PathReason::TooLong),
    ] {
        assert_eq!(
            access.glob(pattern),
            Err(VfsError::InvalidPath {
                path: pattern.to_owned(),
                reason,
            }),
            "{pattern:?}"
        );
    }
    Ok(())
}

/// Runs the shared backend CRUD, `read_range`, literal/wildcard `glob`,
/// `DirectoryNotEmpty`, and `RootProtected` conformance suite against backend
/// sessions constructed by `make_session`.
#[track_caller]
pub(crate) fn assert_backend_crud_parity(
    mut make_session: impl FnMut(&str) -> Result<Box<dyn VfsAccess>, VfsError>,
) -> Result<(), VfsError> {
    let mut access = make_session("backend_crud_round_trip")?;
    access.write(&path("/a/b/f.txt")?, b"hello")?;
    assert_eq!(access.read(&path("/a/b/f.txt")?)?, b"hello");
    access.append(&path("/a/b/f.txt")?, b" world")?;
    assert_eq!(access.read(&path("/a/b/f.txt")?)?, b"hello world");
    assert_eq!(access.read_range(&path("/a/b/f.txt")?, 6, 5)?, b"world");
    assert_eq!(access.read_range(&path("/a/b/f.txt")?, 6, 100)?, b"world");
    assert!(access.read_range(&path("/a/b/f.txt")?, 100, 5)?.is_empty());
    assert!(access.exists(&path("/a")?)?);
    assert!(access.exists(&path("/a/b")?)?);
    assert!(!access.exists(&path("/a/missing.txt")?)?);
    let stat = access.stat(&path("/a/b/f.txt")?)?;
    assert_eq!((stat.file_type, stat.size), (FileType::File, 11));
    let entries = access.list(&path("/a/b")?)?;
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].name, "f.txt");
    assert_eq!(entries[0].stat.file_type, FileType::File);
    assert!(entries[0].description.is_none());

    access.mkdir(&path("/a/c")?, false)?;
    assert!(matches!(
        access.mkdir(&path("/a/c")?, false),
        Err(VfsError::AlreadyExists { .. })
    ));
    assert!(matches!(
        access.mkdir(&path("/a/b/f.txt")?, false),
        Err(VfsError::AlreadyExists { .. })
    ));
    access.rename(&path("/a/b/f.txt")?, &path("/a/b/g.txt")?)?;
    assert!(!access.exists(&path("/a/b/f.txt")?)?);
    access.copy(&path("/a/b/g.txt")?, &path("/a/c/h.txt")?)?;
    assert_eq!(access.read(&path("/a/c/h.txt")?)?, b"hello world");
    assert_eq!(
        access.glob("/a/**/*.txt")?,
        vec!["/a/b/g.txt", "/a/c/h.txt"]
    );
    assert_eq!(
        access.glob("/a/{b,c}/?.{txt,rs}")?,
        vec!["/a/b/g.txt", "/a/c/h.txt"]
    );
    assert!(access.glob("/a/{b/g,c/h}.txt").is_err());
    assert_eq!(access.glob("/a/c/h.txt")?, vec!["/a/c/h.txt"]);
    assert_eq!(access.glob("/a/c/missing.txt")?, Vec::<String>::new());
    assert_eq!(access.glob("/a/c")?, vec!["/a/c"]);

    assert!(matches!(
        access.remove(&path("/a")?, false),
        Err(VfsError::DirectoryNotEmpty { .. })
    ));
    assert_eq!(access.read(&path("/a/c/h.txt")?)?, b"hello world");
    let root = || VfsError::RootProtected {
        path: "/".to_owned(),
    };
    assert_eq!(access.remove(&path("/")?, true), Err(root()));
    assert_eq!(access.rename(&path("/")?, &path("/b")?), Err(root()));
    assert_eq!(access.rename(&path("/a")?, &path("/")?), Err(root()));
    access.remove(&path("/a")?, true)?;
    assert!(!access.exists(&path("/a")?)?);
    Ok(())
}
