//! The generic in-memory backend.
//!
//! [`MemoryBackend`] implements the VFS trait surface in memory: bytes
//! keyed by canonical path, writes that materialize
//! their ancestor directories (no `mkdir` needed before a write), and
//! strict removals (absent is `NotFound`; a non-empty directory without
//! `recursive` is an error). `ExecId` attribution is accepted as a no-op:
//! every session shares the one map. The storage lives until the last clone
//! of the backend and the last session are dropped, and listings and globs
//! come back sorted, through a `BTreeSet` for a listing and an explicit sort
//! for a glob.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::error::{PathReason, VfsError};
use crate::glob::{compile_glob, matches_tokens, validate_glob_pattern};
use crate::path::VfsPath;
use crate::stat::{Entry, FileType, Stat};
use crate::traits::{AcquireContext, ExecId, Vfs, VfsAccess};

/// The storage one backend shares with every session it vends. `BTreeMap`
/// and `BTreeSet` keep listing and glob results ordered without a sort
/// step.
#[derive(Debug)]
struct Tree {
    /// File contents by canonical path.
    files: BTreeMap<String, Vec<u8>>,
    /// Every directory, including each file's ancestors. The root is
    /// always present.
    dirs: BTreeSet<String>,
}

impl Default for Tree {
    fn default() -> Self {
        Tree {
            files: BTreeMap::new(),
            dirs: BTreeSet::from(["/".to_owned()]),
        }
    }
}

/// The ancestor directories of `path`, rootward: `/a/b/c` yields `/a`
/// then `/a/b`. The root itself is always present, so it is never yielded.
fn ancestors(path: &str) -> impl Iterator<Item = &str> {
    path.match_indices('/').skip(1).map(|(pos, _)| &path[..pos])
}

/// Returns whether `candidate` is a strict descendant of `dir`.
fn is_descendant(candidate: &str, dir: &str) -> bool {
    if dir == "/" {
        candidate.len() > 1
    } else {
        candidate
            .strip_prefix(dir)
            .is_some_and(|rest| rest.starts_with('/'))
    }
}

/// Returns the immediate child name of `candidate` under `dir`, if any.
fn direct_child<'a>(candidate: &'a str, dir: &str) -> Option<&'a str> {
    let rest = if dir == "/" {
        candidate.strip_prefix('/')?
    } else {
        candidate.strip_prefix(dir)?.strip_prefix('/')?
    };
    (!rest.is_empty() && !rest.contains('/')).then_some(rest)
}

impl Tree {
    /// Whether `path` is a file or a directory.
    fn contains(&self, path: &str) -> bool {
        self.files.contains_key(path) || self.dirs.contains(path)
    }

    /// Whether `path` has any descendants.
    fn has_children(&self, path: &str) -> bool {
        self.files.keys().any(|key| is_descendant(key, path))
            || self.dirs.iter().any(|key| is_descendant(key, path))
    }

    /// Metadata for a path known to exist, or `None`. Times and mode are
    /// `None`: the memory backend does not track them, and an invented
    /// mtime would be nondeterministic.
    fn stat_of(&self, path: &str) -> Option<Stat> {
        if let Some(bytes) = self.files.get(path) {
            return Some(Stat::new(FileType::File, bytes.len() as u64));
        }
        if self.dirs.contains(path) {
            return Some(Stat::new(FileType::Directory, 0));
        }
        None
    }

    /// Validates that `path` can receive a file: no directory already sits
    /// at `path` and no ancestor is a file. Failure-atomic: callers run
    /// this before any mutation.
    fn check_file_destination(&self, path: &str) -> Result<(), VfsError> {
        if self.dirs.contains(path) {
            return Err(VfsError::IsADirectory {
                path: path.to_owned(),
            });
        }
        if let Some(ancestor) = ancestors(path).find(|ancestor| self.files.contains_key(*ancestor))
        {
            return Err(VfsError::NotADirectory {
                path: ancestor.to_owned(),
            });
        }
        Ok(())
    }

    /// Inserts every missing ancestor directory of `path`.
    fn create_ancestors(&mut self, path: &str) {
        for ancestor in ancestors(path) {
            if !self.dirs.contains(ancestor) {
                self.dirs.insert(ancestor.to_owned());
            }
        }
    }
}

/// An in-memory [`Vfs`] backend.
///
/// Files are stored in a [`BTreeMap`] keyed by canonical path. Directory
/// listings and glob results come back sorted. Clones share the same
/// storage. `MemoryBackend::default()` returns an empty backend, the same
/// as `new()`.
#[derive(Debug, Default, Clone)]
#[non_exhaustive]
pub struct MemoryBackend {
    tree: Arc<Mutex<Tree>>,
}

impl MemoryBackend {
    /// Creates an empty in-memory backend.
    #[must_use]
    pub fn new() -> MemoryBackend {
        MemoryBackend::default()
    }
}

impl Vfs for MemoryBackend {
    fn acquire(&mut self, cx: &AcquireContext) -> Result<Box<dyn VfsAccess>, VfsError> {
        // Attribution is accepted as a no-op: every session shares the
        // one map, and where conflicts are checked, the claims model
        // above the backend checks them.
        let _ = cx;
        Ok(Box::new(MemoryAccess {
            tree: Arc::clone(&self.tree),
        }))
    }

    fn release(&mut self, id: ExecId) -> Result<(), VfsError> {
        let _ = id;
        Ok(())
    }
}

/// One identity's session with a [`MemoryBackend`]. The identity is
/// dropped on the floor: the map is shared and attribution is a no-op.
struct MemoryAccess {
    tree: Arc<Mutex<Tree>>,
}

impl MemoryAccess {
    /// Poison-safe lock on the storage, held per call.
    fn tree(&self) -> MutexGuard<'_, Tree> {
        self.tree.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl VfsAccess for MemoryAccess {
    fn read(&self, path: &VfsPath) -> Result<Vec<u8>, VfsError> {
        self.read_range(path, 0, usize::MAX as u64)
    }

    fn read_range(&self, path: &VfsPath, offset: u64, len: u64) -> Result<Vec<u8>, VfsError> {
        let tree = self.tree();
        if let Some(bytes) = tree.files.get(path.as_str()) {
            return crate::traits::copy_range(bytes, offset, len);
        }
        if tree.dirs.contains(path.as_str()) {
            return Err(VfsError::IsADirectory {
                path: path.to_string(),
            });
        }
        Err(VfsError::NotFound {
            path: path.to_string(),
        })
    }

    fn write(&mut self, path: &VfsPath, contents: &[u8]) -> Result<(), VfsError> {
        let mut tree = self.tree();
        if let Some(existing) = tree.files.get_mut(path.as_str()) {
            existing.clear();
            existing.extend_from_slice(contents);
            return Ok(());
        }
        tree.check_file_destination(path.as_str())?;
        tree.create_ancestors(path.as_str());
        tree.files.insert(path.to_string(), contents.to_vec());
        Ok(())
    }

    fn append(&mut self, path: &VfsPath, contents: &[u8]) -> Result<(), VfsError> {
        let mut tree = self.tree();
        if let Some(bytes) = tree.files.get_mut(path.as_str()) {
            bytes.extend_from_slice(contents);
            return Ok(());
        }
        tree.check_file_destination(path.as_str())?;
        tree.create_ancestors(path.as_str());
        tree.files.insert(path.to_string(), contents.to_vec());
        Ok(())
    }

    fn str_replace(&mut self, path: &VfsPath, old: &str, new: &str) -> Result<(), VfsError> {
        if old.is_empty() {
            return Err(VfsError::Anchor {
                path: path.to_string(),
                anchor: String::new(),
                count: 0,
            });
        }
        let mut tree = self.tree();
        let key = path.as_str();
        let Some(bytes) = tree.files.get_mut(key) else {
            if tree.dirs.contains(key) {
                return Err(VfsError::IsADirectory {
                    path: path.to_string(),
                });
            }
            return Err(VfsError::NotFound {
                path: path.to_string(),
            });
        };
        let text = std::str::from_utf8(bytes).map_err(|err| VfsError::NotUtf8 {
            path: path.to_string(),
            valid_up_to: err.valid_up_to(),
        })?;
        let mut matches = text.match_indices(old);
        let Some((start, _)) = matches.next() else {
            return Err(VfsError::Anchor {
                path: path.to_string(),
                anchor: old.to_owned(),
                count: 0,
            });
        };
        let extra = matches.count();
        if extra > 0 {
            return Err(VfsError::Anchor {
                path: path.to_string(),
                anchor: old.to_owned(),
                count: 1 + extra,
            });
        }
        bytes.splice(start..start + old.len(), new.bytes());
        Ok(())
    }

    fn remove(&mut self, path: &VfsPath, recursive: bool) -> Result<(), VfsError> {
        let mut tree = self.tree();
        let key = path.as_str();
        if tree.files.remove(key).is_some() {
            return Ok(());
        }
        if !tree.dirs.contains(key) {
            return Err(VfsError::NotFound {
                path: path.to_string(),
            });
        }
        if key == "/" {
            return Err(VfsError::RootProtected {
                path: path.to_string(),
            });
        }
        if tree.has_children(key) && !recursive {
            return Err(VfsError::DirectoryNotEmpty {
                path: path.to_string(),
            });
        }
        tree.files.retain(|file, _| !is_descendant(file, key));
        tree.dirs.retain(|dir| !is_descendant(dir, key));
        tree.dirs.remove(key);
        Ok(())
    }

    fn exists(&self, path: &VfsPath) -> Result<bool, VfsError> {
        Ok(self.tree().contains(path.as_str()))
    }

    fn glob(&self, pattern: &str) -> Result<Vec<String>, VfsError> {
        if let Err(reason) = validate_glob_pattern(pattern) {
            return Err(VfsError::InvalidPath {
                path: pattern.to_owned(),
                reason,
            });
        }
        // Compile once, then reuse the tokens across every key, so the
        // per-key tokenization cost is not repeated while the storage
        // lock is held. Matching itself is bounded and non-backtracking.
        let tokens = compile_glob(pattern.as_bytes());
        let tree = self.tree();
        let mut matches: Vec<String> = tree
            .files
            .keys()
            .chain(tree.dirs.iter())
            // The root holds every stored path and is not one itself, so
            // no pattern matches it. Without this, `/*` matches it with
            // an empty segment.
            .filter(|key| key.as_str() != "/" && matches_tokens(&tokens, key.as_bytes()))
            .cloned()
            .collect();
        matches.sort_unstable();
        Ok(matches)
    }

    fn list(&self, path: &VfsPath) -> Result<Vec<Entry>, VfsError> {
        let tree = self.tree();
        let key = path.as_str();
        if tree.files.contains_key(key) {
            return Err(VfsError::NotADirectory {
                path: path.to_string(),
            });
        }
        if !tree.dirs.contains(key) {
            return Err(VfsError::NotFound {
                path: path.to_string(),
            });
        }
        let mut entries = Vec::new();
        for (file_path, bytes) in &tree.files {
            if let Some(name) = direct_child(file_path, key) {
                entries.push(Entry::new(
                    name.to_owned(),
                    Stat::new(FileType::File, bytes.len() as u64),
                ));
            }
        }
        for dir_path in &tree.dirs {
            if let Some(name) = direct_child(dir_path, key) {
                entries.push(Entry::new(
                    name.to_owned(),
                    Stat::new(FileType::Directory, 0),
                ));
            }
        }
        entries.sort_unstable_by(|a, b| a.name.cmp(&b.name));
        Ok(entries)
    }

    fn stat(&self, path: &VfsPath) -> Result<Stat, VfsError> {
        self.tree()
            .stat_of(path.as_str())
            .ok_or_else(|| VfsError::NotFound {
                path: path.to_string(),
            })
    }

    fn mkdir(&mut self, path: &VfsPath, recursive: bool) -> Result<(), VfsError> {
        let mut tree = self.tree();
        let key = path.as_str();
        if tree.contains(key) {
            return Err(VfsError::AlreadyExists {
                path: path.to_string(),
            });
        }
        if let Some(file) = ancestors(key).find(|ancestor| tree.files.contains_key(*ancestor)) {
            return Err(VfsError::NotADirectory {
                path: file.to_owned(),
            });
        }
        if !recursive && ancestors(key).any(|ancestor| !tree.dirs.contains(ancestor)) {
            // The field names the path that did not resolve, as the
            // real-filesystem backend reports it: the target the call
            // addressed, not a sentence about its parent.
            return Err(VfsError::NotFound {
                path: path.to_string(),
            });
        }
        tree.create_ancestors(key);
        tree.dirs.insert(key.to_owned());
        Ok(())
    }

    fn rename(&mut self, from: &VfsPath, to: &VfsPath) -> Result<(), VfsError> {
        let mut tree = self.tree();
        let source = from.as_str();
        let dest = to.as_str();
        if source == "/" {
            return Err(VfsError::RootProtected {
                path: source.to_owned(),
            });
        }
        if is_descendant(dest, source) {
            return Err(VfsError::InvalidPath {
                path: source.to_owned(),
                reason: PathReason::IntoDescendant,
            });
        }
        if tree.files.contains_key(source) {
            tree.check_file_destination(dest)?;
            if source == dest {
                return Ok(());
            }
            tree.create_ancestors(dest);
            if let Some(bytes) = tree.files.remove(source) {
                tree.files.insert(dest.to_owned(), bytes);
            }
            return Ok(());
        }
        if !tree.dirs.contains(source) {
            return Err(VfsError::NotFound {
                path: from.to_string(),
            });
        }
        // A directory moves with its whole subtree. Validation finishes
        // before any mutation, so a failed rename changes nothing.
        if dest == "/" {
            return Err(VfsError::RootProtected {
                path: dest.to_owned(),
            });
        }
        if tree.files.contains_key(dest) {
            return Err(VfsError::NotADirectory {
                path: to.to_string(),
            });
        }
        if tree.dirs.contains(dest) && tree.has_children(dest) {
            return Err(VfsError::DirectoryNotEmpty {
                path: to.to_string(),
            });
        }
        if let Some(ancestor) = ancestors(dest).find(|ancestor| tree.files.contains_key(*ancestor))
        {
            return Err(VfsError::NotADirectory {
                path: ancestor.to_owned(),
            });
        }
        let moved_files: Vec<(String, Vec<u8>)> = tree
            .files
            .extract_if(.., |key, _| is_descendant(key, source))
            .collect();
        let moved_dirs: Vec<String> = tree
            .dirs
            .extract_if(.., |key| is_descendant(key, source))
            .collect();
        for (key, bytes) in moved_files {
            tree.files
                .insert(format!("{dest}{}", &key[source.len()..]), bytes);
        }
        for key in moved_dirs {
            tree.dirs.insert(format!("{dest}{}", &key[source.len()..]));
        }
        tree.dirs.remove(source);
        tree.dirs.remove(dest);
        tree.create_ancestors(dest);
        tree.dirs.insert(dest.to_owned());
        Ok(())
    }

    fn copy(&mut self, from: &VfsPath, to: &VfsPath) -> Result<(), VfsError> {
        let mut tree = self.tree();
        let Some(bytes) = tree.files.get(from.as_str()) else {
            if tree.dirs.contains(from.as_str()) {
                return Err(VfsError::IsADirectory {
                    path: from.to_string(),
                });
            }
            return Err(VfsError::NotFound {
                path: from.to_string(),
            });
        };
        if from == to {
            return tree.check_file_destination(to.as_str());
        }
        let bytes = bytes.clone();
        tree.check_file_destination(to.as_str())?;
        tree.create_ancestors(to.as_str());
        tree.files.insert(to.to_string(), bytes);
        Ok(())
    }
}

#[cfg(test)]
#[path = "memory-tests.rs"]
mod tests;
