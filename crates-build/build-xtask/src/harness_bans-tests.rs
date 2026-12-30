//! Fixtures and live checks for executor and product isolation.

use std::path::{Path, PathBuf};

use super::*;
use crate::product::test_support::write_crate_at;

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

#[test]
fn an_absent_or_empty_harness_dir_is_vacuously_clean() {
    let root = fake_root();
    assert!(manifest_bans(root.path()).is_empty());
    std::fs::create_dir_all(harness_dir(root.path())).expect("harness dir creates");
    assert!(manifest_bans(root.path()).is_empty());
}

#[test]
fn tokio_as_a_normal_dependency_is_reported() {
    let root = fake_root();
    write_crate(
        &harness_dir(root.path()).join("harness-runner"),
        "[dependencies]\ntokio = { workspace = true, features = [\"rt\"] }\n",
    );
    let violations = manifest_bans(root.path());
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
    assert!(manifest_bans(root.path()).is_empty());
}

#[test]
fn a_renamed_tokio_util_in_a_target_table_is_reported() {
    let root = fake_root();
    write_crate(
        &harness_dir(root.path()).join("harness-plugin-loader"),
        "[target.'cfg(windows)'.dependencies]\ntu = { package = \"tokio-util\", version = \"0.7\" }\n",
    );
    let violations = manifest_bans(root.path());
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
    let violations = manifest_bans(root.path());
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
fn the_adapter_and_standalone_crates_reject_runtime_and_build_tokio() {
    let dir = fake_root();
    let root = dir.path();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace.dependencies]\nutils = { package = 'tokio-util', version = '0.7' }",
    )
    .expect("workspace");
    let deps = "[target.'cfg(unix)'.dependencies]\nexecutor = { package = 'tokio', version = '1' }\n\
                [build-dependencies]\nutils.workspace = true\n\
                [dev-dependencies]\ntokio.workspace = true";
    for (path, name) in [
        ("crates-harness/runvil-harness-journal", JOURNAL_ADAPTER),
        ("crates/runvil-journal", JOURNAL),
        ("crates/runvil-scheduler", SCHEDULER),
    ] {
        write_crate_at(root, path, name, deps);
    }
    let violations = manifest_bans(root);
    assert_eq!(violations.len(), 6, "{violations:?}");
    for name in [JOURNAL_ADAPTER, JOURNAL, SCHEDULER] {
        let path = Path::new(name).join("Cargo.toml");
        for expected in [
            "cfg(unix)'.dependencies] declares tokio;",
            "build-dependencies] declares tokio-util;",
        ] {
            assert!(
                violations
                    .iter()
                    .any(|v| v.contains(path.to_str().expect("path")) && v.contains(expected)),
                "{violations:?}"
            );
        }
    }
}

#[test]
fn journal_requires_sqlite_to_be_optional_in_every_production_table() {
    let dir = fake_root();
    let root = dir.path();
    write_crate_at(
        root,
        "crates/runvil-journal",
        JOURNAL,
        "[dependencies]\nrusqlite = { workspace = true, optional = true }\n\
         [dev-dependencies]\nrusqlite.workspace = true\n\
         [target.'cfg(windows)'.build-dependencies]\nsql = { package = 'rusqlite', version = '0.44' }",
    );
    let violations = manifest_bans(root);
    assert_eq!(violations.len(), 1, "{violations:?}");
    assert!(violations[0].contains("cfg(windows)") && violations[0].contains("optional"));
}

#[test]
fn resolved_graphs_isolate_storage_scheduling_and_executors() {
    let dir = fake_root();
    let root = dir.path();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = ['crates-harness/*', 'crates/*', 'bridge', 'tokio', 'tokio-util', 'futures-util']\nresolver = '2'",
    )
    .expect("workspace");
    for (path, package, deps) in [
        ("tokio", "tokio", ""),
        ("tokio-util", "tokio-util", ""),
        ("crates/runvil-types", "runvil-types", ""),
        (
            "futures-util",
            "futures-util",
            "[build-dependencies]\ntokio-util = { path = '../tokio-util' }\n\
             runvil-types = { path = '../crates/runvil-types' }",
        ),
        (
            "crates/runvil-scheduler",
            SCHEDULER,
            "[dependencies]\nfutures-util = { path = '../../futures-util' }",
        ),
        (
            "crates/runvil-journal",
            JOURNAL,
            "[target.'cfg(unix)'.build-dependencies]\ntokio = { path = '../../tokio', optional = true }\n\
             [dev-dependencies]\ntokio-util = { path = '../../tokio-util' }",
        ),
        (
            "crates-harness/runvil-harness-journal",
            JOURNAL_ADAPTER,
            "[dependencies]\nrunvil-journal = { path = '../../crates/runvil-journal', features = ['tokio'] }",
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
    assert_eq!(violations.len(), 10, "{violations:?}");
    for (package, deps) in [
        (JOURNAL, &["tokio"][..]),
        (SCHEDULER, &["tokio-util", "runvil-types"][..]),
        (JOURNAL_ADAPTER, &["tokio"][..]),
        ("harness-runner", &[JOURNAL_ADAPTER, JOURNAL, "tokio"][..]),
        ("runvil-context", &[JOURNAL_ADAPTER, JOURNAL, "tokio"][..]),
    ] {
        for dep in deps {
            assert!(
                violations
                    .iter()
                    .any(|v| v.starts_with(&format!("{package}:"))
                        && v.ends_with(&format!("`{dep}`"))),
                "{violations:?}"
            );
        }
    }
}

#[test]
fn workspace_obeys_executor_and_sqlite_manifest_rules() {
    let root = crate::product::test_support::workspace_root();
    let violations = manifest_bans(&root);
    assert!(
        violations.is_empty(),
        "executor and SQLite manifest violations:\n{}",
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
