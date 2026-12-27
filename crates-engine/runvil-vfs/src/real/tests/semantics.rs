use super::{RealBackend, TempRoot, VfsError};
use crate::test_support::assert_capability_semantics;
use crate::{MemoryBackend, Origin, VfsRef};

fn rooted(temp: &TempRoot) -> Result<VfsRef, VfsError> {
    Ok(VfsRef::new(RealBackend::rooted(temp.path())?))
}

#[test]
fn capability_semantics_hold_over_a_rooted_real_backend() -> Result<(), VfsError> {
    let mut roots = Vec::new();
    let result = assert_capability_semantics(|label| {
        let temp = TempRoot::new(label);
        let access = rooted(&temp)?.acquire(Origin::new("real semantics test"))?;
        roots.push(temp);
        Ok(access)
    });
    drop(roots);
    result
}

#[test]
#[cfg(unix)]
fn a_literal_backslash_in_a_descendant_cannot_change_the_policy_path() -> Result<(), VfsError> {
    let temp = TempRoot::new("a_literal_backslash_in_a_descendant_cannot_change_the_policy_path");
    let access = rooted(&temp)?.acquire(Origin::new("real descendant"))?;
    access.mkdir("/dir", false)?;
    let literal = temp.path().join("dir").join(r"a\b");
    std::fs::write(&literal, b"literal").expect("a Unix filename can contain a backslash");
    let rejected = VfsError::InvalidPath {
        path: r"/dir/a\b".to_owned(),
        reason: crate::PathReason::Backslash,
    };
    assert_eq!(access.rename("/dir", "/moved"), Err(rejected.clone()));
    assert_eq!(access.remove("/dir", true), Err(rejected));
    assert_eq!(
        std::fs::read(literal).expect("the entry survives"),
        b"literal"
    );
    assert!(!access.exists("/moved")?);
    Ok(())
}

#[test]
fn a_glob_ending_in_double_star_requires_a_descendant() -> Result<(), VfsError> {
    let temp = TempRoot::new("a_glob_ending_in_double_star_requires_a_descendant");
    let real = rooted(&temp)?.acquire(Origin::new("real glob"))?;
    let memory = VfsRef::new(MemoryBackend::new()).acquire(Origin::new("memory glob"))?;
    for access in [&real, &memory] {
        for path in ["/a", "/sub/b", "/sub/dir/c"] {
            access.write(path, b"x")?;
        }
    }
    for (pattern, expected) in [
        ("/*/**", &["/sub/b", "/sub/dir/c"][..]),
        ("/*/**/", &["/sub/dir"]),
        ("/**/b/**", &[]),
        ("/*/**/**", &["/sub/b", "/sub/dir/c"]),
        ("/*/**/**/", &["/sub/dir"]),
        ("/**", &["/a", "/sub/b", "/sub/dir/c"]),
        ("/**/**", &["/a", "/sub/b", "/sub/dir/c"]),
        ("/**/**/b", &["/sub/b"]),
    ] {
        assert_eq!(memory.glob(pattern)?, expected, "memory {pattern}");
        assert_eq!(real.glob(pattern)?, expected, "real {pattern}");
    }
    Ok(())
}

#[test]
fn two_spellings_of_one_file_conflict_where_the_file_system_folds_case() -> Result<(), VfsError> {
    let temp = TempRoot::new("two_spellings_of_one_file_conflict_where_the_file_system_folds_case");
    // The handle checks claims, as a store's does, so the claim keys
    // show.
    let vfs = VfsRef::builder()
        .mount("/", MemoryBackend::new())
        .mount("/Real", RealBackend::rooted(temp.path())?)
        .checking_claims()
        .build();
    let first = vfs.acquire(Origin::new("first spelling"))?;
    let second = vfs.acquire(Origin::new("second spelling"))?;
    first.write("/Real/Notes.md", b"1")?;
    let mount = second.write("/Real/NOTES.md", b"2");
    // The memory mount keeps case, so its two spellings are two files.
    first.write("/Mem.md", b"1")?;
    second.write("/mem.md", b"2")?;
    if cfg!(any(windows, target_os = "macos")) {
        match mount {
            Err(VfsError::Conflict { path, .. }) => {
                assert_eq!(path, "/Real/notes.md", "the key folds below the mount");
            }
            other => panic!("expected the folded conflict, got {other:?}"),
        }
    } else {
        mount?;
    }
    Ok(())
}
