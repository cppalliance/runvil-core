//! Unit tests for the `std` Pack's definitions, argument parsing, tool
//! routing, caller-aware error handling, and change flags.

use runvil_plugin_sdk::testing::Files;
use runvil_plugin_sdk::{Caller, Pack, Plugin, ToolError, ToolErrorKind, ToolOutput};

use super::{INFO, StdPack, dispatch, parse, run};
use crate::Std;
use crate::fake::block_on;
use crate::spec;

/// Runs one call of the tool `name` with `arguments` over `files` to its
/// end.
fn ran(name: &str, arguments: &str, files: &Files) -> Result<ToolOutput, ToolError> {
    block_on(run(spec::all(), name, arguments, files))
}

#[test]
fn the_pack_is_runvil_std_with_its_one_line_description() {
    assert_eq!(INFO.name, "runvil/std");
    assert!(!INFO.description.trim().is_empty());
    assert!(!INFO.description.contains(['\r', '\n']));
    assert!(INFO.description.len() <= 1024);
}

#[test]
fn the_specs_are_the_seven_the_crate_names_in_order() {
    let segments: Vec<&str> = spec::all()
        .iter()
        .map(|definition| definition.segment)
        .collect();
    assert_eq!(
        segments,
        ["read", "write", "replace", "rm", "glob", "grep", "dir"]
    );
}

#[test]
fn help_and_execution_list_each_tool_by_its_segment_with_its_input_schema() {
    let plugin = Std::load("{}").expect("every definition parses");
    let tools = plugin.tools(INFO.name);
    assert_eq!(plugin.tools("other/pack"), []);
    assert_eq!(tools.len(), plugin.definitions.len());
    let pack = plugin
        .new_pack(INFO.name, "{}")
        .expect("the Pack instance is made");
    assert_eq!(tools, pack.tools());
    for (tool, definition) in tools.iter().zip(plugin.definitions.iter()) {
        assert_eq!(tool.name, definition.segment);
        assert_eq!(
            tool.wire_name.as_deref(),
            Some(definition.wire_name.as_str())
        );
        assert_eq!(tool.description, definition.description);
        assert_eq!(tool.input_schema, definition.parameters, "{}", tool.name);
    }
}

#[test]
fn arguments_that_are_not_json_fail_as_invalid_arguments_naming_the_tool() {
    assert_eq!(
        parse("Read", r#"{"path":"/a.md"}"#),
        Ok(serde_json::json!({ "path": "/a.md" }))
    );
    let error = parse("Read", "{").expect_err("the text is not JSON");
    assert_eq!(error.kind(), ToolErrorKind::InvalidArguments);
    assert!(
        error
            .message()
            .starts_with("std_Read: the arguments are not JSON: "),
        "{error}"
    );
}

#[test]
fn a_call_of_a_tool_the_pack_lacks_fails_naming_it() {
    let error = ran("copy", "{}", &Files::new()).expect_err("std has no copy tool");
    assert_eq!(error.kind(), ToolErrorKind::Other);
    assert_eq!(error.message(), "std has no tool named copy");
}

#[test]
fn a_call_checks_its_arguments_against_the_schema_before_the_tool_runs() {
    let files = Files::new().file("/a.md", "one\n");
    let error = ran("read", r#"{"path":7}"#, &files).expect_err("path is a string");
    assert_eq!(error.kind(), ToolErrorKind::InvalidArguments);
    assert_eq!(
        error.message(),
        "std_Read: `path` must be a JSON string, and the call passed 7"
    );
    let not_json = ran("read", "path=/a.md", &files).expect_err("the text is not JSON");
    assert_eq!(not_json.kind(), ToolErrorKind::InvalidArguments);
}

#[test]
fn a_call_goes_to_the_tool_its_name_picks() {
    let files = Files::new()
        .file("/p/a.md", "needle\n")
        .file("/p/b.md", "hay\n");
    let read = ran("read", r#"{"path":"/p/a.md"}"#, &files).expect("the file reads");
    assert_eq!(read.text(), "needle\n");
    let dir = ran("dir", r#"{"target_directory":"/p"}"#, &files).expect("the directory lists");
    assert_eq!(dir.text(), "/p/\n  - a.md\n  - b.md");
    let grep = ran("grep", r#"{"pattern":"needle"}"#, &files).expect("the tree searches");
    assert_eq!(grep.text(), "/p/a.md\n  1:needle");
    let glob = ran("glob", r#"{"glob_pattern":"*.md"}"#, &files).expect("the tree globs");
    assert_eq!(glob.text(), "/p/a.md\n/p/b.md");
    assert!(glob.is_trusted());
    let write =
        ran("write", r#"{"path":"/p/c.md","contents":"x"}"#, &files).expect("the file is written");
    assert_eq!(write.text(), "Wrote 1 byte.");
    assert_eq!(files.read("/p/c.md", 0, u64::MAX), Ok(b"x".to_vec()));
    let replace = ran(
        "replace",
        r#"{"path":"/p/c.md","old_string":"x","new_string":"y"}"#,
        &files,
    )
    .expect("the file is edited");
    assert_eq!(replace.text(), "Made 1 replacement.");
    assert_eq!(files.read("/p/c.md", 0, u64::MAX), Ok(b"y".to_vec()));
    let rm = ran("rm", r#"{"path":"/p/c.md"}"#, &files).expect("the file is deleted");
    assert_eq!(rm.text(), "Deleted the file.");
    assert!(files.stat("/p/c.md").is_err());
}

#[test]
fn model_caller_receives_errors_as_trusted_text_and_script_caller_receives_tool_error() {
    let files = Files::new();
    let model = block_on(dispatch(
        spec::all(),
        Caller::Model,
        "read",
        r#"{"path":"/missing.md"}"#,
        &files,
    ))
    .expect("model caller gets plain text");
    assert!(model.is_trusted());
    assert_eq!(model.text(), "Error: File not found");

    let script = block_on(dispatch(
        spec::all(),
        Caller::Script,
        "read",
        r#"{"path":"/missing.md"}"#,
        &files,
    ))
    .expect_err("script caller gets ToolError");
    assert_eq!(script.kind(), ToolErrorKind::Other);
    assert_eq!(script.message(), "Error: File not found");
}

#[test]
fn an_instance_flags_the_tools_that_change_files_and_no_other() {
    let pack = StdPack::new(spec::load().expect("every definition parses").into());
    let tools = pack.tools();
    let flagged: Vec<&str> = tools
        .iter()
        .filter(|tool| tool.changes_files)
        .map(|tool| tool.name.as_str())
        .collect();
    assert_eq!(flagged, ["write", "replace", "rm"]);
}
