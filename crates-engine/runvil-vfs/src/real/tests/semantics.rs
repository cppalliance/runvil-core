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
