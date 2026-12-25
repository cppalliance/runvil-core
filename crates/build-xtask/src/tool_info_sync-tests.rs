use std::fs;
use std::path::{Path, PathBuf};

use super::tool_info_sync_violations;

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("build-xtask lives at <root>/crates/build-xtask")
        .to_path_buf()
}

#[test]
fn live_sibling_tool_info_sources_match_when_present() {
    let violations = tool_info_sync_violations(&workspace_root());
    assert!(
        violations.is_empty(),
        "ToolInfo sync violations:\n{}",
        violations.join("\n")
    );
}

#[test]
fn skips_cleanly_when_sibling_repositories_are_absent() {
    let temp = tempfile::TempDir::new().expect("tempdir");
    let harness = temp.path().join("runvil-harness");
    fs::create_dir_all(&harness).expect("creates harness dir");
    assert!(tool_info_sync_violations(&harness).is_empty());
}

#[test]
fn passes_when_both_sibling_files_match_and_reports_drift_when_they_differ() {
    let temp = tempfile::TempDir::new().expect("tempdir");
    let core = temp.path().join("runvil-core");
    let core_tool = core.join("crates/runvil-types/src/tool.rs");
    let plugin = temp
        .path()
        .join("runvil-plugin-api/crates/runvil-plugin-sdk/src/tool_info.rs");
    fs::create_dir_all(&core).expect("creates core dir");
    fs::create_dir_all(core_tool.parent().expect("parent")).expect("creates types dir");
    fs::create_dir_all(plugin.parent().expect("parent")).expect("creates plugin dir");

    fs::write(&core_tool, "pub struct ToolInfo;\n").expect("writes types tool.rs");
    fs::write(&plugin, "pub struct ToolInfo;\n").expect("writes plugin tool_info.rs");
    assert!(tool_info_sync_violations(&core).is_empty());

    fs::write(&plugin, "pub struct ToolInfo { pub name: String }\n")
        .expect("rewrites plugin tool_info.rs");
    let violations = tool_info_sync_violations(&core);
    assert_eq!(violations.len(), 1, "{violations:?}");
    assert!(
        violations[0].contains("ToolInfo sources drifted"),
        "{violations:?}"
    );
}
