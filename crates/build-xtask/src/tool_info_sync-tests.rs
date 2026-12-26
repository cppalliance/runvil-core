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
fn allows_the_type_rename_rustdoc_and_formatting_but_checks_the_contract() {
    let temp = tempfile::TempDir::new().expect("tempdir");
    let core = temp.path().join("runvil-core");
    let core_tool = core.join("crates/runvil-types/src/tool/definition/descriptor.rs");
    let plugin = temp
        .path()
        .join("runvil-plugin-api/crates/runvil-plugin-sdk/src/tool_info.rs");
    fs::create_dir_all(core_tool.parent().expect("parent")).expect("creates types dir");
    fs::create_dir_all(plugin.parent().expect("parent")).expect("creates plugin dir");

    let sdk = r#"
        /// SDK metadata.
        #[derive(Serialize)]
        pub struct ToolInfo { #[serde(rename = "name")] pub name: String }
        impl ToolInfo {
            /// Reads [`ToolInfo::name`].
            pub fn name(&self) -> &str { &self.name }
        }
    "#;
    let descriptor = r#"
        /// Core metadata.
        /// A second line.
        #[derive(Serialize)]
        pub struct ToolDescriptor {
            #[serde(rename="name")]
            pub name: String,
        }
        impl ToolDescriptor {
            /// Reads [`ToolDescriptor::name`].
            pub fn name(&self) -> &str {
                &self.name
            }
        }
    "#;
    fs::write(&plugin, sdk).expect("writes SDK ToolInfo");
    let missing = tool_info_sync_violations(&core);
    assert!(
        missing.iter().any(|error| error.contains("descriptor.rs")),
        "{missing:?}"
    );
    fs::write(&core_tool, descriptor).expect("writes Core ToolDescriptor");
    let violations = tool_info_sync_violations(&core);
    assert!(violations.is_empty(), "{violations:?}");

    for (original, changed) in [
        ("pub name: String", "pub name: Option<String>"),
        ("rename=\"name\"", "rename=\"wire_name\""),
        ("&self.name", "self.name.trim()"),
        ("/// Reads", "/// Changes"),
        (
            "#[derive(Serialize)]",
            "#[doc(hidden)] #[derive(Serialize)]",
        ),
    ] {
        fs::write(&core_tool, descriptor.replace(original, changed)).expect("changes Core only");
        let violations = tool_info_sync_violations(&core);
        assert_eq!(violations.len(), 1, "{changed}: {violations:?}");
        assert!(
            violations[0].contains("ToolInfo sources drifted"),
            "{violations:?}"
        );
    }
}
