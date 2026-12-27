use super::MemoryBackend;
use crate::error::{PathReason, VfsError};
use crate::stat::FileType;
use crate::test_support::{assert_backend_crud_parity, context, path, test_origin};
use crate::traits::{ExecId, Vfs, VfsAccess};

/// Returns a session on a backend pre-populated through the write
/// path, so seeding exercises the same code the tests do.
fn seeded_session(files: &[(&str, &str)]) -> Result<Box<dyn VfsAccess>, VfsError> {
    let mut backend = MemoryBackend::new();
    let mut access = backend.acquire(&context())?;
    for (name, text) in files {
        access.write(&path(name)?, text.as_bytes())?;
    }
    Ok(access)
}

#[test]
fn memory_backend_satisfies_shared_crud_and_glob_parity() -> Result<(), VfsError> {
    assert_backend_crud_parity(|_| seeded_session(&[]))
}

#[test]
fn read_returns_the_exact_bytes_stored() -> Result<(), VfsError> {
    let mut backend = MemoryBackend::new();
    let mut access = backend.acquire(&context())?;
    let bytes = [0x00_u8, 0xff, 0x00, 0x7f];
    access.write(&path("/bin.dat")?, &bytes)?;
    assert_eq!(access.read(&path("/bin.dat")?)?, bytes);
    Ok(())
}

#[test]
fn read_range_copies_the_requested_slice_and_preserves_read_errors() -> Result<(), VfsError> {
    let access = seeded_session(&[("/range-only", "abcdef"), ("/dir/file", "x")])?;
    let file = path("/range-only")?;
    assert_eq!(access.read_range(&file, 1, 3)?, b"bcd");
    assert_eq!(access.read_range(&file, 5, usize::MAX as u64)?, b"f");
    assert!(access.read_range(&file, 2, 0)?.is_empty());
    assert!(access.read_range(&file, 6, 1)?.is_empty());
    assert!(access.read_range(&file, 7, 1)?.is_empty());
    assert!(matches!(
        access.read_range(&path("/dir")?, 0, 1),
        Err(VfsError::IsADirectory { .. })
    ));
    assert!(matches!(
        access.read_range(&path("/missing")?, 0, 1),
        Err(VfsError::NotFound { .. })
    ));
    Ok(())
}

#[test]
fn read_of_an_absent_path_or_directory_is_an_error() -> Result<(), VfsError> {
    let access = seeded_session(&[("/dir/f.txt", "x")])?;
    assert!(matches!(
        access.read(&path("/missing.txt")?),
        Err(VfsError::NotFound { .. })
    ));
    assert!(matches!(
        access.read(&path("/dir")?),
        Err(VfsError::IsADirectory { .. })
    ));
    Ok(())
}

#[test]
fn write_at_a_directory_path_is_rejected_without_touching_the_tree() -> Result<(), VfsError> {
    let mut access = seeded_session(&[("/dir/f.txt", "x")])?;
    assert!(matches!(
        access.write(&path("/dir")?, b"y"),
        Err(VfsError::IsADirectory { .. })
    ));
    assert_eq!(access.read(&path("/dir/f.txt")?)?, b"x");
    Ok(())
}

#[test]
fn remove_handles_absent_paths_files_and_empty_directories() -> Result<(), VfsError> {
    let mut access = seeded_session(&[("/f.txt", "x")])?;
    assert!(matches!(
        access.remove(&path("/gone.txt")?, false),
        Err(VfsError::NotFound { .. })
    ));
    access.remove(&path("/f.txt")?, false)?;
    assert!(!access.exists(&path("/f.txt")?)?);
    access.mkdir(&path("/empty")?, false)?;
    access.remove(&path("/empty")?, false)?;
    assert!(!access.exists(&path("/empty")?)?);
    Ok(())
}

#[test]
fn exists_distinguishes_files_directories_and_absence() -> Result<(), VfsError> {
    let access = seeded_session(&[("/dir/f.txt", "x")])?;
    assert!(access.exists(&path("/dir/f.txt")?)?);
    assert!(access.exists(&path("/dir")?)?);
    assert!(access.exists(&path("/")?)?);
    assert!(!access.exists(&path("/dir/missing.txt")?)?);
    Ok(())
}

#[test]
fn glob_matches_star_within_a_segment_and_double_star_across() -> Result<(), VfsError> {
    let access = seeded_session(&[
        ("/src/a.rs", ""),
        ("/src/b.rs", ""),
        ("/src/deep/c.rs", ""),
        ("/notes/today.md", ""),
    ])?;
    assert_eq!(
        access.glob("/src/*.rs")?,
        vec!["/src/a.rs".to_owned(), "/src/b.rs".to_owned()]
    );
    assert_eq!(
        access.glob("/src/**/*.rs")?,
        vec![
            "/src/a.rs".to_owned(),
            "/src/b.rs".to_owned(),
            "/src/deep/c.rs".to_owned(),
        ]
    );
    assert_eq!(access.glob("/**/*.md")?, vec!["/notes/today.md".to_owned()]);
    Ok(())
}

#[test]
fn glob_results_are_sorted_and_include_directories() -> Result<(), VfsError> {
    let access = seeded_session(&[("/d/b.txt", ""), ("/d/a.txt", ""), ("/d/sub/c.txt", "")])?;
    assert_eq!(
        access.glob("/d/*")?,
        vec![
            "/d/a.txt".to_owned(),
            "/d/b.txt".to_owned(),
            "/d/sub".to_owned(),
        ]
    );
    Ok(())
}

#[test]
fn no_glob_pattern_matches_the_root() -> Result<(), VfsError> {
    // The root holds every stored path and is not one itself, though
    // `/*` and `/**` match its spelling.
    let empty = seeded_session(&[])?;
    for pattern in ["/", "/*", "/**", "/**/*"] {
        assert_eq!(empty.glob(pattern)?, Vec::<String>::new(), "{pattern}");
    }
    let access = seeded_session(&[("/d/a.txt", "")])?;
    assert_eq!(access.glob("/*")?, vec!["/d".to_owned()]);
    assert_eq!(
        access.glob("/**")?,
        vec!["/d".to_owned(), "/d/a.txt".to_owned()]
    );
    Ok(())
}

#[test]
fn glob_rejects_invalid_patterns() -> Result<(), VfsError> {
    let access = seeded_session(&[("/f.txt", "x")])?;
    assert_eq!(
        access.glob("/a/***/b"),
        Err(VfsError::InvalidPath {
            path: "/a/***/b".to_owned(),
            reason: PathReason::Wildcard,
        })
    );
    assert_eq!(
        access.glob("/a\\b"),
        Err(VfsError::InvalidPath {
            path: "/a\\b".to_owned(),
            reason: PathReason::Backslash,
        })
    );
    Ok(())
}

#[test]
fn list_returns_sorted_entries_with_stats() -> Result<(), VfsError> {
    let access = seeded_session(&[("/d/b.txt", "bb"), ("/d/a.txt", "a"), ("/d/sub/c.txt", "c")])?;
    let entries = access.list(&path("/d")?)?;
    let names: Vec<&str> = entries.iter().map(|entry| entry.name.as_str()).collect();
    assert_eq!(names, vec!["a.txt", "b.txt", "sub"]);
    assert_eq!(entries[0].stat.file_type, FileType::File);
    assert_eq!(entries[0].stat.size, 1);
    assert_eq!(entries[2].stat.file_type, FileType::Directory);
    assert!(entries.iter().all(|entry| entry.description.is_none()));
    Ok(())
}

#[test]
fn list_of_a_file_or_an_absent_path_is_an_error() -> Result<(), VfsError> {
    let access = seeded_session(&[("/f.txt", "x")])?;
    assert!(matches!(
        access.list(&path("/f.txt")?),
        Err(VfsError::NotADirectory { .. })
    ));
    assert!(matches!(
        access.list(&path("/missing")?),
        Err(VfsError::NotFound { .. })
    ));
    Ok(())
}

#[test]
fn stat_reports_kinds_and_sizes_without_fabricated_times() -> Result<(), VfsError> {
    let access = seeded_session(&[("/dir/f.txt", "hello")])?;
    let file = access.stat(&path("/dir/f.txt")?)?;
    assert_eq!(file.file_type, FileType::File);
    assert_eq!(file.size, 5);
    assert!(file.mode.is_none() && file.modified.is_none() && file.created.is_none());
    let dir = access.stat(&path("/dir")?)?;
    assert_eq!(dir.file_type, FileType::Directory);
    assert!(matches!(
        access.stat(&path("/missing")?),
        Err(VfsError::NotFound { .. })
    ));
    Ok(())
}

#[test]
fn mkdir_requires_an_existing_directory_parent_unless_recursive() -> Result<(), VfsError> {
    let mut access = seeded_session(&[("/f.txt", "x")])?;
    assert_eq!(
        access.mkdir(&path("/a/b")?, false),
        Err(VfsError::NotFound {
            path: "/a/b".to_owned(),
        })
    );
    access.mkdir(&path("/a/b")?, true)?;
    assert!(access.exists(&path("/a")?)?);
    assert!(access.exists(&path("/a/b")?)?);
    assert!(matches!(
        access.mkdir(&path("/f.txt/g")?, true),
        Err(VfsError::NotADirectory { .. })
    ));
    Ok(())
}

#[test]
fn rename_moves_files_and_subtrees_and_rejects_invalid_moves_atomically() -> Result<(), VfsError> {
    let mut access = seeded_session(&[
        ("/from.txt", "data"),
        ("/d/a.txt", "a"),
        ("/d/sub/b.txt", "b"),
        ("/dst.txt", "old"),
    ])?;
    access.rename(&path("/from.txt")?, &path("/sub/to.txt")?)?;
    assert!(!access.exists(&path("/from.txt")?)?);
    assert_eq!(access.read(&path("/sub/to.txt")?)?, b"data");

    assert_eq!(
        access.rename(&path("/d")?, &path("/d/inner")?),
        Err(VfsError::InvalidPath {
            path: "/d".to_owned(),
            reason: PathReason::IntoDescendant,
        })
    );
    assert_eq!(
        access.rename(&path("/d")?, &path("/")?),
        Err(VfsError::RootProtected {
            path: "/".to_owned(),
        })
    );
    assert!(matches!(
        access.rename(&path("/missing.txt")?, &path("/dst.txt")?),
        Err(VfsError::NotFound { .. })
    ));
    assert_eq!(access.read(&path("/dst.txt")?)?, b"old");

    access.rename(&path("/d")?, &path("/moved")?)?;
    assert!(!access.exists(&path("/d")?)?);
    assert_eq!(access.read(&path("/moved/a.txt")?)?, b"a");
    assert_eq!(access.read(&path("/moved/sub/b.txt")?)?, b"b");
    Ok(())
}

#[test]
fn copy_rejects_directories_and_a_failed_copy_changes_nothing() -> Result<(), VfsError> {
    let mut access = seeded_session(&[("/d/f.txt", "x"), ("/dst.txt", "old")])?;
    assert!(matches!(
        access.copy(&path("/d")?, &path("/dst.txt")?),
        Err(VfsError::IsADirectory { .. })
    ));
    assert_eq!(access.read(&path("/dst.txt")?)?, b"old");
    assert!(matches!(
        access.copy(&path("/missing.txt")?, &path("/dst.txt")?),
        Err(VfsError::NotFound { .. })
    ));
    assert_eq!(access.read(&path("/dst.txt")?)?, b"old");
    Ok(())
}

#[test]
fn copy_checks_the_source_then_the_destination_without_changing_either() -> Result<(), VfsError> {
    let mut access = seeded_session(&[("/src", "payload"), ("/dir/file", "old")])?;
    let source = path("/src")?;
    let directory = path("/dir")?;
    assert!(matches!(
        access.copy(&path("/missing")?, &directory),
        Err(VfsError::NotFound { path }) if path == "/missing"
    ));
    assert!(matches!(
        access.copy(&source, &directory),
        Err(VfsError::IsADirectory { path }) if path == "/dir"
    ));
    assert!(matches!(
        access.copy(&source, &path("/dir/file/child")?),
        Err(VfsError::NotADirectory { path }) if path == "/dir/file"
    ));
    access.copy(&source, &source)?;
    assert_eq!(access.read(&source)?, b"payload");
    assert_eq!(access.read(&path("/dir/file")?)?, b"old");
    Ok(())
}

#[test]
fn acquire_and_release_accept_attribution_as_a_no_op() -> Result<(), VfsError> {
    let mut backend = MemoryBackend::new();
    let mut first = backend.acquire(&context())?;
    first.write(&path("/f.txt")?, b"shared")?;
    // A second identity's session sees the same map.
    let second = backend.acquire(&context())?;
    assert_eq!(second.read(&path("/f.txt")?)?, b"shared");
    drop(first);
    drop(second);
    backend.release(ExecId::vend())?;
    Ok(())
}

#[test]
fn the_default_is_a_meaningful_empty_backend() -> Result<(), VfsError> {
    let mut backend = MemoryBackend::default();
    let access = backend.acquire(&context())?;
    assert!(access.exists(&path("/")?)?);
    assert!(!access.exists(&path("/anything")?)?);
    assert!(access.list(&path("/")?)?.is_empty());
    Ok(())
}

#[test]
fn concurrent_appends_through_clones_publish_whole_chunks() -> Result<(), VfsError> {
    let backend = MemoryBackend::new();
    let first = crate::VfsRef::new(backend.clone()).acquire(test_origin())?;
    let second = crate::VfsRef::new(backend).acquire(test_origin())?;
    let file = "/new/log";
    std::thread::scope(|scope| -> Result<(), VfsError> {
        let writer = scope.spawn(|| first.append(file, b"alpha"));
        second.append(file, b"beta")?;
        let snapshot = second.read(file)?;
        writer.join().expect("append completes")?;
        let final_bytes = second.read(file)?;
        assert!(final_bytes == b"alphabeta" || final_bytes == b"betaalpha");
        assert!(snapshot == final_bytes || (snapshot == b"beta" && final_bytes == b"betaalpha"));
        Ok(())
    })
}

#[test]
fn concurrent_str_replace_on_distinct_anchors_loses_no_edits() -> Result<(), VfsError> {
    let mut backend = MemoryBackend::new();
    let mut seed = backend.acquire(&context())?;
    let initial = "slot0=0\nslot1=0\nslot2=0\nslot3=0\n";
    seed.write(&path("/shared.txt")?, initial.as_bytes())?;
    let sessions: Vec<_> = (0..4)
        .map(|_| backend.acquire(&context()))
        .collect::<Result<_, _>>()?;
    let target = path("/shared.txt")?;
    std::thread::scope(|scope| {
        for (slot, mut session) in sessions.into_iter().enumerate() {
            let target = target.clone();
            scope.spawn(move || {
                for step in 0..200u32 {
                    let old = format!("slot{slot}={step}\n");
                    let new = format!("slot{slot}={}\n", step + 1);
                    session
                        .str_replace(&target, &old, &new)
                        .expect("atomic str_replace never loses a distinct-anchor edit");
                }
            });
        }
    });
    let expected = "slot0=200\nslot1=200\nslot2=200\nslot3=200\n";
    assert_eq!(seed.read(&target)?, expected.as_bytes());
    Ok(())
}
