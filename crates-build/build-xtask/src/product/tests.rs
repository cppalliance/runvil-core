//! Directory-classified product-boundary fixtures.

use std::fs;
use std::path::Path;

use super::test_support::{workspace_root, write_contract, write_crate, write_crate_at};
use super::*;

#[test]
fn names_and_prefixes_cannot_grant_private_access() {
    let temp = tempfile::TempDir::new().expect("tempdir");
    let root = temp.path();
    write_crate_at(
        root,
        "crates-engine/nested/runvil-engine",
        "runvil-engine",
        "",
    );
    write_crate_at(root, "crates-plugin-runtime/other", "host-plugins", "");
    write_crate(root, SCHEDULER, SCHEDULER, "");
    write_crate(
        root,
        "build-tool",
        "build-tool",
        "[dependencies]\nrunvil-engine='1'",
    );
    write_crate_at(
        root,
        "crates-harness/other",
        "harness-runner",
        "[dependencies]\nhost-plugins='1'\nrunvil-scheduler='1'",
    );
    assert_edges(
        root,
        &[
            "build-tool depends on runvil-engine:",
            "harness-runner depends on host-plugins:",
            "harness-runner depends on runvil-scheduler:",
        ],
    );
}

#[test]
fn workspace_respects_the_product_boundary() {
    let violations =
        product_boundary_violations(&crate::inventory::workspace_crates(&workspace_root()));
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
        "[dependencies]\nspeech-engine.workspace = true\nhost-client.workspace = true",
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
    let violations = product_boundary_violations(&crate::inventory::workspace_crates(root));
    assert_eq!(violations.len(), 3, "{violations:?}");
    for message in ["independently", "application", "facade"] {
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
    let violations = product_boundary_violations(&crate::inventory::workspace_crates(root.path()));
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
    let violations = product_boundary_violations(&crate::inventory::workspace_crates(root.path()));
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
    let violations = product_boundary_violations(&crate::inventory::workspace_crates(root.path()));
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
    let violations = product_boundary_violations(&crate::inventory::workspace_crates(root.path()));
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
    let violations = product_boundary_violations(&crate::inventory::workspace_crates(root.path()));
    assert_eq!(violations.len(), 1, "{violations:?}");
    assert!(
        violations[0].contains("only through runvil-harness"),
        "{violations:?}"
    );
}

fn assert_edges(root: &Path, expected: &[&str]) {
    let violations = product_boundary_violations(&crate::inventory::workspace_crates(root));
    assert_eq!(violations.len(), expected.len(), "{violations:?}");
    for edge in expected {
        assert!(
            violations.iter().any(|v| v.starts_with(edge)),
            "{violations:?}"
        );
    }
}

#[test]
fn only_the_adapter_uses_the_journal_within_the_harness() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let root = dir.path();
    write_crate_at(root, "crates-engine/runvil-engine", "runvil-engine", "");
    write_crate_at(root, "crates-host/runvil-host", HOST_FACADE, "");
    write_crate(root, "runvil-types", "runvil-types", "");
    write_crate_at(
        root,
        "crates-harness/harness-runner",
        "harness-runner",
        "[dependencies]\nrunvil-journal.workspace = true\n\
         [target.'cfg(windows)'.build-dependencies]\n\
         archive = { package = 'runvil-harness-journal', version = '1' }",
    );
    write_crate_at(
        root,
        "crates-harness/runvil-harness",
        HARNESS_FACADE,
        "[dependencies]\nrunvil-harness-journal.workspace = true\n\
         [dev-dependencies]\nrunvil-journal.workspace = true",
    );
    write_crate_at(
        root,
        "crates-harness/runvil-harness-journal",
        JOURNAL_ADAPTER,
        "[dependencies]\nrunvil-harness.workspace = true\nrunvil-types.workspace = true\n\
         storage = { package = 'journal-storage', version = '1' }\n\
         runvil-journal.workspace = true\nharness-runner.workspace = true\n\
         [dev-dependencies]\nrunvil-host.workspace = true",
    );
    write_crate(
        root,
        JOURNAL,
        JOURNAL,
        "[dependencies]\njournal-storage.workspace = true\n\
         prompt = { package = 'runvil-harness', version = '1', optional = true }\n\
         [build-dependencies]\nrunvil-engine.workspace = true\nrunvil-types.workspace = true\n\
         [target.'cfg(unix)'.dev-dependencies]\nrunvil-harness-journal.workspace = true",
    );
    write_crate(
        root,
        "outside-tool",
        "outside-tool",
        "[dependencies]\nrunvil-journal.workspace = true\nrunvil-harness-journal.workspace = true\n\
         journal-storage.workspace = true",
    );
    assert_edges(
        root,
        &[
            "harness-runner depends on runvil-harness-journal:",
            "harness-runner depends on runvil-journal:",
            "runvil-harness depends on runvil-harness-journal:",
            "runvil-harness dev-depends on runvil-journal:",
            "runvil-harness-journal depends on harness-runner:",
            "runvil-harness-journal depends on journal-storage:",
            "runvil-journal depends on journal-storage:",
            "runvil-journal depends on runvil-engine:",
            "runvil-journal depends on runvil-types:",
            "runvil-journal depends on runvil-harness:",
            "runvil-journal dev-depends on runvil-harness-journal:",
            "outside-tool depends on journal-storage:",
        ],
    );
}

#[test]
fn scheduler_uses_only_futures_util_and_only_the_runner_imports_it_in_the_harness() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let root = dir.path();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace.dependencies]\njobs = { package = 'runvil-scheduler', version = '1' }\n\
         futures = { package = 'futures-util', version = '0.3' }",
    )
    .expect("workspace");
    let jobs = "[dependencies]\njobs.workspace = true";
    write_crate_at(
        root,
        "crates-harness/harness-runner",
        "harness-runner",
        jobs,
    );
    write_crate_at(root, "crates-harness/runvil-harness", HARNESS_FACADE, jobs);
    write_crate_at(
        root,
        "crates-harness/runvil-harness-journal",
        JOURNAL_ADAPTER,
        jobs,
    );
    write_crate_at(root, "crates-engine/runvil-engine", "runvil-engine", jobs);
    write_crate(root, JOURNAL, JOURNAL, jobs);
    write_crate(root, "outside-tool", "outside-tool", jobs);
    write_crate(
        root,
        SCHEDULER,
        SCHEDULER,
        "[dependencies]\nfutures.workspace = true\nrunvil-engine.workspace = true\n\
         async = { package = 'tokio', version = '1', optional = true }\n\
         [target.'cfg(unix)'.build-dependencies]\nrunvil-journal.workspace = true\nserde = '1'\n\
         [dev-dependencies]\nrunvil-harness.workspace = true",
    );
    assert_edges(
        root,
        &[
            "runvil-harness depends on runvil-scheduler:",
            "runvil-harness-journal depends on runvil-scheduler:",
            "runvil-engine depends on runvil-scheduler:",
            "runvil-journal depends on runvil-scheduler:",
            "runvil-scheduler depends on runvil-engine:",
            "runvil-scheduler depends on runvil-journal:",
            "runvil-scheduler depends on tokio:",
            "runvil-scheduler depends on serde:",
            "runvil-scheduler dev-depends on runvil-harness:",
        ],
    );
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
    let violations = product_boundary_violations(&crate::inventory::workspace_crates(root.path()));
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
    let violations = product_boundary_violations(&crate::inventory::workspace_crates(root.path()));
    assert!(violations.is_empty(), "{violations:?}");
}

#[test]
fn new_contract_is_available_to_product_families_but_not_adapter_or_plugins() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let root = dir.path();
    write_crate(root, "runvil-types", "runvil-types", "");
    write_crate(root, "runvil-vfs", "runvil-vfs", "");
    write_contract(
        root,
        "rules",
        "[dependencies]\nrunvil-types.workspace = true",
    );
    write_contract(root, "runvil-context", "");
    write_contract(root, "runvil-prelude", "");
    write_crate(root, "runvil-help-pages", "runvil-help-pages", "");
    write_crate(
        root,
        "plugin-example",
        "plugin-example",
        "[dependencies]\nrunvil-prelude='1'\n[dev-dependencies]\nrunvil-context='1'\nrules='1'",
    );
    write_crate_at(
        root,
        "crates-engine/new",
        "new",
        "[target.'cfg(unix)'.build-dependencies]\nhelp = { package = 'runvil-help-pages', version = '1', optional = true }",
    );
    let deps = "[dependencies]\nrunvil-context.workspace = true\nrules.workspace = true";
    for (path, package) in [
        ("crates-engine/runvil-lua", "runvil-lua"),
        ("crates-host/runvil-host", "runvil-host"),
        ("crates-plugin-runtime/helper", "helper"),
        ("crates-harness/harness-runner", "harness-runner"),
        ("crates-harness/runvil-harness-journal", JOURNAL_ADAPTER),
        ("crates/outside-host", "outside-host"),
    ] {
        write_crate_at(root, path, package, deps);
    }
    assert_edges(
        root,
        &[
            "new depends on runvil-help-pages:",
            "plugin-example dev-depends on rules:",
            "runvil-harness-journal depends on rules:",
        ],
    );
}

#[test]
fn contract_rejects_siblings_vfs_and_reverse_edges_even_in_tests() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let root = dir.path();
    write_contract(root, "runvil-tools", "");
    write_crate(root, "runvil-vfs", "runvil-vfs", "");
    fs::write(
        root.join("Cargo.toml"),
        "[workspace.dependencies]\nfiles = { package = 'runvil-vfs', version = '1' }",
    )
    .expect("aliases");
    write_contract(
        root,
        "rules",
        "[dev-dependencies]\nrunvil-tools.workspace = true\n[target.'cfg(windows)'.build-dependencies]\nfiles = { workspace = true, optional = true }",
    );
    write_crate(
        root,
        "runvil-types",
        "runvil-types",
        "[dev-dependencies]\nrules.workspace = true",
    );
    assert_edges(
        root,
        &[
            "rules dev-depends on runvil-tools:",
            "rules depends on runvil-vfs:",
            "runvil-types dev-depends on rules:",
        ],
    );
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
    let violations = product_boundary_violations(&crate::inventory::workspace_crates(root.path()));
    assert_eq!(violations.len(), 1, "{violations:?}");
}

#[test]
fn plugin_runtime_shares_installation_but_keeps_helpers_and_loading_private() {
    let tmp = tempfile::TempDir::new().expect("tempdir");
    let root = tmp.path();
    let imports =
        "[dependencies]\nhost-plugins='1'\nhost-resources='1'\nhost-plugin-loader='1'\nhelper='1'";
    for (dir, name, deps) in [
        (
            "crates-plugin-runtime",
            "host-plugins",
            "[dependencies]\nhost-plugin-loader='1'\nhelper='1'",
        ),
        ("crates-plugin-runtime", "host-plugin-loader", ""),
        ("crates-plugin-runtime", "host-resources", ""),
        (
            "crates-plugin-runtime",
            "helper",
            "[target.'cfg(unix)'.build-dependencies]\nservice={package='new-service', version='1',optional=true}\n[dev-dependencies]\nrunvil-engine='1'\nrunvil-harness='1'\nrunvil-help-pages='1'",
        ),
        ("crates-engine", "runvil-engine", ""),
        (
            "crates-host",
            "new-service",
            "[dependencies]\nrunvil-engine='1'\nrunvil-harness='1'",
        ),
        ("crates-host", "runvil-host", imports),
        ("crates-harness", "runvil-harness", imports),
        ("crates", "runvil-help-pages", ""),
        ("crates", "build-client", "[dependencies]\nhost-plugins='1'"),
    ] {
        write_crate_at(root, &format!("{dir}/{name}"), name, deps);
    }
    assert_edges(
        root,
        &[
            "helper depends on new-service:",
            "helper dev-depends on runvil-engine:",
            "helper dev-depends on runvil-harness:",
            "helper dev-depends on runvil-help-pages:",
            "new-service depends on runvil-engine:",
            "new-service depends on runvil-harness:",
            "runvil-host depends on helper:",
            "runvil-host depends on host-plugin-loader:",
            "runvil-harness depends on helper:",
            "runvil-harness depends on host-plugin-loader:",
            "runvil-harness depends on host-resources:",
            "build-client depends on host-plugins:",
        ],
    );
}

#[test]
fn abi_fixture_can_use_external_packages_only_in_tests() {
    let tmp = tempfile::TempDir::new().expect("tempdir");
    write_crate_at(
        tmp.path(),
        "crates-harness/harness-test-plugin",
        "harness-test-plugin",
        "[dependencies]\nserde='1'\n[build-dependencies]\ncc='1'\n[dev-dependencies]\ntokio='1'",
    );
    assert_edges(
        tmp.path(),
        &[
            "harness-test-plugin depends on serde:",
            "harness-test-plugin depends on cc:",
        ],
    );
}
