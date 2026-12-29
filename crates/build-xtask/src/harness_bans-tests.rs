//! Fixture tests for the Harness tokio ban, plus the live check over
//! `crates-harness/`.

use std::path::{Path, PathBuf};

use super::*;

fn fake_root() -> tempfile::TempDir {
    tempfile::TempDir::new().expect("tempdir")
}

fn harness_dir(root: &Path) -> PathBuf {
    root.join(crate::doc_hidden::HARNESS_DIR)
}

fn write_crate(dir: &Path, tables: &str) {
    std::fs::create_dir_all(dir).expect("the crate directory creates");
    std::fs::write(
        dir.join("Cargo.toml"),
        format!("[package]\nname = \"fixture\"\n{tables}"),
    )
    .expect("the manifest writes");
}

fn bans(root: &Path) -> Vec<String> {
    harness_tokio_bans(&harness_dir(root))
}

#[test]
fn an_absent_or_empty_harness_dir_is_vacuously_clean() {
    let root = fake_root();
    assert!(bans(root.path()).is_empty());
    std::fs::create_dir_all(harness_dir(root.path())).expect("harness dir creates");
    assert!(bans(root.path()).is_empty());
}

#[test]
fn tokio_as_a_normal_dependency_is_reported() {
    let root = fake_root();
    write_crate(
        &harness_dir(root.path()).join("harness-runner"),
        "[dependencies]\ntokio = { workspace = true, features = [\"rt\"] }\n",
    );
    let violations = bans(root.path());
    assert_eq!(violations.len(), 1, "{violations:?}");
    assert!(
        violations[0].contains("harness-runner")
            && violations[0].contains("[dependencies]")
            && violations[0].contains("tokio"),
        "{violations:?}"
    );
}

#[test]
fn tokio_as_a_dev_dependency_passes() {
    let root = fake_root();
    write_crate(
        &harness_dir(root.path()).join("harness-runner"),
        "[dependencies]\nfutures-util.workspace = true\n\
         [dev-dependencies]\ntokio = { workspace = true, features = [\"macros\", \"rt\"] }\n\
         tokio-util.workspace = true\n",
    );
    assert!(bans(root.path()).is_empty());
}

#[test]
fn a_renamed_tokio_util_in_a_target_table_is_reported() {
    let root = fake_root();
    write_crate(
        &harness_dir(root.path()).join("harness-plugin-loader"),
        "[target.'cfg(windows)'.dependencies]\ntu = { package = \"tokio-util\", version = \"0.7\" }\n",
    );
    let violations = bans(root.path());
    assert_eq!(violations.len(), 1, "{violations:?}");
    assert!(
        violations[0].contains("cfg(windows)") && violations[0].contains("tokio-util"),
        "{violations:?}"
    );
}

#[test]
fn an_unparseable_manifest_is_reported() {
    let root = fake_root();
    write_crate(
        &harness_dir(root.path()).join("harness-runner"),
        "[dependencies\n",
    );
    let violations = bans(root.path());
    assert_eq!(violations.len(), 1, "{violations:?}");
    assert!(violations[0].contains("unparseable"), "{violations:?}");
}

#[test]
fn harness_checks_cover_execution_and_the_journal_adapter() {
    let root = crate::product::test_support::workspace_root();
    let dir = harness_dir(&root);
    let covered = harness_crates(&dir);
    let expected = [
        dir.join("harness-runner"),
        dir.join("harness-test-plugin"),
        dir.join("runvil-harness"),
        dir.join("runvil-harness-journal"),
    ];
    assert_eq!(covered.len(), expected.len(), "covered: {covered:?}");
    for expected_dir in &expected {
        assert!(
            covered.contains(expected_dir),
            "{} is a harness crate; covered: {covered:?}",
            expected_dir.display()
        );
    }
}

#[test]
fn only_the_exact_adapter_can_declare_tokio() {
    use crate::product::test_support::write_crate_at;

    let dir = fake_root();
    let root = dir.path();
    let adapter = "crates-harness/runvil-harness-journal";
    let deps = "[target.'cfg(unix)'.dependencies]\nexecutor = { package = 'tokio', version = '1' }\n\
                [build-dependencies]\ntokio-util.workspace = true";
    write_crate_at(root, adapter, JOURNAL_ADAPTER, deps);
    let violations = bans(root);
    assert_eq!(violations.len(), 1, "{violations:?}");
    assert!(violations[0].contains("tokio-util"));
    write_crate_at(root, adapter, "harness-runner", deps);
    write_crate_at(root, "crates-harness/other", JOURNAL_ADAPTER, deps);
    assert_eq!(bans(root).len(), 4);
}

#[test]
fn indirect_adapter_and_tokio_edges_are_reported_for_runtime_and_context() {
    use crate::product::test_support::write_crate_at;

    let dir = fake_root();
    let root = dir.path();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = ['crates-harness/*', 'crates/runvil-context', 'bridge', 'tokio']\nresolver = '2'",
    )
    .expect("workspace");
    for (path, package, deps) in [
        ("tokio", "tokio", ""),
        (
            "crates-harness/runvil-harness-journal",
            JOURNAL_ADAPTER,
            "[dependencies]\ntokio = { path = '../../tokio' }",
        ),
        (
            "bridge",
            "bridge",
            "[dependencies]\narchive = { package = 'runvil-harness-journal', path = '../crates-harness/runvil-harness-journal' }",
        ),
        (
            "crates-harness/harness-runner",
            "harness-runner",
            "[build-dependencies]\nbridge = { path = '../../bridge' }",
        ),
        (
            "crates/runvil-context",
            "runvil-context",
            "[dependencies]\nbridge = { path = '../../bridge' }",
        ),
    ] {
        write_crate_at(root, path, package, deps);
        let src = root.join(path).join("src");
        fs::create_dir_all(&src).expect("src");
        fs::write(src.join("lib.rs"), "").expect("lib");
    }
    let violations = resolved_family_graph_bans(root);
    assert_eq!(violations.len(), 4, "{violations:?}");
    for package in ["harness-runner:", "runvil-context:"] {
        for dep in [JOURNAL_ADAPTER, "tokio"] {
            assert!(
                violations
                    .iter()
                    .any(|v| v.starts_with(package) && v.ends_with(&format!("`{dep}`"))),
                "{violations:?}"
            );
        }
    }
}

#[test]
fn harness_runtime_declares_no_tokio_outside_dev_dependencies() {
    let root = crate::product::test_support::workspace_root();
    let violations = harness_tokio_bans(&harness_dir(&root));
    assert!(
        violations.is_empty(),
        "harness tokio-ban violations:\n{}",
        violations.join("\n")
    );
}

#[test]
fn resolved_family_graphs_exclude_forbidden_dependencies_across_all_targets() {
    let root = crate::product::test_support::workspace_root();
    let violations = resolved_family_graph_bans(&root);
    assert!(
        violations.is_empty(),
        "resolved family graph violations:\n{}",
        violations.join("\n")
    );
}
