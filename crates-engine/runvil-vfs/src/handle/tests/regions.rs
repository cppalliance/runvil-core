//! Tests for claims across regions: globs, listings, subtrees, and the
//! ancestors a write may create, racing unordered and ordered by a join.

use super::*;

#[test]
fn a_glob_racing_a_siblings_write_conflicts_in_either_order() -> Result<(), VfsError> {
    // The pattern-overlaps-path rule, both ways round: whichever
    // access runs second detects the overlap between the pattern and
    // the path it matches.
    let parent = access(&handle(TestFs::default()))?;
    let globber = parent.spawn(test_origin())?;
    let writer = parent.spawn(test_origin())?;
    globber.glob("/research/*")?;
    let message = conflict_message(writer.write("/research/5.md", b"five"));
    assert!(
        message.contains("/research"),
        "the write detects the glob: {message}"
    );

    let parent = access(&handle(TestFs::default()))?;
    let writer = parent.spawn(test_origin())?;
    let globber = parent.spawn(test_origin())?;
    writer.write("/research/5.md", b"five")?;
    let message = conflict_message(globber.glob("/research/*"));
    assert!(
        message.contains("/research"),
        "the glob detects the write: {message}"
    );
    Ok(())
}

#[test]
fn an_exists_racing_a_write_into_the_directory_conflicts() -> Result<(), VfsError> {
    // A write covers the ancestors it may create, so a sibling's
    // `exists` on the directory conflicts however the two land.
    let parent = access(&handle(TestFs::default()))?;
    let prober = parent.spawn(test_origin())?;
    let writer = parent.spawn(test_origin())?;
    prober.exists("/research")?;
    let message = conflict_message(writer.write("/research/5.md", b"five"));
    assert!(
        message.contains("/research"),
        "the write detects the probe: {message}"
    );
    Ok(())
}

#[test]
fn a_write_into_a_directory_racing_a_siblings_write_or_remove_of_it_conflicts_in_either_order()
-> Result<(), VfsError> {
    // A write into `/d` may create `/d`, so a sibling's write or
    // plain remove of `/d` itself races with it, whichever lands
    // first.
    type Step = fn(&Access) -> Result<(), VfsError>;
    let into: Step = |access| access.write("/d/f", b"f");
    let on_directory: [(&str, Step); 2] = [
        ("write", |access| access.write("/d", b"d")),
        ("remove", |access| access.remove("/d", false).map(|_| ())),
    ];
    for (name, directory) in on_directory {
        for into_first in [true, false] {
            let parent = access(&handle(TestFs::default()))?;
            let first = parent.spawn(test_origin())?;
            let second = parent.spawn(test_origin())?;
            let (lead, trail) = if into_first {
                (into, directory)
            } else {
                (directory, into)
            };
            lead(&first)?;
            let message = conflict_message(trail(&second));
            assert!(
                message.contains("/d"),
                "{name}, the write into /d first: {into_first}: {message}"
            );
        }
    }
    Ok(())
}

type ClaimStep = fn(&Access) -> Result<(), VfsError>;

/// Runs `lead` in one child of a parent and returns `trail`'s result
/// in a sibling. When `joined`, the parent joins the first child
/// before spawning the second, which orders the two.
fn run_pair(
    lead: ClaimStep,
    trail: ClaimStep,
    joined: bool,
) -> Result<Result<(), VfsError>, VfsError> {
    // The claims are the subject, so storage stays out of the way:
    // `/a/b` is a directory a write can land under, and removals never
    // reach storage, so each pair's second step finds what the first
    // touched.
    let fs = TestFs::seeded(&[("/a/b/c", "c")]).on_remove(|_, _| Ok(()));
    let parent = access(&handle(fs))?;
    let first = parent.spawn(test_origin())?;
    if joined {
        lead(&first)?;
        let first_id = first.id;
        drop(first);
        parent.scope.join(parent.id, first_id);
        let second = parent.spawn(test_origin())?;
        return Ok(trail(&second));
    }
    let second = parent.spawn(test_origin())?;
    lead(&first)?;
    Ok(trail(&second))
}

/// The claims-gap pairs that race when unordered, by name.
fn racing_pairs() -> [(&'static str, ClaimStep, ClaimStep); 6] {
    [
        (
            "remove /a against remove /a/b",
            |access| access.remove("/a", true).map(|_| ()),
            |access| access.remove("/a/b", true).map(|_| ()),
        ),
        (
            "remove /a against rename /a/b",
            |access| access.remove("/a", true).map(|_| ()),
            |access| access.rename("/a/b", "/x"),
        ),
        (
            "list /a against remove /a/b",
            |access| access.list("/a").map(|_| ()),
            |access| access.remove("/a/b", true).map(|_| ()),
        ),
        (
            "write /a/b/c against list /a",
            |access| access.write("/a/b/c", b"c"),
            |access| access.list("/a").map(|_| ()),
        ),
        (
            "write /a/b/c against glob /a/*",
            |access| access.write("/a/b/c", b"c"),
            |access| access.glob("/a/*").map(|_| ()),
        ),
        (
            "write /a/..x/f against glob /a/..*",
            |access| access.write("/a/..x/f", b"f"),
            |access| access.glob("/a/..*").map(|_| ()),
        ),
    ]
}

#[test]
fn nested_subtrees_parent_listings_and_created_ancestors_conflict_in_either_order()
-> Result<(), VfsError> {
    for (name, one, other) in racing_pairs() {
        for (lead, trail) in [(one, other), (other, one)] {
            let message = conflict_message(run_pair(lead, trail, false)?);
            assert!(message.contains("/a"), "{name}: {message}");
        }
    }
    Ok(())
}

#[test]
fn a_join_orders_each_claims_gap_pair() -> Result<(), VfsError> {
    for (name, one, other) in racing_pairs() {
        for (lead, trail) in [(one, other), (other, one)] {
            if let Err(err) = run_pair(lead, trail, true)? {
                panic!("{name}, joined: {err:?}");
            }
        }
    }
    Ok(())
}

#[test]
fn a_listing_does_not_conflict_with_a_recursive_remove_of_a_grandchild() -> Result<(), VfsError> {
    let list: ClaimStep = |access| access.list("/a").map(|_| ());
    let remove: ClaimStep = |access| access.remove("/a/b/c", true).map(|_| ());
    for (lead, trail) in [(list, remove), (remove, list)] {
        run_pair(lead, trail, false)??;
    }
    Ok(())
}

#[test]
fn a_pattern_whose_wildcard_segment_begins_with_dots_claims_without_panicking()
-> Result<(), VfsError> {
    // The literal cut before the wildcard ends in `.` or `..`, which is
    // not itself canonical; `/..*` cuts to a climb past the root.
    let vfs = handle(TestFs::seeded(&[("/d/.hidden", "h"), ("/..x", "x")]));
    let reader = access(&vfs)?;
    assert_eq!(reader.glob("/d/.*")?, vec!["/d/.hidden".to_owned()]);
    assert_eq!(reader.glob("/..*")?, vec!["/..x".to_owned()]);
    // The claims stand: another scope's write under either pattern
    // conflicts.
    let writer = access(&vfs)?;
    conflict_message(writer.write("/d/.new", b"n"));
    conflict_message(writer.write("/..y", b"y"));
    Ok(())
}

#[test]
fn glob_list_write_and_subtree_claims_are_symmetric_in_both_orders() -> Result<(), VfsError> {
    // Pairs that MUST conflict in BOTH orders (op_a -> op_b AND op_b -> op_a).
    let must_conflict: [(&str, ClaimStep, ClaimStep); 5] = [
        (
            "root wildcard glob /* vs nested write /d/x.md",
            |a| a.glob("/*").map(|_| ()),
            |a| a.write("/d/x.md", b"x"),
        ),
        (
            "directory glob /*/ vs nested write /d/x.md",
            |a| a.glob("/*/").map(|_| ()),
            |a| a.write("/d/x.md", b"x"),
        ),
        (
            "partial-segment wildcard glob /a/foo* vs recursive remove /a/foobar",
            |a| a.glob("/a/foo*").map(|_| ()),
            |a| a.remove("/a/foobar", true).map(|_| ()),
        ),
        (
            "root list / vs top-level write /top.txt",
            |a| a.list("/").map(|_| ()),
            |a| a.write("/top.txt", b"t"),
        ),
        (
            "root list / vs nested write /d/x.md",
            |a| a.list("/").map(|_| ()),
            |a| a.write("/d/x.md", b"x"),
        ),
    ];
    for (name, one, other) in must_conflict {
        let ab = run_pair(one, other, false)?;
        let ba = run_pair(other, one, false)?;
        assert!(
            matches!(ab, Err(VfsError::Conflict { .. })),
            "{name} (A->B) must conflict, got {ab:?}"
        );
        assert!(
            matches!(ba, Err(VfsError::Conflict { .. })),
            "{name} (B->A) must conflict, got {ba:?}"
        );
    }

    // Pairs that MUST NOT conflict in EITHER order.
    let must_pass: [(&str, ClaimStep, ClaimStep); 3] = [
        (
            "disjoint sibling glob /work/2/*.md vs write /work/1/a.md",
            |a| a.glob("/work/2/*.md").map(|_| ()),
            |a| a.write("/work/1/a.md", b"a"),
        ),
        (
            "non-matching extension glob /out/*.md vs write /out/log.txt",
            |a| a.glob("/out/*.md").map(|_| ()),
            |a| a.write("/out/log.txt", b"log"),
        ),
        (
            "partial-segment wildcard glob /a/foo* vs disjoint remove /a/bar",
            |a| a.glob("/a/foo*").map(|_| ()),
            |a| a.remove("/a/bar", true).map(|_| ()),
        ),
    ];
    for (name, one, other) in must_pass {
        let ab = run_pair(one, other, false)?;
        let ba = run_pair(other, one, false)?;
        assert!(ab.is_ok(), "{name} (A->B) must pass, got {ab:?}");
        assert!(ba.is_ok(), "{name} (B->A) must pass, got {ba:?}");
    }
    Ok(())
}
