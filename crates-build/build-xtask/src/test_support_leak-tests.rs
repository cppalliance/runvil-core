//! Fixtures for `test-support` leaks through dependencies and feature forwarding.

use super::*;
use crate::product::test_support::write_crate_at;

fn engine_root() -> tempfile::TempDir {
    let root = tempfile::TempDir::new().expect("tempdir");
    for name in ["runvil-runtime", "runvil-engine-types", "runvil-lua"] {
        write_crate_at(
            root.path(),
            &format!("crates-engine/{name}"),
            name,
            "[features]\ntest-support = []\n",
        );
    }
    root
}

fn guarded_root() -> tempfile::TempDir {
    let root = engine_root();
    write_crate_at(
        root.path(),
        "crates-harness/harness-runner",
        "harness-runner",
        "[features]\ntest-support = []\n",
    );
    root
}

#[test]
fn a_dependencies_table_enabling_an_engine_test_support_feature_is_reported() {
    let root = engine_root();
    write_crate_at(
        root.path(),
        "crates-harness/harness-plugins",
        "harness-plugins",
        "[dependencies]\n\
         runvil-runtime = { workspace = true, features = [\"test-support\"] }\n",
    );
    let violations = test_support_leak_violations(&crate::inventory::workspace_crates(root.path()));
    assert_eq!(violations.len(), 1, "{violations:?}");
    assert!(
        violations[0].contains("[dependencies]")
            && violations[0].contains("runvil-runtime/test-support")
            && violations[0].contains("plugins"),
        "the leak names the table, the feature, and the consuming crate: {violations:?}"
    );
}

#[test]
fn a_dev_dependencies_table_enabling_an_engine_test_support_feature_passes() {
    let root = engine_root();
    write_crate_at(
        root.path(),
        "crates-harness/harness-plugins",
        "harness-plugins",
        "[dependencies]\nrunvil-runtime = { workspace = true }\n\
         [dev-dependencies]\n\
         runvil-runtime = { workspace = true, features = [\"test-support\"] }\n\
         [target.'cfg(unix)'.dev-dependencies]\n\
         runvil-lua = { workspace = true, features = [\"test-support\"] }\n",
    );
    let violations = test_support_leak_violations(&crate::inventory::workspace_crates(root.path()));
    assert!(
        violations.is_empty(),
        "dev-dependencies may enable test-support: {violations:?}"
    );
}

#[test]
fn build_and_target_tables_are_scanned_renames_resolved_and_non_engine_features_ignored() {
    let root = engine_root();
    write_crate_at(
        root.path(),
        "crates-harness/harness-runner",
        "harness-runner",
        "[build-dependencies]\n\
         rt = { package = \"runvil-runtime\", features = [\"test-support\"] }\n\
         [target.'cfg(windows)'.dependencies]\n\
         runvil-lua = { workspace = true, features = [\"serialize\", \"test-support\"] }\n\
         [dependencies]\n\
         runvil-engine-types = { workspace = true, features = [\"serde\"] }\n\
         harness-plugins = { workspace = true, features = [\"test-support\"] }\n",
    );
    let violations = test_support_leak_violations(&crate::inventory::workspace_crates(root.path()));
    assert_eq!(violations.len(), 2, "{violations:?}");
    assert!(
        violations.iter().any(
            |v| v.contains("[build-dependencies]") && v.contains("runvil-runtime/test-support")
        ),
        "the renamed build-dependency is reported by package name: {violations:?}"
    );
    assert!(
        violations
            .iter()
            .any(|v| v.contains("cfg(windows)") && v.contains("runvil-lua/test-support")),
        "the target-specific entry is reported: {violations:?}"
    );
}

#[test]
fn a_workspace_dependencies_entry_enabling_an_engine_test_support_feature_is_reported() {
    let root = engine_root();
    std::fs::write(
        root.path().join("Cargo.toml"),
        "[workspace]\nmembers = []\n[workspace.dependencies]\n\
         runvil-runtime = { path = \"crates-engine/runvil-runtime\", features = [\"test-support\"] }\n\
         runvil-lua = { path = \"crates-engine/runvil-lua\" }\n",
    )
    .expect("the root manifest writes");
    let violations = test_support_leak_violations(&crate::inventory::workspace_crates(root.path()));
    assert_eq!(violations.len(), 1, "{violations:?}");
    assert!(
        violations[0].contains("[workspace.dependencies]")
            && violations[0].contains("runvil-runtime/test-support"),
        "the inherited entry is reported against the root manifest: {violations:?}"
    );
}

#[test]
fn a_features_value_enabling_an_engine_test_support_feature_is_reported() {
    let root = engine_root();
    std::fs::write(
        root.path().join("Cargo.toml"),
        "[workspace.dependencies]\nrt-types = { package = 'runvil-engine-types', version = '1' }",
    )
    .expect("workspace rename");
    write_crate_at(
        root.path(),
        "crates/outside-tool",
        "outside-tool",
        "[dependencies]\n\
         runvil-runtime = { workspace = true }\n\
         rt-types = { workspace = true, optional = true }\n\
         runvil-lua = { workspace = true, optional = true }\n\
         harness-plugins = { workspace = true }\n\
         [features]\n\
         default = [\"runvil-runtime/test-support\"]\n\
         types = [\"rt-types?/test-support\"]\n\
         fixtures = [\"dep:runvil-lua\", \"harness-plugins/test-support\", \"runvil-lua/serialize\"]\n",
    );
    let violations = test_support_leak_violations(&crate::inventory::workspace_crates(root.path()));
    assert_eq!(violations.len(), 2, "{violations:?}");
    assert!(
        violations.iter().any(|v| v.contains("[features] default")
            && v.contains("runvil-runtime/test-support")
            && v.contains("outside-tool")),
        "the plain dependency-feature reference names the feature, the Engine crate, and the consuming crate: {violations:?}"
    );
    assert!(
        violations
            .iter()
            .any(|v| v.contains("[features] types")
                && v.contains("runvil-engine-types/test-support")),
        "the weak `?/` reference resolves its `package` rename: {violations:?}"
    );
}

#[test]
fn an_engine_crate_forwarding_its_own_test_support_feature_passes() {
    let root = engine_root();
    write_crate_at(
        root.path(),
        "crates-engine/runvil-runtime",
        "runvil-runtime",
        "[dependencies]\nrunvil-lua = { workspace = true }\n\
         [features]\ntest-support = [\"runvil-lua/test-support\"]\n\
         other = [\"runvil-lua/serialize\"]\n",
    );
    let violations = test_support_leak_violations(&crate::inventory::workspace_crates(root.path()));
    assert!(
        violations.is_empty(),
        "an Engine crate's own test-support forwarding is gated by the guarded feature: {violations:?}"
    );
}

#[test]
fn the_facade_forwarding_the_engine_test_support_feature_passes() {
    let root = engine_root();
    write_crate_at(
        root.path(),
        "crates-engine/runvil-engine",
        "runvil-engine",
        "[dependencies]\nrunvil-runtime = { workspace = true }\n\
         [features]\ntest-support = [\"runvil-runtime/test-support\"]\n",
    );
    let violations = test_support_leak_violations(&crate::inventory::workspace_crates(root.path()));
    assert!(
        violations.is_empty(),
        "the facade is an Engine crate, so forwarding its own test-support is gated: {violations:?}"
    );
}

#[test]
fn an_engine_crate_enabling_a_sibling_test_support_feature_outside_dev_is_reported() {
    let root = engine_root();
    write_crate_at(
        root.path(),
        "crates-engine/runvil-runtime",
        "runvil-runtime",
        "[dependencies]\nrunvil-lua = { workspace = true, features = [\"test-support\"] }\n\
         [features]\ntest-support = []\n",
    );
    let violations = test_support_leak_violations(&crate::inventory::workspace_crates(root.path()));
    assert_eq!(violations.len(), 1, "{violations:?}");
    assert!(
        violations[0].contains("runvil-lua/test-support"),
        "{violations:?}"
    );
}

#[test]
fn a_dependencies_table_enabling_a_harness_test_support_feature_is_reported() {
    let root = guarded_root();
    write_crate_at(
        root.path(),
        "crates-harness/harness-plugins",
        "harness-plugins",
        "[dependencies]\n\
         harness-runner = { workspace = true, features = [\"test-support\"] }\n",
    );
    let violations = test_support_leak_violations(&crate::inventory::workspace_crates(root.path()));
    assert_eq!(violations.len(), 1, "{violations:?}");
    assert!(
        violations[0].contains("[dependencies]")
            && violations[0].contains("harness-runner/test-support")
            && violations[0].contains("plugins"),
        "the leak names the table, the feature, and the consuming crate: {violations:?}"
    );
}

#[test]
fn a_dev_dependencies_table_enabling_a_harness_test_support_feature_passes() {
    let root = guarded_root();
    write_crate_at(
        root.path(),
        "crates-harness/harness-plugins",
        "harness-plugins",
        "[dependencies]\nharness-runner = { workspace = true }\n\
         [dev-dependencies]\n\
         harness-runner = { workspace = true, features = [\"test-support\"] }\n",
    );
    let violations = test_support_leak_violations(&crate::inventory::workspace_crates(root.path()));
    assert!(
        violations.is_empty(),
        "dev-dependencies may enable a Harness crate's test-support: {violations:?}"
    );
}

#[test]
fn a_harness_crate_forwarding_its_own_test_support_feature_passes() {
    let root = guarded_root();
    write_crate_at(
        root.path(),
        "crates-harness/harness-sessions",
        "harness-sessions",
        "[dependencies]\nharness-runner = { workspace = true }\n\
         [features]\ntest-support = [\"harness-runner/test-support\"]\n",
    );
    let violations = test_support_leak_violations(&crate::inventory::workspace_crates(root.path()));
    assert!(
        violations.is_empty(),
        "a Harness crate's own test-support forwarding a Harness sibling's is gated: {violations:?}"
    );
}

#[test]
fn a_harness_crate_default_feature_enabling_a_sibling_test_support_is_reported() {
    let root = guarded_root();
    write_crate_at(
        root.path(),
        "crates-harness/harness-plugins",
        "harness-plugins",
        "[dependencies]\nharness-runner = { workspace = true }\n\
         [features]\ndefault = [\"harness-runner/test-support\"]\n\
         test-support = [\"harness-runner/test-support\"]\n",
    );
    let violations = test_support_leak_violations(&crate::inventory::workspace_crates(root.path()));
    assert_eq!(violations.len(), 1, "{violations:?}");
    assert!(
        violations[0].contains("[features] default")
            && violations[0].contains("harness-runner/test-support")
            && violations[0].contains("plugins"),
        "only a crate's own test-support feature is exempt when forwarding a sibling's: {violations:?}"
    );
}

#[test]
fn a_test_support_feature_forwarding_into_the_other_family_is_reported() {
    let root = guarded_root();
    write_crate_at(
        root.path(),
        "crates-harness/harness-plugins",
        "harness-plugins",
        "[dependencies]\nrunvil-lua = { workspace = true }\n\
         [features]\ntest-support = [\"runvil-lua/test-support\"]\n",
    );
    write_crate_at(
        root.path(),
        "crates-engine/runvil-runtime",
        "runvil-runtime",
        "[dependencies]\nharness-runner = { workspace = true }\n\
         [features]\ntest-support = [\"harness-runner/test-support\"]\n",
    );
    let violations = test_support_leak_violations(&crate::inventory::workspace_crates(root.path()));
    assert_eq!(violations.len(), 2, "{violations:?}");
    assert!(
        violations
            .iter()
            .any(|v| v.contains("plugins") && v.contains("runvil-lua/test-support")),
        "a Harness crate forwarding an Engine crate's test-support is reported: {violations:?}"
    );
    assert!(
        violations
            .iter()
            .any(|v| v.contains("runtime") && v.contains("harness-runner/test-support")),
        "an Engine crate forwarding a Harness crate's test-support is reported: {violations:?}"
    );
}
