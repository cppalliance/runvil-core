//! The Engine clippy guard over `crates-engine/`, plus fixtures that each
//! failure case is reported against a fake workspace that otherwise passes.

use std::path::Path;

use super::*;
use crate::product::test_support::{self, workspace_root};

fn write(root: &Path, path: &str, text: &str) {
    let file = at(root, path);
    let dir = file.parent().expect("a fixture file has a directory");
    std::fs::create_dir_all(dir).expect("the fixture directory creates");
    std::fs::write(&file, text).expect("the fixture file writes");
}

fn clean_root() -> tempfile::TempDir {
    let root = tempfile::TempDir::new().expect("tempdir");
    test_support::write_engine_clippy_tomls(root.path());
    for name in ["runvil-engine", "runvil-prompt", "runvil-runtime"] {
        let rel = format!("crates-engine/{name}");
        test_support::write_crate_at(root.path(), &rel, name, "");
        write(
            root.path(),
            &format!("{rel}/src/lib.rs"),
            "pub struct Live;\n",
        );
    }
    root
}

fn assert_findings(root: &Path, found: &[String], expected: &[(&str, &[&str])]) {
    assert_eq!(found.len(), expected.len(), "{found:#?}");
    for (finding, (path, fragments)) in found.iter().zip(expected) {
        let (file, line) = path.split_at(path.find(':').unwrap_or(path.len()));
        let path = format!("{}{line}", at(root, file).display());
        assert!(
            finding.starts_with(&path),
            "expected a finding for {path}: {finding}"
        );
        for fragment in *fragments {
            assert!(
                finding.contains(fragment),
                "expected `{fragment}` in: {finding}"
            );
        }
    }
}

#[test]
fn an_engine_crate_resolving_to_another_clippy_toml_is_reported() {
    let root = clean_root();
    test_support::write_crate_at(root.path(), "crates-engine/runvil-lua", "runvil-lua", "");
    write(
        root.path(),
        "crates-engine/runvil-lua/clippy.toml",
        &test_support::engine_clippy_toml(None),
    );
    test_support::write_crate_at(root.path(), "crates-engine/runvil-vfs", "runvil-vfs", "");
    write(
        root.path(),
        "crates-engine/runvil-vfs/.clippy.toml",
        &test_support::engine_clippy_toml(None),
    );
    write(
        root.path(),
        "crates-engine/runvil-vfs/clippy.toml",
        &test_support::engine_clippy_toml(None),
    );
    let found = engine_clippy_violations(&crate::inventory::workspace_crates(root.path()));
    let lua_toml = at(root.path(), "crates-engine/runvil-lua/clippy.toml");
    let vfs_toml = at(root.path(), "crates-engine/runvil-vfs/.clippy.toml");
    assert_findings(
        root.path(),
        &found,
        &[
            (
                "crates-engine/runvil-lua/Cargo.toml",
                &[
                    "required: the nearest clippy.toml is one of",
                    "crates-engine/clippy.toml",
                    &format!("found: {}", lua_toml.display()),
                ],
            ),
            (
                "crates-engine/runvil-vfs/Cargo.toml",
                &[&format!("found: {}", vfs_toml.display())],
            ),
        ],
    );

    let bare = clean_root();
    std::fs::remove_file(at(bare.path(), "clippy.toml")).expect("the root clippy.toml removes");
    std::fs::remove_file(at(bare.path(), "crates-engine/clippy.toml"))
        .expect("the engine clippy.toml removes");
    let found = engine_clippy_violations(&crate::inventory::workspace_crates(bare.path()));
    assert!(
        found.iter().any(|f| f.starts_with(
            &at(bare.path(), "crates-engine/runvil-prompt/Cargo.toml")
                .display()
                .to_string()
        ) && f.contains("found: no clippy.toml")),
        "a crate with no clippy.toml at or below the workspace root is reported: {found:#?}"
    );
}

#[test]
fn a_clippy_toml_missing_a_root_entry_is_reported() {
    let root = clean_root();
    write(
        root.path(),
        "crates-engine/clippy.toml",
        &test_support::engine_clippy_toml(Some("std::panic::set_hook")).replace(
            "allow-unwrap-in-tests = true",
            "allow-unwrap-in-tests = false",
        ),
    );
    let found = engine_clippy_violations(&crate::inventory::workspace_crates(root.path()));
    assert_findings(
        root.path(),
        &found,
        &[
            (
                "crates-engine/clippy.toml",
                &[
                    "required: the root clippy.toml's setting `allow-unwrap-in-tests = true`",
                    "found: `allow-unwrap-in-tests = false`",
                ],
            ),
            (
                "crates-engine/clippy.toml",
                &[
                    "required: the root clippy.toml's disallowed-methods entry",
                    "std::panic::set_hook",
                    "found: no entry",
                ],
            ),
        ],
    );

    let rootless = clean_root();
    std::fs::write(at(rootless.path(), "clippy.toml"), "not [valid toml")
        .expect("the root clippy.toml writes");
    let found = engine_clippy_violations(&crate::inventory::workspace_crates(rootless.path()));
    assert_findings(
        rootless.path(),
        &found,
        &[("clippy.toml", &["unparseable", "required:"])],
    );
}

#[test]
fn a_clippy_toml_missing_a_determinism_ban_is_reported() {
    let root = clean_root();
    write(
        root.path(),
        "crates-engine/clippy.toml",
        &test_support::engine_clippy_toml(Some("\"std::thread::park_timeout\"")).replace(
            "{ path = \"std::thread::sleep\", reason = \"use the deterministic form instead\" }",
            "\"std::thread::sleep\"",
        ),
    );
    let found = engine_clippy_violations(&crate::inventory::workspace_crates(root.path()));
    assert_findings(
        root.path(),
        &found,
        &[
            (
                "crates-engine/clippy.toml",
                &["`std::thread::sleep`", "found: an entry with no reason"],
            ),
            (
                "crates-engine/clippy.toml",
                &[
                    "required: the determinism ban `std::thread::park_timeout` with a reason",
                    "found: no entry",
                ],
            ),
        ],
    );

    let missing = clean_root();
    std::fs::remove_file(at(missing.path(), "crates-engine/clippy.toml"))
        .expect("the engine clippy.toml removes");
    let found = engine_clippy_violations(&crate::inventory::workspace_crates(missing.path()));
    let engine_toml = at(missing.path(), "crates-engine/clippy.toml");
    assert!(
        found
            .iter()
            .any(|f| f.starts_with(&engine_toml.display().to_string()) && f.contains("unreadable")),
        "a missing Engine clippy.toml holds no ban, so it is reported: {found:#?}"
    );
}

#[test]
fn an_engine_source_suppressing_disallowed_methods_is_reported() {
    let root = clean_root();
    let engine = "crates-engine/runvil-runtime";
    write(
        root.path(),
        &format!("{engine}/src/lib.rs"),
        "//! Mentions clippy::disallowed_methods in prose.\n\
         #![expect(clippy::disallowed_methods, reason = \"crate-wide\")]\n\
         /// Never `#[allow(clippy::disallowed_methods)]`.\n\
         #[expect(clippy::unwrap_used, reason = \"another lint\")]\n\
         #[warn(clippy::disallowed_methods)]\n\
         pub struct Live;\n",
    );
    write(
        root.path(),
        &format!("{engine}/tests/it/main.rs"),
        "mod a {\n    fn b() {}\n\n    #[expect(\n        clippy::disallowed_methods,\n        \
         reason = \"multi-line\"\n    )]\n    fn c() {}\n}\n",
    );
    write(
        root.path(),
        &format!("{engine}/benches/bench.rs"),
        "#[cfg_attr(test, allow(clippy::disallowed_methods))]\nfn main() {}\n\
         #[allow(clippy::all)]\nfn helper() {}\n",
    );
    write(
        root.path(),
        &format!("{engine}/examples/example.rs"),
        "macro_rules! m {\n    () => {\n        #[expect(clippy::style, reason = \"its group\")]\n        \
         fn g() {}\n    };\n}\nfn main() {}\n",
    );
    test_support::write_crate_at(
        root.path(),
        "crates-harness/runvil-harness",
        "runvil-harness",
        "",
    );
    write(
        root.path(),
        "crates-harness/runvil-harness/src/main.rs",
        "#[expect(clippy::disallowed_methods, reason = \"entry point\")]\nfn main() {}\n",
    );
    let found = engine_clippy_violations(&crate::inventory::workspace_crates(root.path()));
    let required = "required: no allow or expect of clippy::disallowed_methods";
    assert_findings(
        root.path(),
        &found,
        &[
            (
                &format!("{engine}/benches/bench.rs:1:"),
                &[
                    required,
                    "found: `#[cfg_attr(test, allow(clippy::disallowed_methods))]`",
                ],
            ),
            (
                &format!("{engine}/benches/bench.rs:3:"),
                &[required, "found: `#[allow(clippy::all)]`"],
            ),
            (
                &format!("{engine}/examples/example.rs:3:"),
                &[required, "clippy::style"],
            ),
            (
                &format!("{engine}/src/lib.rs:2:"),
                &[required, "#![expect(clippy::disallowed_methods"],
            ),
            (
                &format!("{engine}/tests/it/main.rs:4:"),
                &[required, "found: `#[expect(`"],
            ),
        ],
    );
}

#[test]
fn the_engine_clippy_tomls_pass() {
    let found = engine_clippy_violations(&crate::inventory::workspace_crates(&workspace_root()));
    assert!(found.is_empty(), "{}", found.join("\n"));
    let clean = clean_root();
    let found = engine_clippy_violations(&crate::inventory::workspace_crates(clean.path()));
    assert!(
        found.is_empty(),
        "the fixture every failure case starts from passes: {found:#?}"
    );
}
