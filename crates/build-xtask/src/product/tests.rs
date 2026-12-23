//! Directory-classified product-boundary fixtures across `crates-engine/`,
//! `crates-harness/`, `crates-client/`, `crates-speech/`, and `crates/`.

use std::path::Path;

use super::test_support::{workspace_root, write_crate, write_crate_at};
use super::*;

#[test]
fn workspace_respects_the_product_boundary() {
    let violations = product_boundary_violations(&workspace_root());
    assert!(
        violations.is_empty(),
        "product-boundary violations:\n{}",
        violations.join("\n")
    );
}

#[test]
fn outside_crate_may_depend_on_engine_only_through_public_crates() {
    let root = tempfile::TempDir::new().expect("tempdir");
    write_crate(
        root.path(),
        "outside-tool",
        "outside-tool",
        "[dependencies]\nrunvil-lua = { path = \"../../crates-engine/runvil-lua\" }\n\
         runvil-engine = { path = \"../../crates-engine/runvil-engine\" }\n",
    );
    write_crate_at(root.path(), "crates-engine/runvil-lua", "runvil-lua", "");
    write_crate_at(
        root.path(),
        "crates-engine/runvil-engine",
        "runvil-engine",
        "",
    );
    let violations = product_boundary_violations(root.path());
    assert_eq!(violations.len(), 1, "{violations:?}");
    assert!(
        violations[0].contains("outside-tool") && violations[0].contains("runvil-lua"),
        "{violations:?}"
    );
}

#[test]
fn engine_crate_depending_on_harness_or_client_is_reported() {
    let root = tempfile::TempDir::new().expect("tempdir");
    write_crate_at(root.path(), "crates-harness/runvil", "runvil", "");
    write_crate_at(
        root.path(),
        "crates-client/runvil-client",
        "runvil-client",
        "",
    );
    write_crate_at(
        root.path(),
        "crates-engine/runvil-engine",
        "runvil-engine",
        "[dependencies]\nrunvil = { path = \"../../crates-harness/runvil\" }\n\
         runvil-client = { path = \"../../crates-client/runvil-client\" }\n",
    );
    let violations = product_boundary_violations(root.path());
    assert_eq!(violations.len(), 2, "{violations:?}");
}

#[test]
fn harness_crate_may_depend_on_engine_facade_and_dev_depend_on_harness_client() {
    let root = tempfile::TempDir::new().expect("tempdir");
    write_crate_at(
        root.path(),
        "crates-engine/runvil-engine",
        "runvil-engine",
        "",
    );
    write_crate_at(
        root.path(),
        "crates-client/harness-client",
        "harness-client",
        "",
    );
    write_crate_at(
        root.path(),
        "crates-harness/runvil",
        "runvil",
        "[dependencies]\nrunvil-engine = { path = \"../../crates-engine/runvil-engine\" }\n\
         [dev-dependencies]\nharness-client = { path = \"../../crates-client/harness-client\" }\n",
    );
    let violations = product_boundary_violations(root.path());
    assert!(violations.is_empty(), "{violations:?}");
}

#[test]
fn harness_crate_normally_depending_on_client_is_reported() {
    let root = tempfile::TempDir::new().expect("tempdir");
    write_crate_at(
        root.path(),
        "crates-client/harness-client",
        "harness-client",
        "",
    );
    write_crate_at(
        root.path(),
        "crates-harness/harness-runner",
        "harness-runner",
        "[dependencies]\nharness-client = { path = \"../../crates-client/harness-client\" }\n",
    );
    let violations = product_boundary_violations(root.path());
    assert_eq!(violations.len(), 1, "{violations:?}");
    assert!(violations[0].contains("harness-client"), "{violations:?}");
}

#[test]
fn outside_crate_reaching_past_runvil_into_harness_is_reported() {
    let root = tempfile::TempDir::new().expect("tempdir");
    write_crate_at(
        root.path(),
        "crates-harness/harness-runner",
        "harness-runner",
        "",
    );
    write_crate_at(
        root.path(),
        "crates-client/harness-client",
        "harness-client",
        "[dependencies]\nharness-runner = { path = \"../../crates-harness/harness-runner\" }\n",
    );
    let violations = product_boundary_violations(root.path());
    assert_eq!(violations.len(), 1, "{violations:?}");
    assert!(
        violations[0].contains("only through runvil"),
        "{violations:?}"
    );
}

#[test]
fn plugin_crate_may_depend_only_on_runvil_plugin_and_runvil_types() {
    let root = tempfile::TempDir::new().expect("tempdir");
    write_crate_at(
        root.path(),
        "crates-engine/runvil-plugin",
        "runvil-plugin",
        "",
    );
    write_crate(root.path(), "runvil-types", "runvil-types", "");
    write_crate_at(root.path(), "crates-harness/runvil", "runvil", "");
    write_crate(
        root.path(),
        "plugin-mcp",
        "plugin-mcp",
        "[dependencies]\nrunvil-plugin = { path = \"../../crates-engine/runvil-plugin\" }\n\
         runvil-types = { path = \"../runvil-types\" }\n\
         runvil = { path = \"../../crates-harness/runvil\" }\n",
    );
    let violations = product_boundary_violations(root.path());
    assert_eq!(violations.len(), 1, "{violations:?}");
    assert!(
        violations[0].contains("plugin-mcp depends on runvil"),
        "{violations:?}"
    );
}

#[test]
fn plugin_crate_may_dev_depend_on_runvil_facade() {
    let root = tempfile::TempDir::new().expect("tempdir");
    write_crate_at(root.path(), "crates-harness/runvil", "runvil", "");
    write_crate(
        root.path(),
        "plugin-lexical",
        "plugin-lexical",
        "[dev-dependencies]\nrunvil = { path = \"../../crates-harness/runvil\" }\n",
    );
    let violations = product_boundary_violations(root.path());
    assert!(violations.is_empty(), "{violations:?}");
}

#[test]
fn shared_runvil_types_must_not_depend_on_workspace_crates() {
    let root = tempfile::TempDir::new().expect("tempdir");
    write_crate_at(root.path(), "crates-engine/runvil-vfs", "runvil-vfs", "");
    write_crate(
        root.path(),
        "runvil-types",
        "runvil-types",
        "[dependencies]\nrunvil-vfs = { path = \"../../crates-engine/runvil-vfs\" }\n",
    );
    let violations = product_boundary_violations(root.path());
    assert_eq!(violations.len(), 1, "{violations:?}");
}

#[test]
fn speech_and_client_share_types_without_depending_on_each_other() {
    let root = tempfile::TempDir::new().expect("tempdir");
    write_crate(root.path(), "runvil-types", "runvil-types", "");
    write_crate_at(
        root.path(),
        "crates-speech/runvil-speech",
        "runvil-speech",
        "[dependencies]\nrunvil-types.workspace = true\nrunvil-client.workspace = true\n",
    );
    write_crate_at(
        root.path(),
        "crates-client/runvil-client",
        "runvil-client",
        "[dependencies]\nrunvil-types.workspace = true\nrunvil-speech.workspace = true\n",
    );
    let violations = product_boundary_violations(root.path());
    assert_eq!(violations.len(), 2, "{violations:?}");
    assert!(
        violations
            .iter()
            .any(|v| v.starts_with("runvil-speech depends on runvil-client:"))
    );
    assert!(
        violations
            .iter()
            .any(|v| v.starts_with("runvil-client depends on runvil-speech:"))
    );
}

#[test]
fn family_classification_follows_directory_and_prefix_rules() {
    assert_eq!(
        family(Path::new("crates-engine/runvil-runtime"), "runvil-runtime"),
        Family::Engine
    );
    assert_eq!(
        family(Path::new("crates-harness/runvil"), "runvil"),
        Family::Harness
    );
    assert_eq!(
        family(Path::new("crates-client/runvil-client"), "runvil-client"),
        Family::Client
    );
    assert_eq!(
        family(Path::new("crates/runvil-types"), "runvil-types"),
        Family::Shared
    );
    assert_eq!(
        family(Path::new("crates/plugin-mcp"), "plugin-mcp"),
        Family::Plugin
    );
    assert_eq!(
        family(Path::new("crates/build-xtask"), "build-xtask"),
        Family::Build
    );
    assert_eq!(
        family(Path::new("crates/misc"), "misc"),
        Family::Unaffiliated
    );
}
