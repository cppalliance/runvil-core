//! Unit tests for the `Glob` tool.

use runvil_plugin_sdk::testing::Files;
use runvil_plugin_sdk::{ToolError, ToolErrorKind, ToolOutput};
use serde_json::{Value, json};

use crate::fake::block_on;
use crate::source::Source;
use crate::spec::{self, Definition};

/// The `glob` definition the Pack builds the tool from.
fn definition() -> &'static Definition {
    spec::all()
        .iter()
        .find(|definition| definition.segment == "glob")
        .expect("the glob definition exists")
}

/// Calls Glob over `files` with `args` as the Pack does.
fn glob(files: &impl Source, args: &Value) -> Result<ToolOutput, ToolError> {
    let definition = definition();
    crate::check::check(&definition.wire_name, &definition.parameters, args)?;
    block_on(super::call(files, definition, args))
}

#[test]
fn matches_files_at_any_depth_and_returns_trusted_output() {
    let files = Files::new()
        .file("/a.rs", "")
        .file("/src/main.rs", "")
        .file("/src/lib.ts", "")
        .file("/.git/config.rs", "");
    let output = glob(&files, &json!({ "glob_pattern": "*.rs" })).expect("glob succeeds");
    assert!(output.is_trusted());
    assert_eq!(output.text(), "/a.rs\n/src/main.rs");
}

#[test]
fn respects_target_directory_and_anchored_patterns() {
    let files = Files::new()
        .file("/a.md", "")
        .file("/docs/guide.md", "")
        .file("/docs/nested/ref.md", "");
    let scoped = glob(
        &files,
        &json!({ "glob_pattern": "*.md", "target_directory": "/docs" }),
    )
    .expect("scoped glob succeeds");
    assert_eq!(scoped.text(), "/docs/guide.md\n/docs/nested/ref.md");

    let anchored = glob(&files, &json!({ "glob_pattern": "/*.md" })).expect("anchored succeeds");
    assert_eq!(anchored.text(), "/a.md");
}

#[test]
fn reports_no_files_matched_when_empty() {
    let files = Files::new().file("/a.txt", "");
    let output = glob(&files, &json!({ "glob_pattern": "*.rs" })).expect("glob succeeds");
    assert!(output.is_trusted());
    assert_eq!(output.text(), "No files matched.");
}

#[test]
fn refuses_invalid_pattern_and_missing_target_directory() {
    let files = Files::new();
    let bad_pattern =
        glob(&files, &json!({ "glob_pattern": "a***" })).expect_err("invalid pattern fails");
    assert_eq!(bad_pattern.kind(), ToolErrorKind::InvalidArguments);

    let missing = glob(
        &files,
        &json!({ "glob_pattern": "*.rs", "target_directory": "/nope" }),
    )
    .expect_err("missing target fails");
    assert_eq!(missing.kind(), ToolErrorKind::Other);
    assert_eq!(missing.message(), "Path does not exist: /nope");
}

#[test]
fn visits_subdirectories_in_sorted_path_order() {
    let files = Files::new().file("/a/z.rs", "").file("/b.rs", "");
    let output = glob(&files, &json!({ "glob_pattern": "*.rs" })).expect("glob succeeds");
    assert_eq!(output.text(), "/a/z.rs\n/b.rs");
}

#[test]
fn truncates_when_output_exceeds_cap() {
    let files = Files::new()
        .file("/a.rs", "")
        .file("/b.rs", "")
        .file("/c.rs", "");
    let args = json!({ "glob_pattern": "*.rs" });
    let req = super::parse(definition(), &args).expect("parses");
    let output = block_on(super::glob_files(&files, "Glob", &req, 12)).expect("glob succeeds");
    assert!(
        output
            .text()
            .starts_with("/a.rs\n/b.rs\n\n[Results truncated at 12 bytes.")
    );
}
