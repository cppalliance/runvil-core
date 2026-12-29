//! Directory-classified product-boundary fixtures across `crates-engine/`,
//! `crates-harness/`, `crates-host/`, and `crates/`.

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
fn speech_is_independent_in_both_directions() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let root = dir.path();
    write_crate_at(root, "crates-speech/speech-engine", "speech-engine", "");
    write_crate_at(
        root,
        "crates-speech/runvil-speech",
        "runvil-speech",
        "[dependencies]\nspeech-engine.workspace = true\nhost-client.workspace = true\n\
         [dev-dependencies]\nlegacy = { package = 'gateway-config', version = '1' }",
    );
    write_crate_at(
        root,
        "crates-host/host-client",
        "host-client",
        "[dependencies]\nrunvil-speech.workspace = true",
    );
    write_crate(
        root,
        "outside-tool",
        "outside-tool",
        "[dependencies]\nrunvil-speech.workspace = true\nspeech-engine.workspace = true",
    );
    let violations = product_boundary_violations(root);
    assert_eq!(violations.len(), 4, "{violations:?}");
    for message in ["gateway-config", "independently", "application", "facade"] {
        assert!(
            violations.iter().any(|v| v.contains(message)),
            "{violations:?}"
        );
    }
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
fn engine_crate_depending_on_harness_or_host_is_reported() {
    let root = tempfile::TempDir::new().expect("tempdir");
    write_crate_at(
        root.path(),
        "crates-harness/runvil-harness",
        "runvil-harness",
        "",
    );
    write_crate_at(root.path(), "crates-host/runvil-host", "runvil-host", "");
    write_crate_at(
        root.path(),
        "crates-engine/runvil-engine",
        "runvil-engine",
        "[dependencies]\nrunvil-harness = { path = \"../../crates-harness/runvil-harness\" }\n\
         runvil-host = { path = \"../../crates-host/runvil-host\" }\n",
    );
    let violations = product_boundary_violations(root.path());
    assert_eq!(violations.len(), 2, "{violations:?}");
}

#[test]
fn harness_crate_may_depend_on_engine_facade_and_dev_depend_on_runvil_host() {
    let root = tempfile::TempDir::new().expect("tempdir");
    write_crate_at(
        root.path(),
        "crates-engine/runvil-engine",
        "runvil-engine",
        "",
    );
    write_crate_at(root.path(), "crates-host/runvil-host", "runvil-host", "");
    write_crate_at(
        root.path(),
        "crates-harness/runvil-harness",
        "runvil-harness",
        "[dependencies]\nrunvil-engine = { path = \"../../crates-engine/runvil-engine\" }\n\
         [dev-dependencies]\nrunvil-host = { path = \"../../crates-host/runvil-host\" }\n",
    );
    let violations = product_boundary_violations(root.path());
    assert!(violations.is_empty(), "{violations:?}");
}

#[test]
fn harness_crate_normally_depending_on_runvil_host_is_reported() {
    let root = tempfile::TempDir::new().expect("tempdir");
    write_crate_at(root.path(), "crates-host/runvil-host", "runvil-host", "");
    write_crate_at(
        root.path(),
        "crates-harness/harness-runner",
        "harness-runner",
        "[dependencies]\nrunvil-host = { path = \"../../crates-host/runvil-host\" }\n",
    );
    let violations = product_boundary_violations(root.path());
    assert_eq!(violations.len(), 1, "{violations:?}");
    assert!(violations[0].contains("runvil-host"), "{violations:?}");
}

#[test]
fn outside_crate_reaching_past_runvil_harness_into_harness_is_reported() {
    let root = tempfile::TempDir::new().expect("tempdir");
    write_crate_at(
        root.path(),
        "crates-harness/harness-runner",
        "harness-runner",
        "",
    );
    write_crate(
        root.path(),
        "outside-tool",
        "outside-tool",
        "[dependencies]\nharness-runner = { path = \"../../crates-harness/harness-runner\" }\n",
    );
    let violations = product_boundary_violations(root.path());
    assert_eq!(violations.len(), 1, "{violations:?}");
    assert!(
        violations[0].contains("only through runvil-harness"),
        "{violations:?}"
    );
}

#[test]
fn journal_storage_is_private_and_independent_of_prompt_execution() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let root = dir.path();
    write_crate_at(root, "crates-engine/runvil-engine", "runvil-engine", "");
    write_crate_at(root, "crates-host/runvil-host", HOST_FACADE, "");
    write_crate_at(
        root,
        "crates-harness/harness-runner",
        "harness-runner",
        "[target.'cfg(windows)'.build-dependencies]\n\
         archive = { package = 'runvil-harness-journal', version = '1' }",
    );
    write_crate_at(
        root,
        "crates-harness/runvil-harness",
        HARNESS_FACADE,
        "[dependencies]\nrunvil-harness-journal.workspace = true",
    );
    write_crate_at(
        root,
        "crates-harness/runvil-harness-journal",
        JOURNAL_ADAPTER,
        "[dependencies]\njournal-storage.workspace = true\nrunvil-harness.workspace = true\n\
         runvil-journal.workspace = true\nharness-runner.workspace = true\n\
         [dev-dependencies]\nrunvil-host.workspace = true",
    );
    write_crate(
        root,
        STORAGE,
        STORAGE,
        "[build-dependencies]\nrunvil-engine.workspace = true",
    );
    write_crate(
        root,
        JOURNAL,
        JOURNAL,
        "[dependencies]\njournal-storage.workspace = true\n\
         prompt = { package = 'runvil-harness', version = '1', optional = true }\n\
         [target.'cfg(unix)'.dev-dependencies]\nrunvil-harness-journal.workspace = true",
    );
    write_crate(
        root,
        "outside-tool",
        "outside-tool",
        "[dependencies]\nrunvil-journal.workspace = true\nrunvil-harness-journal.workspace = true\n\
         journal-storage.workspace = true",
    );
    let violations = product_boundary_violations(root);
    let expected = [
        "harness-runner depends on runvil-harness-journal:",
        "runvil-harness depends on runvil-harness-journal:",
        "runvil-harness-journal depends on harness-runner:",
        "runvil-harness-journal depends on runvil-journal:",
        "journal-storage depends on runvil-engine:",
        "runvil-journal depends on runvil-harness:",
        "runvil-journal dev-depends on runvil-harness-journal:",
        "outside-tool depends on journal-storage:",
    ];
    assert_eq!(violations.len(), expected.len(), "{violations:?}");
    for edge in expected {
        assert!(
            violations.iter().any(|v| v.starts_with(edge)),
            "{violations:?}"
        );
    }
}

#[test]
fn plugin_crate_may_depend_only_on_runvil_plugin_and_runvil_types() {
    let root = tempfile::TempDir::new().expect("tempdir");
    write_crate(root.path(), "runvil-plugin", "runvil-plugin", "");
    write_crate(root.path(), "runvil-types", "runvil-types", "");
    write_crate_at(
        root.path(),
        "crates-harness/runvil-harness",
        "runvil-harness",
        "",
    );
    write_crate(
        root.path(),
        "plugin-mcp",
        "plugin-mcp",
        "[dependencies]\nrunvil-plugin = { path = \"../runvil-plugin\" }\n\
         runvil-types = { path = \"../runvil-types\" }\n\
         runvil-harness = { path = \"../../crates-harness/runvil-harness\" }\n",
    );
    let violations = product_boundary_violations(root.path());
    assert_eq!(violations.len(), 1, "{violations:?}");
    assert!(
        violations[0].contains("plugin-mcp depends on runvil-harness"),
        "{violations:?}"
    );
}

#[test]
fn plugin_crate_may_dev_depend_on_runvil_harness_facade() {
    let root = tempfile::TempDir::new().expect("tempdir");
    write_crate_at(
        root.path(),
        "crates-harness/runvil-harness",
        "runvil-harness",
        "",
    );
    write_crate(
        root.path(),
        "plugin-lexical",
        "plugin-lexical",
        "[dev-dependencies]\nrunvil-harness = { path = \"../../crates-harness/runvil-harness\" }\n",
    );
    let violations = product_boundary_violations(root.path());
    assert!(violations.is_empty(), "{violations:?}");
}

#[test]
fn context_and_tools_depend_only_on_types_and_are_usable_across_families() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let root = dir.path();
    write_crate(root, "runvil-types", "runvil-types", "");
    write_crate(root, "runvil-vfs", "runvil-vfs", "");
    for package in ["runvil-context", "runvil-tools"] {
        write_crate(
            root,
            package,
            package,
            "[dependencies]\nrunvil-types.workspace = true\nrunvil-vfs.workspace = true",
        );
    }
    let deps = "[dependencies]\nrunvil-context.workspace = true\nrunvil-tools.workspace = true";
    for (path, package) in [
        ("crates-engine/runvil-lua", "runvil-lua"),
        ("crates-host/runvil-host", "runvil-host"),
        ("crates-harness/harness-runner", "harness-runner"),
        ("crates-harness/runvil-harness-journal", JOURNAL_ADAPTER),
        ("crates/outside-host", "outside-host"),
    ] {
        write_crate_at(root, path, package, deps);
    }
    let violations = product_boundary_violations(root);
    assert_eq!(violations.len(), 3, "{violations:?}");
    for edge in [
        "runvil-context depends on runvil-vfs:",
        "runvil-tools depends on runvil-vfs:",
        "runvil-harness-journal depends on runvil-tools:",
    ] {
        assert!(
            violations.iter().any(|v| v.starts_with(edge)),
            "{violations:?}"
        );
    }
}

#[test]
fn context_cannot_depend_on_tools_or_be_imported_by_types_even_in_tests() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let root = dir.path();
    write_crate(root, "runvil-tools", "runvil-tools", "");
    write_crate(
        root,
        "runvil-context",
        "runvil-context",
        "[dev-dependencies]\nrunvil-tools.workspace = true",
    );
    write_crate(
        root,
        "runvil-types",
        "runvil-types",
        "[dev-dependencies]\nrunvil-context.workspace = true",
    );
    let violations = product_boundary_violations(root);
    assert_eq!(violations.len(), 2, "{violations:?}");
    assert!(violations[0].starts_with("runvil-context dev-depends on runvil-tools:"));
    assert!(violations[1].starts_with("runvil-types dev-depends on runvil-context:"));
}

#[test]
fn shared_runvil_types_must_not_depend_on_workspace_crates() {
    let root = tempfile::TempDir::new().expect("tempdir");
    write_crate(root.path(), "runvil-vfs", "runvil-vfs", "");
    write_crate(
        root.path(),
        "runvil-types",
        "runvil-types",
        "[dependencies]\nrunvil-vfs = { path = \"../runvil-vfs\" }\n",
    );
    let violations = product_boundary_violations(root.path());
    assert_eq!(violations.len(), 1, "{violations:?}");
}

#[test]
fn host_crate_must_not_depend_on_engine_or_harness_and_harness_uses_only_host_plugins() {
    let root = tempfile::TempDir::new().expect("tempdir");
    write_crate_at(
        root.path(),
        "crates-engine/runvil-engine",
        "runvil-engine",
        "",
    );
    write_crate_at(
        root.path(),
        "crates-host/host-resources",
        "host-resources",
        "",
    );
    write_crate_at(
        root.path(),
        "crates-host/host-plugins",
        "host-plugins",
        "[dependencies]\nrunvil-engine = { path = \"../../crates-engine/runvil-engine\" }\n",
    );
    write_crate_at(
        root.path(),
        "crates-harness/harness-runner",
        "harness-runner",
        "[dependencies]\nhost-resources = { path = \"../../crates-host/host-resources\" }\n",
    );
    let violations = product_boundary_violations(root.path());
    assert_eq!(violations.len(), 2, "{violations:?}");
}

#[test]
fn family_classification_follows_directory_and_prefix_rules() {
    assert_eq!(
        family(Path::new("crates-engine/runvil-runtime"), "runvil-runtime"),
        Family::Engine
    );
    assert_eq!(
        family(Path::new("crates-harness/runvil-harness"), "runvil-harness"),
        Family::Harness
    );
    assert_eq!(
        family(Path::new("crates-host/host-plugins"), "host-plugins"),
        Family::Host
    );
    assert_eq!(
        family(Path::new("crates-host/runvil-host"), "runvil-host"),
        Family::Host
    );
    assert_eq!(
        family(Path::new("crates/runvil-types"), "runvil-types"),
        Family::Shared
    );
    assert_eq!(
        family(Path::new("crates/runvil-vfs"), "runvil-vfs"),
        Family::Shared
    );
    assert_eq!(
        family(Path::new("crates/runvil-prelude"), "runvil-prelude"),
        Family::Contract
    );
    assert_eq!(
        family(Path::new("crates/runvil-plugin"), "runvil-plugin"),
        Family::Contract
    );
    assert_eq!(
        family(Path::new("crates/runvil-tools"), "runvil-tools"),
        Family::Contract
    );
    assert_eq!(
        family(Path::new("crates/runvil-context"), "runvil-context"),
        Family::Contract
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
