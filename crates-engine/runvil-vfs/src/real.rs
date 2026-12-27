//! The real-filesystem backend.
//!
//! [`RealBackend`] serves real directories behind the virtual
//! namespace over direct `std::fs` calls. Two constructors:
//! [`RealBackend::identity`] (the virtual path IS the real path) and
//! [`RealBackend::rooted`] (chroot-style, with lexical plus
//! canonicalize containment). Writes, copies, and renames are
//! failure-atomic: a sibling temp file plus rename, so a failed
//! operation leaves source, destination, and accounting unchanged.
//!
//! Paths resolve two ways. Operations on a path itself (`remove`,
//! `exists`, `stat`, `mkdir`, `rename`) contain the parent and act on a
//! final-component link as a link, never its target. Operations on
//! contents (`read`, `read_range`, `write`, `append`, `list`, `glob`,
//! `copy`) follow links under the containment check, which refuses a
//! link that resolves outside the root and a path that passes through
//! a dangling link.

#[cfg(test)]
mod tests;

#[cfg(unix)]
#[path = "real/unix.rs"]
mod platform;
#[cfg(windows)]
#[path = "real/windows.rs"]
mod platform;
#[cfg(not(any(unix, windows)))]
#[path = "real/fallback.rs"]
mod platform;

use std::borrow::Cow;
use std::ffi::OsStr;
use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};

use crate::error::{PathReason, VfsError};
use crate::glob::{GlobToken, compile_glob, matches_tokens, validate_canonical_glob};
use crate::path::{VfsPath, canonicalize_absolute};
use crate::stat::{Entry, Stat};
use crate::traits::{AcquireContext, ExecId, Vfs, VfsAccess};

/// Uniquifies failure-atomic temp file names within the process.
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Maximum collisions tolerated while allocating a sibling temp file.
const TEMP_ATTEMPTS: usize = 256;

/// Maps an I/O failure to the error kind the trait surface promises.
fn map_io(path: &str, err: &std::io::Error) -> VfsError {
    let path = path.to_owned();
    match err.kind() {
        std::io::ErrorKind::NotFound => VfsError::NotFound { path },
        std::io::ErrorKind::AlreadyExists => VfsError::AlreadyExists { path },
        std::io::ErrorKind::IsADirectory => VfsError::IsADirectory { path },
        std::io::ErrorKind::NotADirectory => VfsError::NotADirectory { path },
        std::io::ErrorKind::DirectoryNotEmpty => VfsError::DirectoryNotEmpty { path },
        kind => VfsError::Io {
            path,
            kind,
            raw_os_error: err.raw_os_error(),
            message: err.to_string(),
        },
    }
}

/// Whether a [`RealBackend`] accepts mutations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Writability {
    /// Reads and mutations are both served.
    ReadWrite,
    /// Reads are served, and every mutation is refused with
    /// [`VfsError::ReadOnly`].
    ReadOnly,
}

/// A filesystem backend that maps virtual paths onto real files and
/// directories.
///
/// Each operation calls `std::fs` directly. A backend built with
/// [`RealBackend::rooted`] keeps every path inside its root directory.
/// It checks containment both lexically and after canonicalizing the
/// path. Writes, copies, and renames are failure-atomic.
///
/// Sessions from this backend and its clones share a lock. A write or
/// copy holds it exclusively through staging, publication and cleanup, so
/// another session cannot observe or change its temporary file mid-write.
/// Separately constructed backends and external filesystem access do not
/// participate. The default `str_replace` reads and writes separately.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct RealBackend {
    /// `None` in identity mode; `Some(canonical_root)` in rooted mode.
    root: Option<PathBuf>,
    read_only: bool,
    gate: Arc<RwLock<()>>,
}

impl RealBackend {
    /// Creates a backend whose virtual paths are the real paths.
    ///
    /// Virtual `/a/b` is real `/a/b`. On Windows, virtual `/C:/a/b` is
    /// real `C:\a\b`. The backend applies no containment check.
    #[must_use]
    pub fn identity() -> RealBackend {
        RealBackend {
            root: None,
            read_only: false,
            gate: Arc::default(),
        }
    }

    /// Creates a backend rooted at the real directory `dir`, like a
    /// `chroot`.
    ///
    /// The virtual root `/` maps to `dir`. The constructor canonicalizes
    /// `dir` and checks that it is a directory. Every path the backend
    /// resolves must stay inside the canonical root.
    ///
    /// # Errors
    ///
    /// Returns [`VfsError::NotUtf8`] when `dir` is not UTF-8,
    /// [`VfsError::NotFound`] when `dir` is absent,
    /// [`VfsError::NotADirectory`] when it is not a directory, or
    /// [`VfsError::Io`] on another operating-system failure (such as
    /// permission denied while canonicalizing `dir`).
    pub fn rooted(dir: impl AsRef<Path>) -> Result<RealBackend, VfsError> {
        Self::rooted_path(dir.as_ref())
    }

    fn rooted_path(dir: &Path) -> Result<RealBackend, VfsError> {
        let bytes = dir.as_os_str().as_encoded_bytes();
        let display = std::str::from_utf8(bytes).map_err(|err| VfsError::NotUtf8 {
            path: std::str::from_utf8(&bytes[..err.valid_up_to()])
                .unwrap_or_default()
                .to_owned(),
            valid_up_to: err.valid_up_to(),
        })?;
        let canonical = fs::canonicalize(dir).map_err(|err| map_io(display, &err))?;
        if !canonical.is_dir() {
            return Err(VfsError::NotADirectory {
                path: display.to_owned(),
            });
        }
        Ok(RealBackend {
            root: Some(canonical),
            read_only: false,
            gate: Arc::default(),
        })
    }

    /// Sets whether the backend rejects all mutations.
    #[must_use]
    pub(crate) fn with_read_only(mut self, read_only: bool) -> RealBackend {
        self.read_only = read_only;
        self
    }

    /// Sets whether the backend accepts mutations. [`Writability::ReadOnly`]
    /// rejects all of them.
    #[must_use]
    pub fn with_writability(self, writability: Writability) -> RealBackend {
        self.with_read_only(match writability {
            Writability::ReadWrite => false,
            Writability::ReadOnly => true,
        })
    }

    /// Whether the claims over this backend fold case: a rooted backend
    /// on a platform whose file systems fold it.
    pub(crate) fn folds_case(&self) -> bool {
        self.root.is_some() && platform::FOLDS_CASE
    }
}

impl Vfs for RealBackend {
    fn acquire(&mut self, cx: &AcquireContext) -> Result<Box<dyn VfsAccess>, VfsError> {
        let _ = cx;
        Ok(Box::new(RealAccess(self.clone())))
    }

    fn release(&mut self, id: ExecId) -> Result<(), VfsError> {
        let _ = id;
        Ok(())
    }

    fn read_only(&self) -> bool {
        self.read_only
    }
}

/// One identity's session with a [`RealBackend`].
struct RealAccess(RealBackend);

impl RealAccess {
    // Acquire once per operation, before resolution. Helpers called
    // under these guards use the filesystem directly and never relock.
    fn read_guard(&self) -> RwLockReadGuard<'_, ()> {
        self.0.gate.read().unwrap_or_else(PoisonError::into_inner)
    }

    fn write_guard(&self) -> RwLockWriteGuard<'_, ()> {
        self.0.gate.write().unwrap_or_else(PoisonError::into_inner)
    }

    /// Resolves a canonical virtual path to its real path using `contain_fn`
    /// in rooted mode.
    fn resolve_with<'a>(
        &self,
        path: &'a VfsPath,
        contain_fn: fn(&Path, &Path, &VfsPath) -> Result<PathBuf, VfsError>,
    ) -> Result<Cow<'a, Path>, VfsError> {
        match &self.0.root {
            None => Ok(Cow::Borrowed(platform::identity_to_real(path.as_str()))),
            Some(root) => {
                let candidate = join_virtual(root, path.as_str(), path)?;
                contain_fn(root, &candidate, path).map(Cow::Owned)
            }
        }
    }

    fn resolve<'a>(&self, path: &'a VfsPath) -> Result<Cow<'a, Path>, VfsError> {
        self.resolve_with(path, contain)
    }

    fn resolve_no_follow<'a>(&self, path: &'a VfsPath) -> Result<Cow<'a, Path>, VfsError> {
        self.resolve_with(path, contain_no_follow)
    }

    /// Rejects mutations on a read-only backend before anything is touched.
    fn check_writable(&self, path: &VfsPath) -> Result<(), VfsError> {
        if self.0.read_only {
            return Err(VfsError::ReadOnly {
                path: path.to_string(),
            });
        }
        Ok(())
    }

    fn run_glob(&self, pattern: &str, filter: GlobFilter) -> Result<Vec<String>, VfsError> {
        let _guard = self.read_guard();
        validate_canonical_glob(pattern)?;
        let walk_from = canonicalize_absolute(walk_root(pattern))?;
        let root = self.resolve(&walk_from)?;
        if !root.is_dir() {
            return Ok(Vec::new());
        }
        walk_glob(
            &root,
            walk_from.as_str(),
            pattern,
            self.0.root.as_deref(),
            filter,
        )
    }
}

impl VfsAccess for RealAccess {
    fn read(&self, path: &VfsPath) -> Result<Vec<u8>, VfsError> {
        let _guard = self.read_guard();
        let real = self.resolve(path)?;
        if real.is_dir() {
            return Err(VfsError::IsADirectory {
                path: path.to_string(),
            });
        }
        fs::read(&real).map_err(|err| map_io(path.as_str(), &err))
    }

    fn read_range(&self, path: &VfsPath, offset: u64, len: u64) -> Result<Vec<u8>, VfsError> {
        let _guard = self.read_guard();
        let real = self.resolve(path)?;
        if real.is_dir() {
            return Err(VfsError::IsADirectory {
                path: path.to_string(),
            });
        }
        let mut file = File::open(&real).map_err(|err| map_io(path.as_str(), &err))?;
        file.seek(SeekFrom::Start(offset))
            .map_err(|err| map_io(path.as_str(), &err))?;
        let mut buffer = Vec::new();
        file.take(len)
            .read_to_end(&mut buffer)
            .map_err(|err| map_io(path.as_str(), &err))?;
        Ok(buffer)
    }

    fn write(&mut self, path: &VfsPath, contents: &[u8]) -> Result<(), VfsError> {
        self.check_writable(path)?;
        let _guard = self.write_guard();
        let real = self.resolve(path)?;
        if real.is_dir() {
            return Err(VfsError::IsADirectory {
                path: path.to_string(),
            });
        }
        let created = create_parent(&real, path, self.0.root.as_deref())?;
        let result = atomic_write(&real, path, contents);
        if result.is_err() {
            rollback_dirs(&created);
        }
        result
    }

    fn append(&mut self, path: &VfsPath, contents: &[u8]) -> Result<(), VfsError> {
        self.check_writable(path)?;
        let _guard = self.write_guard();
        let real = self.resolve(path)?;
        if real.is_dir() {
            return Err(VfsError::IsADirectory {
                path: path.to_string(),
            });
        }
        let created = create_parent(&real, path, self.0.root.as_deref())?;
        let result = (|| {
            let mut file = fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&real)
                .map_err(|err| map_io(path.as_str(), &err))?;
            file.write_all(contents)
                .map_err(|err| map_io(path.as_str(), &err))
        })();
        if result.is_err() {
            rollback_dirs(&created);
        }
        result
    }

    fn remove(&mut self, path: &VfsPath, recursive: bool) -> Result<(), VfsError> {
        self.check_writable(path)?;
        let _guard = self.write_guard();
        if path.as_str() == "/" {
            return Err(VfsError::RootProtected {
                path: path.to_string(),
            });
        }
        let real = self.resolve_no_follow(path)?;
        let metadata = fs::symlink_metadata(&real).map_err(|err| map_io(path.as_str(), &err))?;
        if metadata.is_dir() {
            if recursive {
                fs::remove_dir_all(&real)
            } else {
                fs::remove_dir(&real)
            }
        } else if platform::is_dir_link(&metadata) {
            fs::remove_dir(&real)
        } else {
            fs::remove_file(&real)
        }
        .map_err(|err| map_io(path.as_str(), &err))
    }

    fn exists(&self, path: &VfsPath) -> Result<bool, VfsError> {
        let _guard = self.read_guard();
        let real = self.resolve_no_follow(path)?;
        match fs::symlink_metadata(&real) {
            Ok(_) => Ok(true),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(map_io(path.as_str(), &err)),
        }
    }

    fn glob(&self, pattern: &str) -> Result<Vec<String>, VfsError> {
        self.run_glob(pattern, GlobFilter::Any)
    }

    fn glob_kind(&self, pattern: &str, dirs_only: bool) -> Result<Vec<String>, VfsError> {
        let filter = if dirs_only {
            GlobFilter::DirsOnly
        } else {
            GlobFilter::FilesOnly
        };
        self.run_glob(pattern, filter)
    }

    fn list(&self, path: &VfsPath) -> Result<Vec<Entry>, VfsError> {
        let _guard = self.read_guard();
        let real = self.resolve(path)?;
        let entries = fs::read_dir(&real).map_err(|err| map_io(path.as_str(), &err))?;
        let mut result = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|err| map_io(path.as_str(), &err))?;
            let file_name = entry.file_name();
            let name = utf8_name(&file_name, path.as_str())?;
            let metadata = entry
                .metadata()
                .map_err(|err| map_io(path.as_str(), &err))?;
            result.push(Entry::new(name, stat_of(&metadata)));
        }
        result.sort_unstable_by(|a, b| a.name.cmp(&b.name));
        Ok(result)
    }

    fn stat(&self, path: &VfsPath) -> Result<Stat, VfsError> {
        let _guard = self.read_guard();
        let real = self.resolve_no_follow(path)?;
        let metadata = fs::symlink_metadata(&real).map_err(|err| map_io(path.as_str(), &err))?;
        Ok(stat_of(&metadata))
    }

    fn mkdir(&mut self, path: &VfsPath, recursive: bool) -> Result<(), VfsError> {
        self.check_writable(path)?;
        let _guard = self.write_guard();
        let real = self.resolve_no_follow(path)?;
        if fs::symlink_metadata(&real).is_ok() {
            return Err(VfsError::AlreadyExists {
                path: path.to_string(),
            });
        }
        if recursive {
            let created = create_parent(&real, path, self.0.root.as_deref())?;
            let result = fs::create_dir(&real).map_err(|err| map_io(path.as_str(), &err));
            if result.is_err() {
                rollback_dirs(&created);
            }
            result
        } else {
            if let Some((v_parent, _)) = path.as_str().rsplit_once('/')
                && !v_parent.is_empty()
                && let Some(r_parent) = real.parent()
                && let Ok(meta) = fs::metadata(r_parent)
                && !meta.is_dir()
            {
                return Err(VfsError::NotADirectory {
                    path: v_parent.to_owned(),
                });
            }
            fs::create_dir(&real).map_err(|err| map_io(path.as_str(), &err))
        }
    }

    fn rename(&mut self, from: &VfsPath, to: &VfsPath) -> Result<(), VfsError> {
        self.check_writable(from)?;
        let _guard = self.write_guard();
        if from.as_str() == "/" {
            return Err(VfsError::RootProtected {
                path: from.to_string(),
            });
        }
        if to.as_str() == "/" {
            return Err(VfsError::RootProtected {
                path: to.to_string(),
            });
        }
        if to
            .as_str()
            .strip_prefix(from.as_str())
            .is_some_and(|rest| rest.starts_with('/'))
        {
            return Err(VfsError::InvalidPath {
                path: from.to_string(),
                reason: PathReason::IntoDescendant,
            });
        }
        let real_from = self.resolve_no_follow(from)?;
        let real_to = self.resolve_no_follow(to)?;
        let from_meta =
            fs::symlink_metadata(&real_from).map_err(|err| map_io(from.as_str(), &err))?;
        if from == to {
            return Ok(());
        }
        let from_is_dir = from_meta.is_dir();
        if from_is_dir
            && let (Ok(canon_from), Some(to_parent)) =
                (fs::canonicalize(&real_from), real_to.parent())
            && let Ok(canon_parent) = fs::canonicalize(to_parent)
            && canon_parent.starts_with(&canon_from)
        {
            return Err(VfsError::InvalidPath {
                path: from.to_string(),
                reason: PathReason::IntoDescendant,
            });
        }
        if let RenameDest::SameDir = check_rename_dest(&real_from, &real_to, from_is_dir, to)? {
            return Ok(());
        }
        let created = create_parent(&real_to, to, self.0.root.as_deref())?;
        // Leave the destination intact until the filesystem commits the rename.
        match fs::rename(&real_from, &real_to) {
            Ok(()) => Ok(()),
            Err(err) => {
                rollback_dirs(&created);
                let blame = match err.kind() {
                    std::io::ErrorKind::IsADirectory
                    | std::io::ErrorKind::NotADirectory
                    | std::io::ErrorKind::DirectoryNotEmpty => to.as_str(),
                    _ => from.as_str(),
                };
                Err(map_io(blame, &err))
            }
        }
    }

    fn copy(&mut self, from: &VfsPath, to: &VfsPath) -> Result<(), VfsError> {
        self.check_writable(to)?;
        let _guard = self.write_guard();
        let real_from = self.resolve(from)?;
        let real_to = self.resolve(to)?;
        if real_from.is_dir() {
            return Err(VfsError::IsADirectory {
                path: from.to_string(),
            });
        }
        if real_to.is_dir() {
            return Err(VfsError::IsADirectory {
                path: to.to_string(),
            });
        }
        let bytes = fs::read(&real_from).map_err(|err| map_io(from.as_str(), &err))?;
        let created = create_parent(&real_to, to, self.0.root.as_deref())?;
        let result = atomic_write(&real_to, to, &bytes);
        if result.is_err() {
            rollback_dirs(&created);
        }
        result
    }
}

enum RenameDest {
    Ready,
    SameDir,
}

fn check_rename_dest(
    real_from: &Path,
    real_to: &Path,
    from_is_dir: bool,
    to: &VfsPath,
) -> Result<RenameDest, VfsError> {
    match fs::symlink_metadata(real_to) {
        Ok(to_meta) => {
            let to_is_dir = to_meta.is_dir();
            if !from_is_dir && to_is_dir {
                return Err(VfsError::IsADirectory {
                    path: to.to_string(),
                });
            }
            if from_is_dir && !to_is_dir {
                return Err(VfsError::NotADirectory {
                    path: to.to_string(),
                });
            }
            if from_is_dir && to_is_dir {
                let same_dir = fs::canonicalize(real_from)
                    // lint-allow(swallowed-error): canonicalize failure falls back to non-same-dir check
                    .ok()
                    // lint-allow(swallowed-error): canonicalize failure falls back to non-same-dir check
                    .zip(fs::canonicalize(real_to).ok())
                    .is_some_and(|(a, b)| a == b);
                if same_dir {
                    return Ok(RenameDest::SameDir);
                }
                let mut entries = fs::read_dir(real_to).map_err(|err| map_io(to.as_str(), &err))?;
                if let Some(entry) = entries.next() {
                    entry.map_err(|err| map_io(to.as_str(), &err))?;
                    return Err(VfsError::DirectoryNotEmpty {
                        path: to.to_string(),
                    });
                }
            }
            Ok(RenameDest::Ready)
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(RenameDest::Ready),
        Err(err) => Err(map_io(to.as_str(), &err)),
    }
}

/// Joins a canonical virtual path onto a real directory.
fn join_virtual(root: &Path, virtual_path: &str, original: &VfsPath) -> Result<PathBuf, VfsError> {
    let mut real = root.to_path_buf();
    for segment in virtual_path.split('/').filter(|s| !s.is_empty()) {
        let mut components = Path::new(segment).components();
        let one_normal = matches!(
            (components.next(), components.next()),
            (Some(std::path::Component::Normal(_)), None)
        );
        if !one_normal {
            return Err(outside(
                original,
                format!("{original} has a path segment that is not one plain name"),
            ));
        }
        real.push(segment);
    }
    Ok(real)
}

/// The refusal of `original`, which leaves the root as `detail` says.
fn outside(original: &VfsPath, detail: String) -> VfsError {
    VfsError::OutsideRoot {
        path: original.to_string(),
        detail,
    }
}

/// Canonicalize containment: the candidate's nearest existing ancestor
/// is canonicalized and must sit under the (already canonical) root;
/// the missing tail is re-appended lexically.
fn contain(root: &Path, candidate: &Path, original: &VfsPath) -> Result<PathBuf, VfsError> {
    let escapes = || outside(original, format!("{original} escapes the mounted root"));
    let mut ancestor = candidate;
    let mut tail: Vec<&OsStr> = Vec::new();
    loop {
        if ancestor.exists() {
            let canonical =
                fs::canonicalize(ancestor).map_err(|err| map_io(original.as_str(), &err))?;
            if !canonical.starts_with(root) {
                return Err(escapes());
            }
            let mut resolved = canonical;
            for component in tail.iter().rev() {
                resolved.push(component);
            }
            if !resolved.starts_with(root) {
                return Err(escapes());
            }
            return Ok(resolved);
        }
        if ancestor.symlink_metadata().is_ok() {
            return Err(outside(
                original,
                format!("{original} passes through a dangling symbolic link"),
            ));
        }
        let Some(parent) = ancestor.parent() else {
            return Err(escapes());
        };
        let Some(name) = ancestor.file_name() else {
            return Err(escapes());
        };
        tail.push(name);
        ancestor = parent;
    }
}

/// No-follow containment: the candidate's parent is contained as in
/// [`contain`], and the final component is appended unchanged.
fn contain_no_follow(
    root: &Path,
    candidate: &Path,
    original: &VfsPath,
) -> Result<PathBuf, VfsError> {
    if candidate == root {
        return Ok(root.to_path_buf());
    }
    let (Some(parent), Some(name)) = (candidate.parent(), candidate.file_name()) else {
        return Err(outside(
            original,
            format!("{original} escapes the mounted root"),
        ));
    };
    let mut resolved = contain(root, parent, original)?;
    resolved.push(name);
    if !resolved.starts_with(root) {
        return Err(outside(
            original,
            format!("{original} escapes the mounted root"),
        ));
    }
    Ok(resolved)
}

/// Writes `contents` to `dest`, the real path of `path`, failure-atomically.
fn atomic_write(dest: &Path, path: &VfsPath, contents: &[u8]) -> Result<(), VfsError> {
    let Some(parent) = dest.parent() else {
        return Err(VfsError::Backend {
            message: format!("write destination of {path} has no parent directory"),
        });
    };
    let Some(dest_name) = dest.file_name() else {
        return Err(VfsError::Backend {
            message: format!("write destination of {path} has no file name"),
        });
    };
    let failed = |err: std::io::Error| map_io(path.as_str(), &err);
    let (temp, mut file) = create_temp_file(parent, dest_name, path, &failed)?;
    let outcome = (|| {
        platform::copy_permissions(dest, &file).map_err(failed)?;
        file.write_all(contents).map_err(failed)?;
        file.sync_all().map_err(failed)?;
        drop(file);
        fs::rename(&temp, dest).map_err(failed)
    })();
    if outcome.is_err() {
        // lint-allow(drop-call-result): best-effort temp file cleanup after failed write
        let _ = fs::remove_file(&temp);
    }
    outcome
}

fn create_temp_file(
    parent: &Path,
    dest_name: &OsStr,
    path: &VfsPath,
    failed: &impl Fn(std::io::Error) -> VfsError,
) -> Result<(PathBuf, fs::File), VfsError> {
    // A missing destination can itself have the next temp name. Give
    // the sibling a different leading dot count, even after case folding
    // or trimming trailing dots and spaces.
    let dest = dest_name.as_encoded_bytes();
    let prefix = if dest.starts_with(b".") && !dest.starts_with(b"..") {
        "..vfs-tmp-"
    } else {
        ".vfs-tmp-"
    };
    let pid = std::process::id();
    let mut name = String::with_capacity(32);
    let mut temp = parent.join(".vfs-tmp");
    for _ in 0..TEMP_ATTEMPTS {
        let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        name.clear();
        let _ = write!(name, "{prefix}{pid}-{seq}");
        temp.set_file_name(&name);
        match OpenOptions::new().write(true).create_new(true).open(&temp) {
            Ok(file) => return Ok((temp, file)),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(failed(err)),
        }
    }
    Err(VfsError::Backend {
        message: format!("could not allocate temporary file for {path}"),
    })
}

/// Creates the destination's missing ancestor directories top-down.
fn create_parent(
    real: &Path,
    path: &VfsPath,
    root: Option<&Path>,
) -> Result<Vec<PathBuf>, VfsError> {
    let mut pairs: Vec<(&str, &Path)> = Vec::new();
    let mut v_cur = path.as_str();
    let mut r_cur = real;
    while let Some((v_parent, _)) = v_cur.rsplit_once('/') {
        let Some(r_parent) = r_cur.parent() else {
            break;
        };
        // An in-root link can shorten the resolved path. The virtual
        // parent count alone must never take us to or above the mount.
        if v_parent.is_empty()
            || root.is_some_and(|root| r_parent == root || !r_parent.starts_with(root))
        {
            break;
        }
        pairs.push((v_parent, r_parent));
        v_cur = v_parent;
        r_cur = r_parent;
    }

    let mut created = Vec::new();
    for (v_anc, r_anc) in pairs.into_iter().rev() {
        match fs::metadata(r_anc) {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => {
                rollback_dirs(&created);
                return Err(VfsError::NotADirectory {
                    path: v_anc.to_owned(),
                });
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => match fs::create_dir(r_anc) {
                Ok(()) => created.push(r_anc.to_path_buf()),
                Err(create_err) if create_err.kind() == std::io::ErrorKind::AlreadyExists => {
                    if !fs::metadata(r_anc).is_ok_and(|meta| meta.is_dir()) {
                        rollback_dirs(&created);
                        return Err(VfsError::NotADirectory {
                            path: v_anc.to_owned(),
                        });
                    }
                }
                Err(create_err) => {
                    rollback_dirs(&created);
                    return Err(map_io(v_anc, &create_err));
                }
            },
            Err(err) => {
                rollback_dirs(&created);
                return Err(map_io(v_anc, &err));
            }
        }
    }
    Ok(created)
}

/// Removes directories newly created by [`create_parent`] in reverse order.
fn rollback_dirs(created: &[PathBuf]) {
    for dir in created.iter().rev() {
        // lint-allow(drop-call-result): best-effort directory rollback after failed create
        let _ = fs::remove_dir(dir);
    }
}

/// The directory the walk must start from.
fn walk_root(pattern: &str) -> &str {
    let literal = match pattern.find('*') {
        Some(star) => &pattern[..star],
        None => pattern,
    };
    match literal.rfind('/') {
        Some(0) | None => "/",
        Some(slash) => &literal[..slash],
    }
}

fn virtual_child(holder: &str, name: &str) -> String {
    if holder == "/" {
        format!("/{name}")
    } else {
        format!("{holder}/{name}")
    }
}

/// A single real entry name that can be used verbatim in a virtual path.
/// A literal Unix backslash would be read as a separator on the way back.
fn utf8_name<'a>(name: &'a OsStr, holder: &str) -> Result<&'a str, VfsError> {
    let name = std::str::from_utf8(name.as_encoded_bytes()).map_err(|err| VfsError::NotUtf8 {
        path: holder.to_owned(),
        valid_up_to: err.valid_up_to(),
    })?;
    if name.contains('\\') {
        return Err(VfsError::InvalidPath {
            path: virtual_child(holder, name),
            reason: PathReason::Backslash,
        });
    }
    Ok(name)
}

/// Which entry types [`walk_glob`] keeps.
#[derive(Clone, Copy)]
enum GlobFilter {
    Any,
    FilesOnly,
    DirsOnly,
}

struct WalkFrame {
    real_dir: PathBuf,
    virtual_dir: String,
    reachable: Vec<bool>,
    is_canonical: bool,
}

/// Stateful iterative glob walker maintaining one shared ancestor stack and
/// one reusable reachability scratch buffer across the entire traversal.
/// In `rem`, `None` is a `**` segment and `Some(tokens)` is a single segment.
/// In `stack`, `None` pops one active ancestor and `Some(frame)` enters a directory.
struct GlobWalker<'a> {
    rem: Vec<Option<Vec<GlobToken>>>,
    rooted_base: Option<&'a Path>,
    filter: GlobFilter,
    matches: Vec<String>,
    stack: Vec<Option<WalkFrame>>,
    active_ancestors: Vec<PathBuf>,
    next_reachable: Vec<bool>,
}

impl GlobWalker<'_> {
    fn run(&mut self) -> Result<(), VfsError> {
        while let Some(step) = self.stack.pop() {
            let Some(frame) = step else {
                self.active_ancestors.pop();
                continue;
            };
            let failed = |err: std::io::Error| map_io(&frame.virtual_dir, &err);
            let entries = fs::read_dir(&frame.real_dir).map_err(failed)?;
            let canon = if frame.is_canonical {
                Some(frame.real_dir)
            } else {
                // lint-allow(swallowed-error): glob walker skips canonicalize failure on inaccessible dir
                fs::canonicalize(&frame.real_dir).ok()
            };
            if let Some(canon) = canon {
                self.active_ancestors.push(canon);
                self.stack.push(None);
            }
            for entry in entries {
                let entry = entry.map_err(failed)?;
                let file_name = entry.file_name();
                let name = utf8_name(&file_name, &frame.virtual_dir)?;
                step_reachable(
                    &self.rem,
                    &frame.reachable,
                    name.as_bytes(),
                    &mut self.next_reachable,
                );
                let is_match = self.next_reachable[self.rem.len()];
                let should_descend = self.next_reachable[..self.rem.len()].iter().any(|&b| b);
                if !is_match && !should_descend {
                    continue;
                }
                let file_type = entry.file_type().map_err(failed)?;
                let child_path = || virtual_child(&frame.virtual_dir, name);
                if file_type.is_symlink() {
                    self.visit_symlink(&entry.path(), child_path(), is_match, should_descend);
                } else if file_type.is_dir() {
                    let record =
                        is_match && matches!(self.filter, GlobFilter::Any | GlobFilter::DirsOnly);
                    if record && !should_descend {
                        self.matches.push(child_path());
                    } else if should_descend {
                        let child_virtual = child_path();
                        if record {
                            self.matches.push(child_virtual.clone());
                        }
                        self.stack.push(Some(WalkFrame {
                            real_dir: entry.path(),
                            virtual_dir: child_virtual,
                            reachable: self.next_reachable.clone(),
                            is_canonical: false,
                        }));
                    }
                } else if file_type.is_file()
                    && is_match
                    && matches!(self.filter, GlobFilter::Any | GlobFilter::FilesOnly)
                {
                    self.matches.push(child_path());
                }
            }
        }
        Ok(())
    }

    fn visit_symlink(
        &mut self,
        link_path: &Path,
        child_virtual: String,
        is_match: bool,
        should_descend: bool,
    ) {
        // lint-allow(swallowed-error): glob walker skips dangling or inaccessible symlinks
        let Ok(canonical) = fs::canonicalize(link_path) else {
            return;
        };
        if let Some(root) = self.rooted_base
            && !canonical.starts_with(root)
        {
            return;
        }
        // lint-allow(swallowed-error): glob walker skips dangling or inaccessible symlink targets
        let Ok(meta) = fs::metadata(&canonical) else {
            return;
        };
        if meta.is_dir() {
            let record = is_match && matches!(self.filter, GlobFilter::Any | GlobFilter::DirsOnly);
            let descend = should_descend && !self.active_ancestors.contains(&canonical);
            if record && !descend {
                self.matches.push(child_virtual);
            } else if descend {
                if record {
                    self.matches.push(child_virtual.clone());
                }
                self.stack.push(Some(WalkFrame {
                    real_dir: canonical,
                    virtual_dir: child_virtual,
                    reachable: self.next_reachable.clone(),
                    is_canonical: true,
                }));
            }
        } else if meta.is_file()
            && is_match
            && matches!(self.filter, GlobFilter::Any | GlobFilter::FilesOnly)
        {
            self.matches.push(child_virtual);
        }
    }
}

/// Iteratively walks `root_dir` (virtual path `virtual_root`) matching the
/// canonical `pattern`.
fn walk_glob(
    root_dir: &Path,
    virtual_root: &str,
    pattern: &str,
    rooted_base: Option<&Path>,
    filter: GlobFilter,
) -> Result<Vec<String>, VfsError> {
    let base_depth = crate::handle::path_segments(virtual_root).count();
    let rem: Vec<Option<Vec<GlobToken>>> = crate::handle::path_segments(pattern)
        .skip(base_depth)
        .map(|seg| (seg != "**").then(|| compile_glob(seg.as_bytes())))
        .collect();
    if rem.is_empty() {
        return Ok(Vec::new());
    }
    let state_len = rem.len() + 1;
    let mut init = vec![false; state_len];
    init[0] = true;
    propagate_double_stars(&rem, &mut init);

    let mut walker = GlobWalker {
        rem,
        rooted_base,
        filter,
        matches: Vec::new(),
        stack: vec![Some(WalkFrame {
            real_dir: root_dir.to_path_buf(),
            virtual_dir: virtual_root.to_owned(),
            reachable: init,
            is_canonical: false,
        })],
        active_ancestors: Vec::new(),
        next_reachable: vec![false; state_len],
    };
    walker.run()?;
    walker.matches.sort_unstable();
    Ok(walker.matches)
}

fn propagate_double_stars(rem: &[Option<Vec<GlobToken>>], state: &mut [bool]) {
    // An interior `**/` may consume zero segments, including its slash.
    // A final `/**` requires a child to supply the preceding slash, so
    // only step_reachable can advance to the accepting state.
    for i in 0..rem.len().saturating_sub(1) {
        if state[i] && rem[i].is_none() {
            state[i + 1] = true;
        }
    }
}

fn step_reachable(
    rem: &[Option<Vec<GlobToken>>],
    current: &[bool],
    name: &[u8],
    next: &mut [bool],
) {
    next.fill(false);
    for i in 0..rem.len() {
        if !current[i] {
            continue;
        }
        match &rem[i] {
            None => {
                next[i] = true;
                next[i + 1] = true;
            }
            Some(tokens) => {
                if matches_tokens(tokens, name) {
                    next[i + 1] = true;
                }
            }
        }
    }
    propagate_double_stars(rem, next);
}

/// Builds metadata from only the fields the operating system tracks.
fn stat_of(metadata: &fs::Metadata) -> Stat {
    Stat::new(platform::file_type_of(metadata.file_type()), metadata.len())
        .with_mode(platform::mode_of(metadata))
        .with_modified(metadata.modified().ok())
        .with_created(metadata.created().ok())
}
