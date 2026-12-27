use std::sync::{Arc, Mutex};

use super::{Mounts, Router, RoutingAccess};
use crate::error::VfsError;
use crate::handle::VfsRef;
use crate::memory::MemoryBackend;
use crate::stat::FileType;
use crate::test_support::{Call, TestFs, access, context, handle, path};
use crate::traits::{Op, Vfs};

#[test]
fn mounted_errors_name_the_failing_virtual_path() -> Result<(), VfsError> {
    let inner = VfsRef::builder()
        .mount("/sub", MemoryBackend::new())
        .build();
    let vfs = VfsRef::builder()
        .mount("/", MemoryBackend::new())
        .mount("/m", inner)
        .build();
    let access = access(&vfs)?;
    access.write("/missing", b"exists here")?;
    let missing = || VfsError::NotFound {
        path: "/m/sub/missing".into(),
    };
    assert_eq!(access.read("/m/sub/./missing"), Err(missing()));
    assert_eq!(access.read("/missing")?, b"exists here");
    assert_eq!(access.copy("/m/sub/missing", "/m/sub/x"), Err(missing()));
    assert_eq!(access.rename("/m/sub/missing", "/m/sub/x"), Err(missing()));
    assert_eq!(
        access.read("/m/sub"),
        Err(VfsError::IsADirectory {
            path: "/m/sub".into()
        })
    );
    Ok(())
}

#[test]
fn the_longest_prefix_mount_wins_and_acquires_lazily() -> Result<(), VfsError> {
    let outer = TestFs::default();
    let inner = TestFs::default();
    let untouched = TestFs::default();
    let vfs = VfsRef::builder()
        .mount("/a", outer.clone())
        .mount("/a/b", inner.clone())
        .mount("/elsewhere", untouched.clone())
        .build();
    let access = access(&vfs)?;
    access.write("/a/b/f.txt", b"inner")?;
    access.write("/a/f.txt", b"outer")?;
    // Each backend keyed the file by its mount-relative path.
    assert!(inner.files().contains_key("/f.txt"));
    assert!(outer.files().contains_key("/f.txt"));
    assert_eq!(access.read("/a/b/f.txt")?, b"inner");
    assert_eq!(access.read("/a/f.txt")?, b"outer");
    // Lazy per-mount acquire: the untouched mount never opened one.
    let acquires = |fs: &TestFs| {
        fs.calls()
            .iter()
            .filter(|call| matches!(call, Call::Acquire(_)))
            .count()
    };
    assert_eq!(acquires(&inner), 1);
    assert_eq!(acquires(&outer), 1);
    assert_eq!(acquires(&untouched), 0);
    Ok(())
}

#[test]
fn an_acquire_refusal_retries_but_a_read_error_keeps_the_session() -> Result<(), VfsError> {
    use std::sync::atomic::{AtomicBool, Ordering};

    let first = AtomicBool::new(true);
    let backend = TestFs::default().on_acquire(move |_| {
        if first.swap(false, Ordering::Relaxed) {
            return Err(VfsError::Backend {
                message: "retry".to_owned(),
            });
        }
        Ok(())
    });
    let vfs = VfsRef::builder().mount("/m", backend.clone()).build();
    let session = access(&vfs)?;
    assert!(matches!(
        session.read("/m/missing"),
        Err(VfsError::Backend { .. })
    ));
    assert!(matches!(
        session.read("/m/missing"),
        Err(VfsError::NotFound { .. })
    ));
    session.write("/m/file", b"ok")?;
    session.close()?;
    assert!(matches!(
        backend.calls().as_slice(),
        [
            Call::Acquire(first),
            Call::Acquire(retry),
            Call::Op(Op::Read, missing),
            Call::Op(Op::Write, file),
            Call::Release(released)
        ] if first == retry && retry == released && missing == "/missing" && file == "/file"
    ));
    Ok(())
}

#[test]
fn a_longer_mount_shadows_the_same_prefix_of_a_shorter_one() -> Result<(), VfsError> {
    let base = TestFs::seeded(&[("/f.txt", "base-f"), ("/mnt/f.txt", "base-mnt")]);
    let shadow = TestFs::seeded(&[("/f.txt", "shadow-mnt")]);
    let vfs = VfsRef::builder()
        .mount("/", base.clone())
        .mount("/mnt", shadow.clone())
        .build();
    let access = access(&vfs)?;
    // The shadow mount owns everything under /mnt.
    assert_eq!(access.read("/mnt/f.txt")?, b"shadow-mnt");
    // The base still owns the rest of the namespace.
    assert_eq!(access.read("/f.txt")?, b"base-f");
    // The base's own /mnt/f.txt is unreachable through the handle.
    assert_eq!(
        base.files().get("/mnt/f.txt").map(Vec::as_slice),
        Some(b"base-mnt".as_slice())
    );
    Ok(())
}

#[test]
fn a_mounted_handle_applies_its_own_claims_under_the_callers_identity() -> Result<(), VfsError> {
    // Nesting: a base handle mounted under a child router.
    let base_storage = TestFs::default();
    let base = handle(base_storage.clone());
    let local = TestFs::default();
    let child = VfsRef::builder()
        .mount("/base", base.clone())
        .mount("/local", local.clone())
        .build();
    let writer = access(&child)?;
    writer.write("/base/f.txt", b"nested")?;
    // The child router stripped its mount prefix: the base backend
    // keyed the file at its own root.
    assert!(base_storage.files().contains_key("/f.txt"));
    // A second child identity conflicts on the same path: the claim
    // registered through the mounted handle is visible.
    let reader = access(&child)?;
    match reader.read("/base/f.txt") {
        Err(VfsError::Conflict { .. }) => {}
        other => panic!("expected a conflict, got {other:?}"),
    }
    // The local mount routes to its own backend.
    writer.write("/local/g.txt", b"local")?;
    assert!(local.files().contains_key("/g.txt"));
    Ok(())
}

#[test]
fn writes_to_a_read_only_mount_are_denied_without_partial_application() -> Result<(), VfsError> {
    let ro = TestFs::seeded(&[("/a.txt", "keep")]).with_read_only();
    let rw = TestFs::default();
    let vfs = VfsRef::builder()
        .mount("/", rw.clone())
        .mount("/ro", ro.clone())
        .build();
    let access = access(&vfs)?;
    // Reads are not gated.
    assert_eq!(access.read("/ro/a.txt")?, b"keep");
    // A write is refused as read-only, naming the path.
    assert_eq!(
        access.write("/ro/new.txt", b"x"),
        Err(VfsError::ReadOnly {
            path: "/ro/new.txt".to_owned(),
        })
    );
    assert!(!ro.files().contains_key("/new.txt"));
    // A rename wholly inside the mount is denied before the source
    // is touched.
    assert_eq!(
        access.rename("/ro/a.txt", "/ro/b.txt"),
        Err(VfsError::ReadOnly {
            path: "/ro/a.txt".to_owned(),
        })
    );
    assert_eq!(access.read("/ro/a.txt")?, b"keep");
    assert!(!ro.files().contains_key("/b.txt"));
    // A copy whose destination is read-only is denied; the source
    // is untouched.
    access.write("/x.txt", b"data")?;
    assert_eq!(
        access.copy("/x.txt", "/ro/x.txt"),
        Err(VfsError::ReadOnly {
            path: "/ro/x.txt".to_owned(),
        })
    );
    assert!(!ro.files().contains_key("/x.txt"));
    assert_eq!(access.read("/x.txt")?, b"data");
    Ok(())
}

#[test]
fn a_two_path_operation_across_mounts_is_refused_without_touching_either() -> Result<(), VfsError> {
    let left = TestFs::seeded(&[("/a.txt", "left")]);
    let right = TestFs::default();
    let vfs = VfsRef::builder()
        .mount("/left", left.clone())
        .mount("/right", right.clone())
        .build();
    let access = access(&vfs)?;
    for (op, result) in [
        ("rename", access.rename("/left/a.txt", "/right/a.txt")),
        ("copy", access.copy("/left/a.txt", "/right/a.txt")),
    ] {
        match result {
            Err(VfsError::CrossMount { path, detail }) => {
                assert_eq!(path, "/left/a.txt", "{op}");
                assert!(detail.starts_with(op), "{op}: {detail}");
            }
            other => panic!("expected a cross-mount refusal from {op}, got {other:?}"),
        }
    }
    assert_eq!(left.files().len(), 1);
    assert!(right.files().is_empty());
    Ok(())
}

#[test]
fn closing_an_access_reports_a_mount_release_failure_that_dropping_swallows() -> Result<(), VfsError>
{
    let refusal = || VfsError::Backend {
        message: "the release fails".to_owned(),
    };
    let mount = TestFs::default().on_release(move |_| Err(refusal()));
    let vfs = VfsRef::builder().mount("/m", mount.clone()).build();
    let closed = access(&vfs)?;
    let id = closed.id();
    closed.write("/m/f.txt", b"x")?;
    assert_eq!(closed.close(), Err(refusal()));
    assert!(
        mount.calls().contains(&Call::Release(id)),
        "the mount was released"
    );
    // An access that never touched the mount has nothing to release.
    access(&vfs)?.close()?;
    // Dropping one that did releases once and swallows the failure.
    let dropped = access(&vfs)?;
    let id = dropped.id();
    dropped.write("/m/g.txt", b"x")?;
    drop(dropped);
    let releases = mount
        .calls()
        .iter()
        .filter(|call| **call == Call::Release(id))
        .count();
    assert_eq!(releases, 1);
    Ok(())
}

/// The failure every release of a [`failing_release`] mount reports.
fn release_refusal() -> VfsError {
    VfsError::Backend {
        message: "the release fails".to_owned(),
    }
}

/// A mount whose every release fails with [`release_refusal`].
fn failing_release() -> TestFs {
    TestFs::default().on_release(|_| Err(release_refusal()))
}

#[test]
fn closing_an_access_reports_a_release_failure_inside_a_mounted_handle() -> Result<(), VfsError> {
    // The failing mount sits inside a handle that is itself mounted, so
    // its failure reaches the outer close only through the mounted
    // handle's session.
    let inner = VfsRef::builder().mount("/", failing_release()).build();
    let vfs = VfsRef::builder().mount("/m", inner).build();
    let closed = access(&vfs)?;
    closed.write("/m/f.txt", b"x")?;
    assert_eq!(closed.close(), Err(release_refusal()));
    Ok(())
}

#[test]
fn traversal_that_escapes_the_namespace_root_is_rejected() -> Result<(), VfsError> {
    let vfs = VfsRef::builder().mount("/mnt", TestFs::default()).build();
    let access = access(&vfs)?;
    assert!(matches!(
        access.read("/mnt/../../etc/passwd"),
        Err(VfsError::InvalidPath { .. })
    ));
    assert!(matches!(
        access.glob("/mnt/../../*"),
        Err(VfsError::InvalidPath { .. })
    ));
    Ok(())
}

#[test]
fn a_path_that_climbs_out_of_its_mount_is_not_served_by_that_mount() -> Result<(), VfsError> {
    // No root mount: the only storage lives at /mnt.
    let storage = TestFs::seeded(&[("/f.txt", "inside")]);
    let vfs = VfsRef::builder().mount("/mnt", storage.clone()).build();
    let access = access(&vfs)?;
    // Dot segments within the mount resolve within the mount: the
    // backend sees the clean mount-relative path.
    assert_eq!(access.read("/mnt/sub/../f.txt")?, b"inside");
    assert!(
        storage
            .calls()
            .contains(&Call::Op(Op::Read, "/f.txt".to_owned()))
    );
    // A path that climbs out of the mount re-roots absolutely: it
    // canonicalizes to /secret.txt, no mount serves it, and the
    // mount's backend never sees the traversal spelling. The error's
    // path field names that unrouted path, not a routing sentence.
    match access.read("/mnt/../secret.txt") {
        Err(VfsError::NotFound { path }) => {
            assert_eq!(path, "/secret.txt");
        }
        other => panic!("expected no serving mount, got {other:?}"),
    }
    assert!(
        storage
            .calls()
            .iter()
            .all(|call| !matches!(call, Call::Op(_, path) if path.contains(".."))),
        "the backend never sees a traversal: {:?}",
        storage.calls()
    );
    Ok(())
}

fn routing_access(prefix: &str) -> Result<RoutingAccess, VfsError> {
    let mut mounts = Mounts::new();
    mounts.insert(
        path(prefix)?.to_buf(),
        Arc::new(Mutex::new(Box::new(MemoryBackend::new()))),
    );
    Ok(RoutingAccess {
        cx: context(),
        mounts: Arc::new(mounts),
        acquired: std::cell::RefCell::default(),
    })
}

#[test]
fn a_root_mount_borrows_the_callers_canonical_paths() -> Result<(), VfsError> {
    let router = routing_access("/")?;
    let from = path("/目录/./file")?;
    let to = path("/renamed")?;
    router.read_mount(&from, |_, p| {
        assert!(std::ptr::eq(p, &raw const from));
        Ok(())
    })?;
    router.write_mount(&to, |_, p| {
        assert!(std::ptr::eq(p, &raw const to));
        Ok(())
    })?;
    router.two_path_mount(&from, &to, "rename", true, |_, a, b| {
        assert!(std::ptr::eq(a, &raw const from));
        assert!(std::ptr::eq(b, &raw const to));
        Ok(())
    })
}

#[test]
fn a_nested_mount_preserves_canonical_suffixes() -> Result<(), VfsError> {
    let router = routing_access("/目录")?;
    for (input, suffix) in [
        ("/目录", "/"),
        ("/目录/C:/文書", "/C:/文書"),
        ("/目录/tmp/../..hidden//file", "/..hidden/file"),
    ] {
        router.read_mount(&path(input)?, |_, backend| {
            assert_eq!(backend, &path(suffix)?);
            Ok(())
        })?;
    }
    Ok(())
}

#[test]
fn a_root_glob_returns_the_backends_path_buffers() -> Result<(), VfsError> {
    let router = routing_access("/")?;
    let paths = vec!["/a".to_owned(), "/目录/file".to_owned()];
    let buffers = [paths[0].as_ptr(), paths[1].as_ptr()];
    let matches = router.glob_through("/**", |_, _| Ok(paths))?;
    assert_eq!(matches, ["/a", "/目录/file"]);
    assert_eq!([matches[0].as_ptr(), matches[1].as_ptr()], buffers);
    Ok(())
}

#[test]
fn glob_routes_to_the_serving_mount_and_restores_the_prefix() -> Result<(), VfsError> {
    let inner = TestFs::seeded(&[("/x.txt", "x")]);
    let vfs = VfsRef::builder()
        .mount("/a", TestFs::default())
        .mount("/a/b", inner.clone())
        .build();
    let access = access(&vfs)?;
    let matches = access.glob("/a/b/*.txt")?;
    assert_eq!(matches, vec!["/a/b/x.txt".to_owned()]);
    Ok(())
}

#[test]
fn a_directory_only_glob_keeps_its_flag_across_a_mounted_handle() -> Result<(), VfsError> {
    // The overlay's base is a mounted handle: the dirs-only flag must
    // survive the mount forward, or the base's capability re-splits
    // the already-stripped pattern as files-only and the directories
    // vanish from the result.
    let base = VfsRef::builder().mount("/x", MemoryBackend::new()).build();
    let overlay = base.overlay("/overlay", TestFs::default());
    let access = access(&overlay)?;
    access.write("/x/d/a.txt", b"x")?;
    access.write("/x/d/sub/b.txt", b"x")?;
    assert_eq!(access.glob("x/d/*/")?, vec!["x/d/sub".to_owned()]);
    assert_eq!(access.glob("x/d/*")?, vec!["x/d/a.txt".to_owned()]);
    Ok(())
}

#[test]
fn removing_an_absent_path_through_a_mounted_handle_reports_not_found() -> Result<(), VfsError> {
    let base = handle(TestFs::default());
    let outer = VfsRef::builder().mount("/base", base.clone()).build();
    let files = access(&outer)?;
    files.write("/base/file", b"x")?;
    assert!(files.remove("/base/file", false)?);
    assert!(!files.remove("/base/file", false)?);

    // The backend contract stays strict even through a mounted handle.
    let mut mounts = Mounts::new();
    mounts.insert(
        path("/base")?.to_buf(),
        Arc::new(Mutex::new(Box::new(base.clone()))),
    );
    let mut router = Router::new(mounts);
    let mut session = router.acquire(&context())?;
    assert!(matches!(
        session.remove(&path("/base/missing.txt")?, false),
        Err(VfsError::NotFound { .. })
    ));
    Ok(())
}

#[test]
fn one_handle_serves_several_mounts_and_an_overlay_simultaneously() -> Result<(), VfsError> {
    let store = TestFs::default();
    let scratch = TestFs::default();
    let extra = TestFs::default();
    let base = VfsRef::builder()
        .mount("/store", store.clone())
        .mount("/scratch", scratch.clone())
        .checking_claims()
        .build();
    let overlay = base.overlay("/overlay", extra.clone());

    let writer = access(&overlay)?;
    writer.write("/store/doc.md", b"store")?;
    writer.write("/scratch/tmp.txt", b"scratch")?;
    writer.write("/overlay/x.txt", b"overlay")?;
    // Dropping releases the writer's claims into the shared table.
    drop(writer);

    // The base handle serves its own mounts from the same storage.
    let reader = access(&base)?;
    assert_eq!(reader.read("/store/doc.md")?, b"store");
    assert_eq!(reader.read("/scratch/tmp.txt")?, b"scratch");
    // The overlay mount exists only in the overlay's view.
    assert!(matches!(
        reader.read("/overlay/x.txt"),
        Err(VfsError::NotFound { .. })
    ));
    Ok(())
}

#[test]
fn nested_mount_ancestors_exist_without_a_root_mount() -> Result<(), VfsError> {
    let vfs = VfsRef::builder()
        .mount("/a/b", MemoryBackend::new())
        .build();
    let files = access(&vfs)?;
    for (dir, child) in [("/", "a"), ("/a", "b")] {
        assert_eq!(files.stat(dir)?.file_type, FileType::Directory);
        assert_eq!(files.list(dir)?[0].name, child);
        assert!(files.exists(dir)?);
    }
    assert!(matches!(
        files.exists("/other"),
        Err(VfsError::NotFound { .. })
    ));
    Ok(())
}

#[test]
fn shared_mount_ancestors_list_each_missing_segment_once() -> Result<(), VfsError> {
    let base = TestFs::seeded(&[("/a/b/file", "old"), ("/a/z", "keep")]);
    let vfs = VfsRef::builder()
        .mount("/", base)
        .mount("/a/b/one", MemoryBackend::new())
        .mount("/a/b/two", MemoryBackend::new())
        .mount("/a/c/one", MemoryBackend::new())
        .mount("/a/c/two", MemoryBackend::new())
        .mount("/ab/unrelated", MemoryBackend::new())
        .build();
    let files = access(&vfs)?;
    assert!(files.exists("/a/c")?);
    assert_eq!(files.stat("/a/c")?.file_type, FileType::Directory);
    let entries = files.list("/a")?;
    let names: Vec<_> = entries.iter().map(|entry| entry.name.as_str()).collect();
    assert_eq!(names, ["b", "c", "z"]);
    assert_eq!(entries[1].stat.file_type, FileType::Directory);
    assert_eq!(files.list("/a/c")?.len(), 2);
    assert!(matches!(
        files.list("/a/absent"),
        Err(VfsError::NotFound { .. })
    ));
    Ok(())
}

#[test]
fn a_directory_a_mount_sits_under_exists_and_lists_the_mount() -> Result<(), VfsError> {
    let base = TestFs::seeded(&[("/z.txt", "z")]);
    let guide = TestFs::seeded(&[("/page.md", "page")]);
    let vfs = VfsRef::builder()
        .mount("/", base)
        .mount("/_runvil/guide", guide)
        .build();
    let access = access(&vfs)?;
    let names = |path: &str| -> Result<Vec<String>, VfsError> {
        Ok(access
            .list(path)?
            .into_iter()
            .map(|entry| entry.name)
            .collect())
    };

    // No backend holds /_runvil, but a mount sits under it, so it is a
    // directory.
    assert!(access.exists("/_runvil")?);
    assert_eq!(access.stat("/_runvil")?.file_type, FileType::Directory);
    // Each level lists the mount's next segment, in name order beside
    // what the serving backend holds.
    assert_eq!(names("/")?, ["_runvil", "z.txt"]);
    assert_eq!(names("/_runvil")?, ["guide"]);
    assert_eq!(names("/_runvil/guide")?, ["page.md"]);
    assert_eq!(
        access.list("/_runvil")?[0].stat.file_type,
        FileType::Directory
    );
    // A sibling that no mount sits under is still absent.
    assert!(!access.exists("/_runvil/other")?);
    assert!(matches!(
        access.stat("/_runvil/other"),
        Err(VfsError::NotFound { .. })
    ));
    Ok(())
}

#[test]
fn a_mount_name_the_serving_backend_already_lists_is_listed_once() -> Result<(), VfsError> {
    let base = TestFs::seeded(&[
        ("/_runvil/guide/shadowed.txt", "shadowed"),
        ("/_runvil/old.txt", "old"),
    ]);
    let guide = TestFs::seeded(&[("/page.md", "page")]);
    let vfs = VfsRef::builder()
        .mount("/", base)
        .mount("/_runvil/guide", guide)
        .build();
    let access = access(&vfs)?;

    let names: Vec<String> = access
        .list("/_runvil")?
        .into_iter()
        .map(|entry| entry.name)
        .collect();
    assert_eq!(names, ["guide", "old.txt"]);
    Ok(())
}

#[test]
fn an_overlay_mount_makes_its_ancestors_visible_over_a_base_that_lacks_them() -> Result<(), VfsError>
{
    let base = VfsRef::builder().mount("/", TestFs::default()).build();
    let overlay = base.overlay("/_runvil/guide", TestFs::seeded(&[("/page.md", "page")]));
    let access = access(&overlay)?;

    let root: Vec<String> = access
        .list("/")?
        .into_iter()
        .map(|entry| entry.name)
        .collect();
    assert_eq!(root, ["_runvil"]);
    assert_eq!(access.read_string("/_runvil/guide/page.md")?, "page");
    Ok(())
}

#[test]
fn an_overlay_of_a_handle_that_checks_claims_shares_its_claims_table() -> Result<(), VfsError> {
    let base = VfsRef::builder()
        .mount("/store", TestFs::default())
        .checking_claims()
        .build();
    let overlay = base.overlay("/overlay", TestFs::default());
    let first = access(&base)?;
    first.write("/store/shared.txt", b"1")?;
    // A write claim registered through the base conflicts with a
    // write attempted through the overlay: one claims table.
    let second = access(&overlay)?;
    match second.write("/store/shared.txt", b"2") {
        Err(VfsError::Conflict { detail, .. }) => {
            assert!(detail.contains("/store/shared.txt"), "{detail}");
        }
        other => panic!("expected a conflict, got {other:?}"),
    }
    // The overlay's own mount is checked in the same table.
    second.write("/overlay/own.txt", b"2")?;
    match access(&overlay)?.read("/overlay/own.txt") {
        Err(VfsError::Conflict { detail, .. }) => {
            assert!(detail.contains("/overlay/own.txt"), "{detail}");
        }
        other => panic!("expected a conflict, got {other:?}"),
    }
    Ok(())
}

#[test]
fn an_overlay_of_a_built_handle_checks_no_claims_as_its_base_checks_none() -> Result<(), VfsError> {
    let storage = TestFs::default();
    let base = VfsRef::builder().mount("/store", storage.clone()).build();
    let overlay = base.overlay("/overlay", TestFs::default());
    let first = access(&base)?;
    first.write("/store/shared.txt", b"1")?;
    // A second live scope writes the path through the overlay, and the
    // later write is the content.
    let second = access(&overlay)?;
    second.write("/store/shared.txt", b"2")?;
    assert_eq!(first.read("/store/shared.txt")?, b"2");
    assert_eq!(
        storage.files().get("/shared.txt").map(Vec::as_slice),
        Some(b"2".as_slice())
    );
    // The overlay's own mount is as free.
    second.write("/overlay/own.txt", b"2")?;
    assert_eq!(access(&overlay)?.read("/overlay/own.txt")?, b"2");
    Ok(())
}

#[test]
#[should_panic(expected = "invalid mount prefix")]
fn the_builder_rejects_a_relative_mount_prefix() {
    let _ = VfsRef::builder().mount("relative", TestFs::default());
}

#[test]
#[should_panic(expected = "a mount already sits at")]
fn the_builder_rejects_a_second_mount_at_one_prefix() {
    let _ = VfsRef::builder()
        .mount("/s", TestFs::default())
        .mount("/s", TestFs::default());
}
