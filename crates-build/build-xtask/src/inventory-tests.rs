use super::*;
use crate::product::test_support::{tree, write_crate_at};

#[test]
fn mismatches_between_registered_roots_and_cargo_are_reported_in_both_directions() {
    let root = tree(&[("Cargo.toml", b"[workspace]\nmembers=['crates/*','other/*']")]);
    let errors = workspace_crates(root.path()).root_violations();
    assert!(
        errors
            .iter()
            .any(|s| s.contains("missing workspace directory: crates"))
    );
    assert!(
        errors
            .iter()
            .any(|s| s.contains("missing workspace member glob crates-engine/*"))
    );
    assert!(
        errors
            .iter()
            .any(|s| s.contains("unclassified workspace member other/*"))
    );
}

#[test]
fn sorted_walk_stops_at_manifests_and_keeps_unread_directories() {
    let tmp = tree(&[
        ("crates-engine/m/Cargo.toml", b"["),
        ("crates-engine/m/src/lib.rs", b"#![allow(unsafe_code)]"),
        ("crates-engine/n/Cargo.toml", b"[workspace]"),
    ]);
    let root = tmp.path();
    for (path, name) in [
        ("crates-engine/z", "first"),
        ("crates-engine/a/sub", "last"),
        ("crates-engine/a/sub/inside", "ignored"),
        ("crates-engine/m/inside", "broken-inner"),
        ("crates-host/new", "new-service"),
        ("crates-build/tools", "build-tools"),
        ("crates-plugins/a", "plugin-a"),
        ("crates-apps/a", "app"),
        ("crates-tools/a", "tools"),
        ("crates-plugin-api/a", "api"),
    ] {
        write_crate_at(root, path, name, "");
    }
    let walk = workspace_crates(root);
    assert_eq!(
        walk.members(Family::Engine)
            .map(|info| info.package.as_str())
            .collect::<Vec<_>>(),
        ["last", "first"]
    );
    assert_eq!(
        walk.package("new-service").expect("Host member").family,
        Family::Host
    );
    assert_eq!(
        walk.directories()
            .map(|(_, dir, _)| dir)
            .collect::<Vec<_>>(),
        [
            "crates-engine/a/sub",
            "crates-engine/m",
            "crates-engine/n",
            "crates-engine/z",
            "crates-host/new"
        ]
        .map(Path::new)
    );
    assert_eq!(walk.violations.len(), 2);
    assert!(walk.violations[0].contains("unparseable manifest"));
    assert!(walk.violations[1].contains("no package name"));
    let report = crate::tidy::all_violations(root);
    assert!(
        report.iter().any(|s| s.contains("relaxes `unsafe_code`")),
        "source checks still apply to the unread member: {report:?}"
    );
    assert_eq!(
        report
            .iter()
            .filter(|s| s.contains("unparseable manifest"))
            .count(),
        1
    );
    assert_eq!(
        report
            .iter()
            .filter(|s| s.contains("no package name"))
            .count(),
        1
    );
}

#[test]
fn inherited_target_build_and_local_dev_renames_keep_their_edge_kinds() {
    let tmp = tree(&[(
        "Cargo.toml",
        b"[workspace.dependencies]\nexecutor={package='tokio',version='1'}",
    )]);
    write_crate_at(
        tmp.path(),
        "crates-engine/new",
        "new",
        "
        [target.'cfg(unix)'.build-dependencies]
        executor={workspace=true,optional=true}
        [dev-dependencies]
        test={package='test-only',version='1'}",
    );
    let walk = workspace_crates(tmp.path());
    let info = walk.package("new").expect("Engine member");
    assert_eq!(info.deps, ["tokio"]);
    assert_eq!(info.dev_deps, ["test-only"]);
}
