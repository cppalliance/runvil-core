//! The live Engine guards over `crates-engine/`, plus fixture tests that a
//! forbidden dependency in an Engine crate fails the guard.

use std::path::{Path, PathBuf};

use super::*;
use crate::product::test_support;

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("build-xtask lives at <root>/crates-build/build-xtask")
        .to_path_buf()
}

/// Writes one crate under `<root>/<rel_dir>/` with the given manifest body
/// (after `[package]`) and `src/lib.rs` text.
fn write_crate_at(root: &Path, rel_dir: &str, name: &str, manifest: &str, lib: &str) {
    let crate_dir = rel_dir
        .split('/')
        .fold(root.to_path_buf(), |path, part| path.join(part));
    let src = crate_dir.join("src");
    std::fs::create_dir_all(&src).expect("the crate source directory creates");
    std::fs::write(
        crate_dir.join("Cargo.toml"),
        format!("[package]\nname = \"{name}\"\n{manifest}"),
    )
    .expect("the manifest writes");
    std::fs::write(src.join("lib.rs"), lib).expect("lib.rs writes");
}

fn clean_engine_root() -> tempfile::TempDir {
    let root = tempfile::TempDir::new().expect("tempdir");
    test_support::write_engine_clippy_tomls(root.path());
    for name in ["runvil-engine", "runvil-plugin"] {
        write_crate_at(
            root.path(),
            &format!("crates-engine/{name}"),
            name,
            "[dependencies]\nserde = \"1\"\n",
            "pub struct Live;\n",
        );
    }
    root
}

#[test]
fn engine_crates_declare_no_forbidden_dependencies() {
    let violations =
        engine_dependency_violations(&crate::inventory::workspace_crates(&workspace_root()));
    assert!(
        violations.is_empty(),
        "engine manifest violations:\n{}",
        violations.join("\n")
    );
}

#[test]
fn engine_crates_covers_only_crates_engine_members() {
    let root = clean_engine_root();
    write_crate_at(
        root.path(),
        "crates-engine/runvil-lua",
        "runvil-lua",
        "",
        "pub struct Vm;\n",
    );
    write_crate_at(
        root.path(),
        "crates-harness/harness-runner",
        "harness-runner",
        "",
        "pub struct Runner;\n",
    );
    write_crate_at(
        root.path(),
        "crates-client/runvil-client",
        "runvil-client",
        "",
        "pub struct Client;\n",
    );
    let inventory = crate::inventory::workspace_crates(root.path());
    let names: Vec<_> = inventory
        .members(Family::Engine)
        .map(|info| {
            info.dir
                .file_name()
                .expect("member")
                .to_str()
                .expect("name")
        })
        .collect();
    assert_eq!(names, ["runvil-engine", "runvil-lua", "runvil-plugin"]);
}

#[test]
fn unfamiliar_contract_checks_inherited_build_and_renamed_dev_edges() {
    let root = tempfile::TempDir::new().expect("tempdir");
    std::fs::write(
        root.path().join("Cargo.toml"),
        "[workspace]
         resolver = '3'
         members = ['crates-contracts/*', 'crates/*', 'vendor/*']
         [workspace.dependencies]
         executor = { package = 'tokio', path = 'vendor/tokio' }",
    )
    .expect("aliases");
    for name in ["tokio", "mlua", "getrandom"] {
        write_crate_at(root.path(), &format!("vendor/{name}"), name, "", "");
    }
    write_crate_at(
        root.path(),
        "crates/runvil-journal",
        "runvil-journal",
        "",
        "",
    );
    write_crate_at(
        root.path(),
        "vendor/bridge",
        "bridge",
        "[dependencies]\nrunvil-journal = { path = '../../crates/runvil-journal' }",
        "",
    );
    write_crate_at(
        root.path(),
        "crates-contracts/rules",
        "rules",
        "[dependencies]
         bridge = { path = '../../vendor/bridge' }
         [target.'cfg(windows)'.build-dependencies]
         executor = { workspace = true, optional = true }
         [dev-dependencies]
         vm = { package = 'mlua', path = '../../vendor/mlua' }
         entropy = { package = 'getrandom', path = '../../vendor/getrandom' }",
        "",
    );
    let issues = engine_dependency_violations(&crate::inventory::workspace_crates(root.path()));
    assert_eq!(issues.len(), 7, "{issues:?}");
    for expected in [
        "build-dependencies] declares tokio",
        "dev-dependencies] declares mlua",
        "dev-dependencies] declares getrandom",
        "reaches runvil-journal",
        "reaches tokio",
        "reaches mlua",
        "reaches getrandom",
    ] {
        assert!(
            issues.iter().any(|issue| issue.contains(expected)),
            "{issues:?}"
        );
    }
}

#[test]
fn a_forbidden_dependency_in_an_engine_crate_fails_the_guard() {
    let root = clean_engine_root();
    write_crate_at(
        root.path(),
        "crates-engine/runvil-store",
        "runvil-store",
        "[dependencies]\ntokio = { version = \"1\", features = [\"rt\"] }\n",
        "pub struct Store;\n",
    );
    let violations = engine_guard_violations(&crate::inventory::workspace_crates(root.path()));
    assert_eq!(violations.len(), 1, "{violations:?}");
    assert!(
        violations[0].contains("tokio") && violations[0].contains("runvil-store"),
        "{violations:?}"
    );
}

#[test]
fn facade_forwarding_engine_test_support_feature_passes_every_engine_guard() {
    let root = tempfile::TempDir::new().expect("tempdir");
    test_support::write_engine_clippy_tomls(root.path());
    test_support::write_crate_at(
        root.path(),
        "crates-engine/runvil-runtime",
        "runvil-runtime",
        "[features]\ntest-support = []\n",
    );
    test_support::write_crate_at(
        root.path(),
        "crates-engine/runvil-engine",
        "runvil-engine",
        "[dependencies]\nrunvil-runtime = { path = \"../runvil-runtime\" }\n\
         [features]\ntest-support = [\"runvil-runtime/test-support\"]\n",
    );
    test_support::write_crate_at(
        root.path(),
        "crates-engine/runvil-plugin",
        "runvil-plugin",
        "",
    );
    let violations = engine_guard_violations(&crate::inventory::workspace_crates(root.path()));
    assert!(violations.is_empty(), "{violations:?}");
}
