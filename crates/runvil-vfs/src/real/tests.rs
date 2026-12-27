//! Tests for the real-filesystem backend, split by topic. The temporary
//! directory and the rooted session helper live here because every
//! topic module uses them.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use super::{RealBackend, Writability, atomic_write, map_io};
use crate::error::VfsError;
use crate::test_support::{assert_backend_crud_parity, assert_mutations_refused, context, path};
use crate::traits::{Vfs, VfsAccess};

mod atomicity;
mod links;
/// The rooted-path, idempotent-remove, and split-glob semantics of
/// the public capability, exercised over the real-filesystem backend.
mod semantics;

/// Tells apart roots one process makes; nextest runs each test in its own
/// process, so the process id tells those apart.
static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);

/// A real-filesystem folder at
/// `<temp>/runvil-tests/<crate>/<label>-<pid>-<n>`, removed on drop.
/// Its name reads no clock and no random generator.
#[derive(Debug)]
struct TempRoot {
    path: PathBuf,
}

impl TempRoot {
    /// Makes the folder for the test named `label`, first removing anything
    /// an earlier process with the same id left at that path.
    #[track_caller]
    fn new(label: &str) -> Self {
        let n = NEXT_ROOT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir()
            // lint-allow(fixed-temp-path): AGENTS.md requires temp dirs named from test label, pid, and counter
            .join("runvil-tests")
            .join(env!("CARGO_PKG_NAME"))
            .join(format!("{label}-{}-{n}", std::process::id()));
        let cleared = match fs::symlink_metadata(&path) {
            Ok(found) if found.is_dir() => fs::remove_dir_all(&path),
            Ok(_) => fs::remove_file(&path),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err),
        };
        if let Err(err) = cleared.and_then(|()| fs::create_dir_all(&path)) {
            panic!("the temp root {} must be created: {err}", path.display());
        }
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        if let Err(err) = fs::remove_dir_all(&self.path)
            && !std::thread::panicking()
        {
            panic!(
                "the temp root {} must be removed: {err}",
                self.path.display()
            );
        }
    }
}

/// Acquires a session on a rooted backend over `dir`.
fn rooted_access(dir: &Path) -> Result<Box<dyn VfsAccess>, VfsError> {
    let mut backend = RealBackend::rooted(dir)?;
    backend.acquire(&context())
}

#[test]
fn a_rooted_backend_round_trips_files_and_directories() -> Result<(), VfsError> {
    let mut roots = Vec::new();
    assert_backend_crud_parity(|label| {
        let temp = TempRoot::new(label);
        let mut access = rooted_access(temp.path())?;
        access.write(&path("/probe.txt")?, b"x")?;
        // The OS tracks modification times; honesty permits Some here.
        assert!(access.stat(&path("/probe.txt")?)?.modified.is_some());
        access.remove(&path("/probe.txt")?, false)?;
        roots.push(temp);
        Ok(access)
    })?;
    drop(roots);
    Ok(())
}

#[test]
fn a_read_only_backend_rejects_every_mutation_but_serves_reads() -> Result<(), VfsError> {
    let temp = TempRoot::new("a_read_only_backend_rejects_every_mutation_but_serves_reads");
    fs::write(temp.path().join("keep.txt"), b"keep")
        .map_err(|err| map_io("seeding the kept file", &err))?;
    let mut backend = RealBackend::rooted(temp.path())?.with_writability(Writability::ReadOnly);
    assert!(Vfs::read_only(&backend));
    let mut access = backend.acquire(&context())?;
    assert_eq!(access.read(&path("/keep.txt")?)?, b"keep");
    assert!(access.exists(&path("/keep.txt")?)?);
    assert_eq!(access.stat(&path("/keep.txt")?)?.size, 4);
    assert_mutations_refused(access.as_mut(), "/keep.txt", |err| {
        assert!(
            matches!(err, VfsError::ReadOnly { .. }),
            "expected a read-only refusal, got {err:?}"
        );
    })?;
    assert_eq!(access.read(&path("/keep.txt")?)?, b"keep");
    assert!(!temp.path().join("new.txt").exists());
    Ok(())
}

#[test]
fn an_identity_backend_maps_virtual_paths_directly_to_real_paths() -> Result<(), VfsError> {
    let temp = TempRoot::new("an_identity_backend_maps_virtual_paths_directly_to_real_paths");
    let real_file = temp.path().join("identity.txt");
    let virtual_spelling = identity_spelling(&real_file);
    let mut backend = RealBackend::identity();
    let mut access = backend.acquire(&context())?;
    access.write(&path(&virtual_spelling)?, b"direct")?;
    assert_eq!(
        fs::read(&real_file).map_err(|err| map_io("reading the real file", &err))?,
        b"direct"
    );
    assert_eq!(access.read(&path(&virtual_spelling)?)?, b"direct");
    assert!(access.exists(&path(&virtual_spelling)?)?);
    Ok(())
}

#[test]
#[cfg(unix)]
fn exists_surfaces_backend_failures_as_errors() -> Result<(), VfsError> {
    let temp = TempRoot::new("exists_surfaces_backend_failures_as_errors");
    let mut access = rooted_access(temp.path())?;
    access.write(&path("/f.txt")?, b"x")?;
    // A lookup through a file ancestor fails with ENOTDIR, not
    // ENOENT: an indeterminate path must not report as absent.
    assert!(matches!(
        access.exists(&path("/f.txt/g.txt")?),
        Err(VfsError::NotADirectory { .. })
    ));
    assert!(!access.exists(&path("/missing.txt")?)?);
    Ok(())
}

#[test]
fn the_rooted_constructor_requires_an_existing_directory() -> Result<(), VfsError> {
    let temp = TempRoot::new("the_rooted_constructor_requires_an_existing_directory");
    fs::write(temp.path().join("f.txt"), b"x").map_err(|err| map_io("seeding the file", &err))?;
    assert!(matches!(
        RealBackend::rooted(temp.path().join("f.txt")),
        Err(VfsError::NotADirectory { .. })
    ));
    assert!(matches!(
        RealBackend::rooted(temp.path().join("missing")),
        Err(VfsError::NotFound { .. })
    ));
    Ok(())
}

#[test]
fn map_io_reports_the_canonical_path_not_the_os_sentence() {
    use std::io::ErrorKind;
    // The kind carries the OS failure; the `path` field holds the
    // canonical path alone, as the field's documented contract
    // promises, so a caller reading it gets a path, never OS text.
    let cases = [
        (ErrorKind::NotFound, "not found: /x"),
        (ErrorKind::AlreadyExists, "already exists: /x"),
        (ErrorKind::IsADirectory, "is a directory: /x"),
        (ErrorKind::NotADirectory, "not a directory: /x"),
        (ErrorKind::DirectoryNotEmpty, "directory not empty: /x"),
    ];
    for (kind, text) in cases {
        assert_eq!(
            map_io("/x", &std::io::Error::from(kind)).to_string(),
            text,
            "the OS detail must not crowd out the path"
        );
    }
    // Any other failure, a denied permission included, keeps its kind,
    // its OS error code, and the OS text beside the path.
    let access_denied = if cfg!(windows) { 5 } else { 13 };
    match map_io("/x", &std::io::Error::from_raw_os_error(access_denied)) {
        VfsError::Io {
            path,
            kind,
            raw_os_error,
            message,
        } => {
            assert_eq!(path, "/x");
            assert_eq!(kind, ErrorKind::PermissionDenied);
            assert_eq!(raw_os_error, Some(access_denied));
            assert!(!message.is_empty());
        }
        other => panic!("expected an I/O failure, got {other:?}"),
    }
    match map_io("/x", &std::io::Error::from(ErrorKind::TimedOut)) {
        VfsError::Io {
            kind, raw_os_error, ..
        } => assert_eq!((kind, raw_os_error), (ErrorKind::TimedOut, None)),
        other => panic!("expected an I/O failure, got {other:?}"),
    }
}

/// The identity-mode virtual spelling of a real path: forward slashes,
/// and a leading slash before a Windows drive letter.
fn identity_spelling(real: &Path) -> String {
    let spelled = real
        .to_str()
        .expect("the temp directory's path is UTF-8")
        .replace('\\', "/");
    if spelled.as_bytes().get(1) == Some(&b':') {
        format!("/{spelled}")
    } else {
        spelled
    }
}

/// A real file name that is not UTF-8: `b`, an unpaired surrogate, `d`.
#[cfg(windows)]
fn non_utf8_name() -> std::ffi::OsString {
    use std::os::windows::ffi::OsStringExt;
    std::ffi::OsString::from_wide(&[u16::from(b'b'), 0xd800, u16::from(b'd')])
}

/// A real file name that is not UTF-8: `b`, a lone continuation byte, `d`.
#[cfg(unix)]
fn non_utf8_name() -> std::ffi::OsString {
    use std::os::unix::ffi::OsStrExt;
    std::ffi::OsStr::from_bytes(b"b\x80d").to_owned()
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "macOS file systems refuse names that are not UTF-8"
)]
fn a_real_name_that_is_not_utf8_is_refused_with_its_offset() -> Result<(), VfsError> {
    let temp = TempRoot::new("a_real_name_that_is_not_utf8_is_refused_with_its_offset");
    let dir = temp.path().join("dir");
    fs::create_dir(&dir).map_err(|err| map_io("creating the directory", &err))?;
    fs::write(dir.join(non_utf8_name()), b"x")
        .map_err(|err| map_io("seeding the non-UTF-8 name", &err))?;
    let access = rooted_access(temp.path())?;
    let refused = || VfsError::NotUtf8 {
        path: "/dir".to_owned(),
        valid_up_to: 1,
    };
    assert_eq!(access.list(&path("/dir")?), Err(refused()));
    assert_eq!(access.glob("/dir/*"), Err(refused()));
    assert_eq!(access.glob("/**"), Err(refused()));
    // A pattern that cannot match inside `/dir` never enters `/dir`, so an
    // unrelated non-UTF-8 entry in `/dir` does not break `/a.txt` or `/*.txt`.
    fs::write(temp.path().join("a.txt"), b"ok")
        .map_err(|err| map_io("seeding the root file", &err))?;
    assert_eq!(access.glob("/a.txt")?, ["/a.txt".to_owned()]);
    assert_eq!(access.glob("/*.txt")?, ["/a.txt".to_owned()]);
    let named = dir.join(non_utf8_name());
    fs::remove_file(&named).map_err(|err| map_io("removing the name", &err))?;
    fs::create_dir(&named).map_err(|err| map_io("creating the directory", &err))?;
    // A root that is not UTF-8 is refused with the part that is.
    let utf8_part = format!("{}/b", identity_spelling(&dir).trim_start_matches('/'));
    match RealBackend::rooted(&named) {
        Err(VfsError::NotUtf8 { path, valid_up_to }) => {
            assert!(path.replace('\\', "/").ends_with(&utf8_part), "{path}");
            assert_eq!(valid_up_to, path.len());
        }
        other => panic!("a root that is not UTF-8 must be refused, got {other:?}"),
    }
    Ok(())
}

#[test]
fn temp_roots_with_one_label_get_distinct_paths_and_drop_removes_the_folder() {
    let label = "temp_roots_with_one_label_get_distinct_paths_and_drop_removes_the_folder";
    let (first, second) = (TempRoot::new(label), TempRoot::new(label));
    assert_ne!(first.path(), second.path());
    let dropped = first.path().to_owned();
    fs::write(dropped.join("f.txt"), b"x").expect("the first root takes a file");
    drop(first);
    assert!(!dropped.exists(), "{} survived its drop", dropped.display());
    assert!(second.path().is_dir(), "the second root outlives the first");
}

#[test]
fn an_atomic_write_addressing_only_a_root_is_a_backend_failure() {
    // A destination without a parent or a file name names nothing
    // below the root; it is a backend impossibility, not a path rule
    // a caller broke, so it must not render as "path is empty".
    let err = atomic_write(
        Path::new("/"),
        &path("/").expect("the root is canonical"),
        b"x",
    )
    .unwrap_err();
    assert!(
        matches!(err, VfsError::Backend { .. }),
        "a root-only destination is not a path-validation failure: {err:?}"
    );
}

#[cfg(windows)]
#[test]
fn a_drive_prefixed_segment_cannot_replace_a_rooted_mounts_root() -> Result<(), VfsError> {
    // A virtual path segment that Windows reads as a drive replaces the
    // whole path when it is pushed, so a rooted mount could be made to
    // name a file on another drive, or a file relative to that drive's
    // current directory. The segment must be refused rather than pushed.
    let temp = TempRoot::new("a_drive_prefixed_segment_cannot_replace_a_rooted_mounts_root");
    let root = temp.path();
    // `/C:/x` splits into the segments `C:` and `x`. Pushing `C:` onto a
    // root replaces it with the drive-relative path `C:`, so the join must
    // refuse instead of answering a path outside the root.
    let err = super::join_virtual(root, "/C:/x", &path("/C:/x")?)
        .expect_err("a drive-prefixed segment replaces the root when pushed");
    assert!(
        matches!(
            err,
            VfsError::OutsideRoot { .. } | VfsError::InvalidPath { .. }
        ),
        "the segment is refused as a path that leaves the mount: {err:?}"
    );
    // The same spelling through the capability, so the refusal reaches a
    // caller rather than only the helper.
    let mut access = rooted_access(root)?;
    let err = access
        .write(&path("/C:/runvil-escape-probe.txt")?, b"1")
        .expect_err("a drive-prefixed segment must be refused");
    assert!(
        matches!(
            err,
            VfsError::OutsideRoot { .. } | VfsError::InvalidPath { .. }
        ),
        "the write is refused as a path that leaves the mount: {err:?}"
    );
    // The refused write must leave the root empty: a pre-fix attempt would
    // have landed in the drive's current directory, wherever that is.
    let entries: Vec<String> = fs::read_dir(root)
        .map_err(|err| map_io(root.to_str().unwrap_or_default(), &err))?
        .map(|entry| entry.map(|entry| entry.file_name().to_string_lossy().into_owned()))
        .collect::<Result<_, _>>()
        .map_err(|err| map_io(root.to_str().unwrap_or_default(), &err))?;
    assert!(
        entries.is_empty(),
        "the refused write must create nothing under the root, found {entries:?}"
    );
    Ok(())
}

#[cfg(windows)]
#[test]
fn a_segment_that_is_not_one_plain_name_is_refused_by_the_join() -> Result<(), VfsError> {
    // A segment carrying a separator would push more than one component,
    // and a drive prefix replaces the whole path. Both are refused, so the
    // rooted join never answers a path it did not build from plain names.
    // The join is called with the raw segment text, because `path()`
    // canonicalizes dot spellings away before a `VfsPath` exists.
    let temp = TempRoot::new("a_segment_that_is_not_one_plain_name_is_refused_by_the_join");
    let root = temp.path();
    let original = path("/C:/x")?;
    for segment_text in ["C:", "C:x", "C:D:Users"] {
        let err = super::join_virtual(root, segment_text, &original)
            .expect_err("a drive prefix must not be pushed onto a root");
        assert!(
            matches!(
                err,
                VfsError::OutsideRoot { .. } | VfsError::InvalidPath { .. }
            ),
            "{segment_text} is refused as a path that leaves the mount: {err:?}"
        );
    }
    // A plain name still joins, so the refusal is not blanket.
    let plain = path("/plain/name")?;
    let joined = super::join_virtual(root, "/plain/name", &plain).expect("plain names join");
    assert_eq!(joined, root.join("plain").join("name"));
    Ok(())
}
