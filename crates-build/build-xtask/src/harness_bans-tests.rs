//! Fixtures for executor and product isolation.

use std::fs;
use std::path::{Path, PathBuf};

use super::*;
use crate::product::test_support::write_crate_at;

fn fake_root() -> tempfile::TempDir {
    tempfile::TempDir::new().expect("tempdir")
}

fn harness_dir(root: &Path) -> PathBuf {
    root.join(crate::inventory::Family::Harness.dir())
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
    assert!(manifest_bans(&crate::inventory::workspace_crates(root.path())).is_empty());
    std::fs::create_dir_all(harness_dir(root.path())).expect("harness dir creates");
    assert!(manifest_bans(&crate::inventory::workspace_crates(root.path())).is_empty());
}

#[test]
fn tokio_as_a_normal_dependency_is_reported() {
    let root = fake_root();
    write_crate(
        &harness_dir(root.path()).join("harness-runner"),
        "[dependencies]\ntokio = { workspace = true, features = [\"rt\"] }\n",
    );
    let violations = manifest_bans(&crate::inventory::workspace_crates(root.path()));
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
    assert!(manifest_bans(&crate::inventory::workspace_crates(root.path())).is_empty());
}

#[test]
fn a_renamed_tokio_util_in_a_target_table_is_reported() {
    let root = fake_root();
    write_crate(
        &harness_dir(root.path()).join("harness-plugin-loader"),
        "[target.'cfg(windows)'.dependencies]\ntu = { package = \"tokio-util\", version = \"0.7\" }\n",
    );
    let violations = manifest_bans(&crate::inventory::workspace_crates(root.path()));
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
    let violations = crate::inventory::workspace_crates(root.path()).violations;
    assert_eq!(violations.len(), 1);
    assert!(violations[0].contains("unparseable"));
}

#[test]
fn new_harness_members_are_checked_inside_containers() {
    let root = fake_root();
    write_crate(
        &harness_dir(root.path()).join("nested/new"),
        "[dependencies]\ntokio='1'",
    );
    assert_eq!(
        manifest_bans(&crate::inventory::workspace_crates(root.path())).len(),
        1
    );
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
        ("crates-plugin-runtime/helper", "helper"),
        ("crates/runvil-journal", JOURNAL),
        ("crates/runvil-scheduler", SCHEDULER),
    ] {
        write_crate_at(root, path, name, deps);
    }
    let violations = manifest_bans(&crate::inventory::workspace_crates(root));
    assert_eq!(violations.len(), 8, "{violations:?}");
    for name in [JOURNAL_ADAPTER, JOURNAL, SCHEDULER, "helper"] {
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
    let violations = manifest_bans(&crate::inventory::workspace_crates(root));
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
    ] {
        write_crate_at(root, path, package, deps);
        let src = root.join(path).join("src");
        fs::create_dir_all(&src).expect("src");
        fs::write(src.join("lib.rs"), "").expect("lib");
    }
    let violations = resolved_family_graph_bans(&crate::inventory::workspace_crates(root));
    assert_eq!(violations.len(), 7, "{violations:?}");
    for (package, deps) in [
        (JOURNAL, &["tokio"][..]),
        (SCHEDULER, &["tokio-util", "runvil-types"][..]),
        (JOURNAL_ADAPTER, &["tokio"][..]),
        ("harness-runner", &[JOURNAL_ADAPTER, JOURNAL, "tokio"][..]),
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
fn unfamiliar_members_are_checked_through_bridges_with_isolated_features() {
    let tmp = fake_root();
    let root = tmp.path();
    fs::write(root.join("Cargo.toml"),"[workspace]\nresolver='3'\nmembers=['crates-engine/*','crates-host/*','crates-harness/*','crates-plugin-runtime/*','bridge','tokio']\n[workspace.dependencies]\nvia={package='bridge',path='bridge'}").expect("workspace");
    for (path, name, deps) in [
        ("crates-engine/new", "new-engine", ""),
        ("crates-host/new", "new-service", ""),
        ("tokio", "tokio", ""),
        (
            "crates-plugin-runtime/helper",
            "helper",
            "[target.'cfg(unix)'.build-dependencies]\nvia={workspace=true,optional=true,features=['new-service','new-engine']}\n[dev-dependencies]\ntokio={path='../../tokio'}",
        ),
        (
            "crates-plugin-runtime/host-plugins",
            "host-plugins",
            "[dependencies]\nhelper={path='../helper'}",
        ),
        (
            "bridge",
            "bridge",
            "[dependencies]\nnew-engine={path='../crates-engine/new',optional=true}\nnew-service={path='../crates-host/new',optional=true}",
        ),
        (
            "crates-host/client",
            "client",
            "[build-dependencies]\nbridge={path='../../bridge',features=['new-engine']}",
        ),
        (
            "crates-harness/runner",
            "runner",
            "[dependencies]\nbridge={path='../../bridge',features=['new-service']}",
        ),
        (
            "crates-harness/clean",
            "clean",
            "[dependencies]\nbridge={path='../../bridge'}",
        ),
    ] {
        write_crate_at(root, path, name, deps);
        let src = root.join(path).join("src");
        fs::create_dir_all(&src).expect("source directory");
        fs::write(src.join("lib.rs"), "").expect("source");
    }
    let issues = resolved_family_graph_bans(&crate::inventory::workspace_crates(root));
    assert_eq!(issues.len(), 4, "{issues:?}");
    for dep in ["new-engine", "new-service"] {
        assert!(
            issues
                .iter()
                .any(|s| s.starts_with("helper:") && s.ends_with(&format!("`{dep}`"))),
            "{issues:?}"
        );
    }
    assert!(
        issues
            .iter()
            .any(|s| s.starts_with("runner:") && s.ends_with("`new-service`"))
    );
    assert!(
        issues
            .iter()
            .any(|s| s.starts_with("client:") && s.ends_with("`new-engine`"))
    );
}

#[test]
fn standalone_search_requires_resources_but_rejects_indirect_plugin_loading() {
    let tmp = fake_root();
    let root = tmp.path();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nresolver='3'\nmembers=['crates-host/*','crates-plugin-runtime/*','bridge']",
    )
    .unwrap();
    for (path, name, deps) in [
        ("crates-plugin-runtime/host-resources", "host-resources", ""),
        (
            "crates-plugin-runtime/host-plugin-loader",
            "host-plugin-loader",
            "",
        ),
        (
            "crates-plugin-runtime/host-plugins",
            "host-plugins",
            "[dependencies]\nhost-plugin-loader={path='../host-plugin-loader'}",
        ),
        (
            "bridge",
            "bridge",
            "[dependencies]\nhost-plugins={path='../crates-plugin-runtime/host-plugins'}",
        ),
        (
            "crates-host/host-client",
            "host-client",
            "[dependencies]\nhost-resources={path='../../crates-plugin-runtime/host-resources'}\n\
             [dev-dependencies]\nbridge={path='../../bridge'}",
        ),
    ] {
        write_crate_at(root, path, name, deps);
        let src = root.join(path).join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("lib.rs"), "").unwrap();
    }
    let check = || resolved_family_graph_bans(&crate::inventory::workspace_crates(root));
    assert_eq!(check(), Vec::<String>::new());

    write_crate_at(
        root,
        "crates-host/host-client",
        "host-client",
        "[build-dependencies]\nbridge={path='../../bridge'}",
    );
    let issues = check();
    assert_eq!(issues.len(), 3, "{issues:?}");
    assert!(issues.iter().any(|s| s.contains("requires host-resources")));
    for name in ["host-plugins", "host-plugin-loader"] {
        assert!(issues.iter().any(|s| s.ends_with(&format!("`{name}`"))));
    }
}

#[test]
fn a_failed_runtime_graph_is_a_finding() {
    let tmp = fake_root();
    let root = tmp.path();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers=['crates-plugin-runtime/*']",
    )
    .expect("workspace");
    write_crate_at(root, "crates-plugin-runtime/helper", "helper", "");
    // Missing library target makes the manifest readable but unresolvable.
    let issues = resolved_family_graph_bans(&crate::inventory::workspace_crates(root));
    assert_eq!(issues.len(), 1, "{issues:?}");
    assert!(
        issues[0].starts_with("helper: cargo tree failed:"),
        "{issues:?}"
    );
}
