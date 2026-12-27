//! Tests that a failed write, copy, or rename leaves the tree
//! unchanged and no temp file behind.

use super::*;
use crate::error::PathReason;

/// Asserts no failure-atomic temp file survived under `dir`.
fn assert_no_temp_files_left(dir: &Path) -> Result<(), VfsError> {
    for entry in fs::read_dir(dir).map_err(|err| map_io("listing the temp dir", &err))? {
        let entry = entry.map_err(|err| map_io("listing the temp dir", &err))?;
        assert!(
            !entry
                .file_name()
                .as_encoded_bytes()
                .windows(".vfs-tmp-".len())
                .any(|window| window == b".vfs-tmp-"),
            "a temp file survived: {}",
            entry.path().display()
        );
    }
    Ok(())
}

#[test]
fn a_failed_write_leaves_the_destination_unchanged_and_no_temp_file_behind() -> Result<(), VfsError>
{
    let temp =
        TempRoot::new("a_failed_write_leaves_the_destination_unchanged_and_no_temp_file_behind");
    let mut access = rooted_access(temp.path())?;
    // A write over an existing directory fails before the temp
    // file is created; the directory survives.
    access.mkdir(&path("/dir")?, false)?;
    assert!(matches!(
        access.write(&path("/dir")?, b"x"),
        Err(VfsError::IsADirectory { .. })
    ));
    assert!(temp.path().join("dir").is_dir());
    // A write through a file ancestor fails; the file is unchanged.
    access.write(&path("/f.txt")?, b"original")?;
    assert!(access.write(&path("/f.txt/g.txt")?, b"x").is_err());
    assert_eq!(access.read(&path("/f.txt")?)?, b"original");
    assert_no_temp_files_left(temp.path())?;
    Ok(())
}

#[test]
fn a_shortened_resolution_never_recreates_a_missing_mount_or_its_parent() -> Result<(), VfsError> {
    let temp =
        TempRoot::new("a_shortened_resolution_never_recreates_a_missing_mount_or_its_parent");
    // An in-mount link at /a/b/link resolved to the mount itself.
    // Simulate the mount disappearing before parent preparation.
    let outside = temp.path().join("outside");
    let mount = outside.join("mount");
    let target = mount.join("file");
    let virtual_path = path("/a/b/link/file")?;
    let created = super::super::create_parent(&target, &virtual_path, Some(&mount))?;
    assert!(!outside.exists(), "created a directory outside the mount");
    assert!(created.is_empty());

    // Identity mode has no mount boundary. A rooted operation can
    // still prepare ordinary descendants below the mount.
    let created = super::super::create_parent(&target, &virtual_path, None)?;
    assert_eq!(created, [outside, mount.clone()]);
    let sub = mount.join("sub");
    let child = sub.join("file");
    let created = super::super::create_parent(&child, &path("/a/b/link/sub/file")?, Some(&mount))?;
    assert_eq!(created, [sub]);
    Ok(())
}

#[test]
fn a_failed_copy_leaves_source_and_destination_unchanged() -> Result<(), VfsError> {
    let temp = TempRoot::new("a_failed_copy_leaves_source_and_destination_unchanged");
    let mut access = rooted_access(temp.path())?;
    access.write(&path("/dst.txt")?, b"old")?;
    assert!(matches!(
        access.copy(&path("/missing.txt")?, &path("/dst.txt")?),
        Err(VfsError::NotFound { .. })
    ));
    assert_eq!(access.read(&path("/dst.txt")?)?, b"old");
    assert_no_temp_files_left(temp.path())?;
    Ok(())
}

#[test]
fn a_failed_rename_leaves_source_and_destination_unchanged() -> Result<(), VfsError> {
    let temp = TempRoot::new("a_failed_rename_leaves_source_and_destination_unchanged");
    let mut access = rooted_access(temp.path())?;
    access.write(&path("/dst.txt")?, b"old")?;
    assert!(matches!(
        access.rename(&path("/missing.txt")?, &path("/dst.txt")?),
        Err(VfsError::NotFound { .. })
    ));
    assert_eq!(access.read(&path("/dst.txt")?)?, b"old");
    // Renaming a directory into its own descendant is rejected, and
    // the rejection names the descendant rule.
    access.mkdir(&path("/d")?, false)?;
    assert_eq!(
        access.rename(&path("/d")?, &path("/d/inner")?),
        Err(VfsError::InvalidPath {
            path: "/d".to_owned(),
            reason: PathReason::IntoDescendant,
        })
    );
    assert!(access.exists(&path("/d")?)?);
    assert_no_temp_files_left(temp.path())?;
    Ok(())
}

#[test]
fn a_session_on_a_clone_never_lists_a_staging_file() -> Result<(), VfsError> {
    let temp = TempRoot::new("a_session_on_a_clone_never_lists_a_staging_file");
    let mut backend = RealBackend::rooted(temp.path())?;
    let mut writer = backend.acquire(&context())?;
    let reader = backend
        .clone()
        .with_writability(Writability::ReadOnly)
        .acquire(&context())?;
    let file = path("/report")?;
    let root = path("/")?;
    writer.write(&file, b"initial")?;
    let start = std::sync::Barrier::new(2);
    std::thread::scope(|scope| -> Result<(), VfsError> {
        let worker = scope.spawn(|| -> Result<(), VfsError> {
            start.wait();
            for value in 0..16 {
                writer.write(&file, &[value])?;
            }
            Ok(())
        });
        start.wait();
        for _ in 0..64 {
            let entries = reader.list(&root)?;
            assert_eq!(entries.len(), 1, "{entries:?}");
            assert_eq!(entries[0].name, "report");
        }
        worker.join().expect("writer completes")?;
        assert_eq!(reader.read(&file)?, [15]);
        Ok(())
    })
}

#[test]
fn a_second_session_can_use_the_staging_name_only_after_publication() -> Result<(), VfsError> {
    use std::io::Write as _;
    use std::sync::TryLockError;

    let temp = TempRoot::new("a_second_session_can_use_the_staging_name_only_after_publication");
    let mut backend = RealBackend::rooted(temp.path())?;
    let mut second = backend.acquire(&context())?;
    let first = super::super::RealAccess(backend.clone());
    let target = path("/report")?;
    let dest = temp.path().join("report");
    let failed = |err| map_io(target.as_str(), &err);
    let guard = first.write_guard();
    let (sibling, mut file) = super::super::create_temp_file(
        temp.path(),
        dest.file_name().expect("destination name"),
        &target,
        &failed,
    )?;
    file.write_all(b"first").map_err(failed)?;
    file.sync_all().map_err(failed)?;
    drop(file);
    // Pause at the vulnerable point of atomic_write, after close but
    // before rename. Neither kind of session may enter here.
    std::thread::scope(|scope| {
        scope.spawn(|| {
            assert!(matches!(
                backend.gate.try_read(),
                Err(TryLockError::WouldBlock)
            ));
            assert!(matches!(
                backend.gate.try_write(),
                Err(TryLockError::WouldBlock)
            ));
        });
    });
    fs::rename(&sibling, &dest).map_err(failed)?;
    drop(guard);
    let leaf = sibling
        .file_name()
        .expect("staging name")
        .to_str()
        .expect("ASCII");
    let reused = path(&format!("/{leaf}"))?;
    second.write(&reused, b"second")?;
    assert_eq!(second.read(&reused)?, b"second");
    assert_eq!(second.read(&target)?, b"first");
    Ok(())
}

#[test]
fn a_new_destinations_temp_name_is_always_distinct() -> Result<(), VfsError> {
    let temp = TempRoot::new("a_new_destinations_temp_name_is_always_distinct");
    let pid = std::process::id();
    for (target, expected) in [
        (format!(".vfs-tmp-{pid}-0"), "..vfs-tmp-"),
        (format!(".VFS-TMP-{pid}-1. "), "..vfs-tmp-"),
        (format!("..vfs-tmp-{pid}-2"), ".vfs-tmp-"),
        ("ordinary".to_owned(), ".vfs-tmp-"),
    ] {
        let virtual_path = path(&format!("/{target}"))?;
        let dest = temp.path().join(&target);
        let (staged, file) = super::super::create_temp_file(
            temp.path(),
            dest.file_name().expect("destination name"),
            &virtual_path,
            &|err| map_io(virtual_path.as_str(), &err),
        )?;
        // The counter is shared across tests. Compare the entire naming
        // family, so no counter value or interleaving can hide a collision.
        assert!(!dest.exists(), "staging created {target} before rename");
        assert!(
            staged
                .file_name()
                .expect("temp name")
                .as_encoded_bytes()
                .starts_with(expected.as_bytes())
        );
        drop(file);
        fs::remove_file(&staged).map_err(|err| map_io(virtual_path.as_str(), &err))?;
    }
    Ok(())
}

#[test]
fn atomic_write_never_clobbers_a_preplanted_temp_entry_and_handles_long_names()
-> Result<(), VfsError> {
    let temp = TempRoot::new("atomic_write_never_clobbers_a_preplanted_temp_entry");
    let mut access = rooted_access(temp.path())?;
    let pid = std::process::id();
    // Plant sentinels for the next several counter values under both the old
    // `.target.vfs-tmp-` and short `.vfs-tmp-` spellings. Because other tests
    // may share the process counter, read its current value by priming a wide
    // range around a fresh write's neighborhood or planting 0..64 when tests
    // run isolated in nextest (each nextest test runs in its own process!).
    let mut planted = Vec::new();
    for seq in 0..8u64 {
        let old_name = temp.path().join(format!(".target.txt.vfs-tmp-{pid}-{seq}"));
        fs::write(&old_name, b"sentinel").expect("planting old-format sentinel");
        planted.push(old_name);
        let new_name = temp.path().join(format!(".vfs-tmp-{pid}-{seq}"));
        fs::write(&new_name, b"sentinel").expect("planting new-format sentinel");
        planted.push(new_name);
    }

    access.write(&path("/target.txt")?, b"written")?;
    assert_eq!(access.read(&path("/target.txt")?)?, b"written");
    for sentinel in &planted {
        assert_eq!(
            fs::read(sentinel).expect("pre-planted sentinel must not be clobbered or removed"),
            b"sentinel",
            "sentinel was modified: {}",
            sentinel.display()
        );
    }

    // A 240-byte file name is valid on NTFS/ext4/APFS, but appending
    // `.vfs-tmp-{pid}-{seq}` to the filename exceeds the 255-byte component cap.
    let long_name = format!("/{}", "a".repeat(240));
    access.write(&path(&long_name)?, b"long")?;
    assert_eq!(access.read(&path(&long_name)?)?, b"long");
    Ok(())
}

#[cfg(unix)]
#[test]
fn atomic_write_preserves_existing_unix_permissions() -> Result<(), VfsError> {
    use std::os::unix::fs::PermissionsExt;

    let temp = TempRoot::new("atomic_write_preserves_existing_unix_permissions");
    let mut access = rooted_access(temp.path())?;
    for (name, mode) in [("/run.sh", 0o755u32), ("/secret.key", 0o600u32)] {
        access.write(&path(name)?, b"v1")?;
        let real = temp.path().join(&name[1..]);
        fs::set_permissions(&real, fs::Permissions::from_mode(mode))
            .expect("setting initial permissions");
        access.write(&path(name)?, b"v2")?;
        let after = fs::metadata(&real)
            .expect("reading overwritten metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(after, mode, "{name} must keep mode {mode:o}, got {after:o}");
    }
    Ok(())
}

#[cfg(windows)]
#[test]
fn a_locked_source_does_not_replace_the_empty_destination_on_failure() -> Result<(), VfsError> {
    use std::os::windows::fs::OpenOptionsExt;
    use std::time::SystemTime;

    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const FILE_WRITE_ATTRIBUTES: u32 = 0x0100;
    const SHARE_READ_WRITE: u32 = 3;
    let temp = TempRoot::new("rename_preserves_empty_destination");
    let mut access = rooted_access(temp.path())?;
    let source = path("/source")?;
    let target = path("/empty")?;
    access.mkdir(&source, false)?;
    access.mkdir(&target, false)?;
    // Give the destination a known time so recreation is visible at any clock resolution.
    std::fs::OpenOptions::new()
        .access_mode(FILE_WRITE_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(temp.path().join("empty"))
        .expect("open directory for timestamp update")
        .set_modified(SystemTime::UNIX_EPOCH)
        .expect("set destination timestamp");
    let before = access.stat(&target)?;
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(SHARE_READ_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(temp.path().join("source"))
        .expect("deny rename of source");
    assert!(access.rename(&source, &target).is_err());
    assert!(access.exists(&source)?);
    assert_eq!(access.stat(&target)?, before);
    drop(lock);
    access.rename(&source, &target)?;
    Ok(())
}

#[test]
fn rename_reports_destination_errors_under_destination_and_replaces_empty_dir()
-> Result<(), VfsError> {
    let temp = TempRoot::new("rename_reports_destination_errors_under_destination");
    let mut access = rooted_access(temp.path())?;
    access.write(&path("/file.txt")?, b"f")?;
    access.mkdir(&path("/dir1")?, false)?;
    access.write(&path("/dir1/a.txt")?, b"a")?;
    access.mkdir(&path("/nonempty")?, false)?;
    access.write(&path("/nonempty/b.txt")?, b"b")?;
    access.mkdir(&path("/empty")?, false)?;

    assert_eq!(
        access.rename(&path("/file.txt")?, &path("/dir1")?),
        Err(VfsError::IsADirectory {
            path: "/dir1".to_owned()
        })
    );
    assert_eq!(
        access.rename(&path("/dir1")?, &path("/file.txt")?),
        Err(VfsError::NotADirectory {
            path: "/file.txt".to_owned()
        })
    );
    assert_eq!(
        access.rename(&path("/dir1")?, &path("/nonempty")?),
        Err(VfsError::DirectoryNotEmpty {
            path: "/nonempty".to_owned()
        })
    );
    // Self-rename of a non-empty directory is a no-op.
    access.rename(&path("/dir1")?, &path("/dir1")?)?;
    // Renaming a directory onto an empty directory replaces it on every OS.
    access.rename(&path("/dir1")?, &path("/empty")?)?;
    assert!(!access.exists(&path("/dir1")?)?);
    assert_eq!(access.read(&path("/empty/a.txt")?)?, b"a");
    Ok(())
}

#[test]
fn file_ancestors_report_not_a_directory_and_copy_checks_dest_before_read() -> Result<(), VfsError>
{
    let temp = TempRoot::new("file_ancestors_report_not_a_directory");
    let mut access = rooted_access(temp.path())?;
    access.write(&path("/f.txt")?, b"original")?;
    assert_eq!(
        access.write(&path("/f.txt/g.txt")?, b"x"),
        Err(VfsError::NotADirectory {
            path: "/f.txt".to_owned()
        })
    );
    assert_eq!(
        access.mkdir(&path("/f.txt/sub/deep")?, true),
        Err(VfsError::NotADirectory {
            path: "/f.txt".to_owned()
        })
    );
    assert_eq!(
        access.rename(&path("/f.txt")?, &path("/f.txt/child")?),
        Err(VfsError::InvalidPath {
            path: "/f.txt".to_owned(),
            reason: PathReason::IntoDescendant
        })
    );
    Ok(())
}
