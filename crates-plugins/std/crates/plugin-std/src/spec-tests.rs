//! The definitions: one file per tool, each parsed, each carrying its
//! wire name.

use runvil_plugin_sdk::ToolErrorKind;

use super::{all, parse};

/// The wire name each id segment must carry: Cursor's name for the same
/// tool, except `ListDir`, which is this Pack's own.
const WIRE_NAMES: [(&str, &str); 7] = [
    ("read", "Read"),
    ("write", "Write"),
    ("replace", "StrReplace"),
    ("rm", "Delete"),
    ("glob", "Glob"),
    ("grep", "Grep"),
    ("dir", "ListDir"),
];

#[test]
fn every_definition_parses_and_keeps_the_wire_name_it_was_snapshotted_with() {
    let definitions = all();
    let read: Vec<(&str, &str)> = definitions
        .iter()
        .map(|definition| (definition.segment, definition.wire_name.as_str()))
        .collect();
    assert_eq!(read, WIRE_NAMES);
}

#[test]
fn a_file_that_does_not_parse_fails_naming_its_tool_and_no_definition_is_kept() {
    let good = r#"{"wire_name":"Read","description":"Reads.","parameters":{"type":"object"}}"#;
    let parsed = parse(&[("read", good)]).expect("the file parses");
    assert_eq!(parsed.len(), 1);
    assert_eq!(parsed[0].wire_name, "Read");

    let error =
        parse(&[("read", good), ("grep", "{ not json")]).expect_err("the second file is not JSON");
    assert_eq!(error.kind(), ToolErrorKind::Backend);
    assert!(
        error
            .message()
            .starts_with("std could not read the definition of its grep tool: "),
        "{error}"
    );

    let missing =
        parse(&[("dir", r#"{"wire_name":"ListDir"}"#)]).expect_err("the file lacks a description");
    assert!(
        missing.message().contains("its dir tool"),
        "the error names the tool: {missing}"
    );
}

#[test]
fn every_definition_holds_a_description_and_an_object_schema_with_at_least_one_property() {
    for definition in all() {
        assert!(
            !definition.description.trim().is_empty(),
            "the {} tool has a description",
            definition.segment
        );
        assert_eq!(
            definition.parameters.get("type").and_then(|t| t.as_str()),
            Some("object"),
            "the {} tool's schema describes an object: {}",
            definition.segment,
            definition.parameters
        );
        let properties = definition
            .parameters
            .get("properties")
            .and_then(|p| p.as_object());
        assert!(
            properties.is_some_and(|properties| !properties.is_empty()),
            "the {} tool takes parameters: {}",
            definition.segment,
            definition.parameters
        );
    }
}

#[test]
fn every_required_parameter_is_one_the_schema_declares_and_describes() {
    for definition in all() {
        let Some(required) = definition
            .parameters
            .get("required")
            .and_then(|r| r.as_array())
        else {
            continue;
        };
        let properties = definition
            .parameters
            .get("properties")
            .and_then(|p| p.as_object())
            .expect("a schema with required parameters declares properties");
        for name in required {
            let name = name.as_str().expect("a required entry is a string");
            let property = properties.get(name).unwrap_or_else(|| {
                panic!(
                    "the {} tool requires {name}, which its schema does not declare",
                    definition.segment
                )
            });
            assert!(
                property
                    .get("description")
                    .and_then(|d| d.as_str())
                    .is_some_and(|text| !text.trim().is_empty()),
                "the {} tool's {name} parameter has a description: {property}",
                definition.segment
            );
        }
    }
}

#[test]
fn the_read_description_holds_the_limits_the_code_uses_and_no_unfilled_placeholder() {
    let definitions = all();
    let read = definitions
        .iter()
        .find(|definition| definition.segment == "read")
        .expect("the read definition exists");
    let text = &read.description;
    assert!(text.contains("100000"), "the byte cap is named: {text}");
    assert!(
        text.contains("16777216"),
        "the file ceiling is named: {text}"
    );
    assert!(!text.contains("cat -n"), "the cat -n line is gone: {text}");
    assert!(
        !text.contains("2000 characters"),
        "the 2000-character line is gone: {text}"
    );
    for placeholder in ["{char_cap}", "{file_ceiling}"] {
        assert!(
            !text.contains(placeholder),
            "{placeholder} is filled in: {text}"
        );
    }
}

#[test]
fn the_write_description_holds_the_limit_of_one_write_and_states_what_the_tool_does() {
    let definitions = all();
    let write = definitions
        .iter()
        .find(|definition| definition.segment == "write")
        .expect("the write definition exists");
    let text = &write.description;
    assert!(
        text.contains("at most 16777216 bytes"),
        "the limit of one write is named: {text}"
    );
    assert!(
        !text.contains("{write_limit}"),
        "{{write_limit}} is filled in: {text}"
    );
    for phrase in [
        "directories on the way",
        "exactly as given",
        "names a directory fails",
        "one after another",
        "so that you know what the write replaces",
    ] {
        assert!(
            text.contains(phrase),
            "the description names {phrase}: {text}"
        );
    }
    assert!(
        !text.contains("never overwritten"),
        "a read before a write protects no change that comes after it: {text}"
    );
}

#[test]
fn the_replace_description_holds_both_byte_limits_and_states_what_the_tool_does() {
    let definitions = all();
    let replace = definitions
        .iter()
        .find(|definition| definition.segment == "replace")
        .expect("the replace definition exists");
    let text = &replace.description;
    assert!(
        text.contains("A file over 16777216 bytes is refused"),
        "the file ceiling is named: {text}"
    );
    assert!(
        text.contains("with more than 16777216 bytes"),
        "the limit of one write is named for the edited file: {text}"
    );
    for placeholder in ["{file_ceiling}", "{write_limit}"] {
        assert!(
            !text.contains(placeholder),
            "{placeholder} is filled in: {text}"
        );
    }
    for phrase in [
        "matched exactly",
        "line endings",
        "how many times it occurs",
        "replaces every occurrence and needs at least one",
        "a call without replace_all fails",
        "replaces the ones that do not overlap, from the start of the file",
        "UTF-8",
        "one after another",
    ] {
        assert!(
            text.contains(phrase),
            "the description names {phrase}: {text}"
        );
    }
}

#[test]
fn the_rm_description_says_that_a_directory_fails_and_that_a_link_goes_as_a_link() {
    let definitions = all();
    let rm = definitions
        .iter()
        .find(|definition| definition.segment == "rm")
        .expect("the rm definition exists");
    let text = &rm.description;
    for phrase in [
        "The path is a directory",
        "A link is deleted as a link",
        "one after another",
    ] {
        assert!(
            text.contains(phrase),
            "the description names {phrase}: {text}"
        );
    }
}

#[test]
fn the_dir_description_holds_the_body_cap_and_no_unfilled_placeholder() {
    let definitions = all();
    let dir = definitions
        .iter()
        .find(|definition| definition.segment == "dir")
        .expect("the dir definition exists");
    let text = &dir.description;
    assert!(text.contains("15000"), "the body cap is named: {text}");
    assert!(
        !text.contains("{body_cap}"),
        "{{body_cap}} is filled in: {text}"
    );
}

#[test]
fn the_dir_schema_requires_the_target_and_takes_an_array_of_strings_for_the_ignores() {
    let definitions = all();
    let dir = definitions
        .iter()
        .find(|definition| definition.segment == "dir")
        .expect("the dir definition exists");
    let properties = &dir.parameters["properties"];
    assert_eq!(properties["target_directory"]["type"], "string");
    assert_eq!(properties["ignore_globs"]["type"], "array");
    assert_eq!(properties["ignore_globs"]["items"]["type"], "string");
    assert_eq!(
        dir.parameters["required"],
        serde_json::json!(["target_directory"])
    );
}

#[test]
fn the_dir_description_states_the_behavior_the_tool_has() {
    let definitions = all();
    let dir = definitions
        .iter()
        .find(|definition| definition.segment == "dir")
        .expect("the dir definition exists");
    let text = &dir.description;
    for phrase in [
        "breadth first",
        "`.git`",
        "dotfile",
        "link",
        "ignore_globs",
        "any depth",
        "byte order",
        "control character",
    ] {
        assert!(
            text.contains(phrase),
            "the description names {phrase}: {text}"
        );
    }
}

#[test]
fn the_read_schema_takes_integers_for_offset_and_limit() {
    let definitions = all();
    let read = definitions
        .iter()
        .find(|definition| definition.segment == "read")
        .expect("the read definition exists");
    for name in ["offset", "limit"] {
        assert_eq!(
            read.parameters["properties"][name]["type"], "integer",
            "{name} is an integer"
        );
    }
}

#[test]
fn no_definition_names_behavior_this_build_does_not_have() {
    for definition in all() {
        let text = format!("{} {}", definition.description, definition.parameters);
        for absent in ["Shell tool", "Cursor workspace"] {
            assert!(
                !text.contains(absent),
                "the {} tool mentions {absent}: {text}",
                definition.segment
            );
        }
    }
}

/// The `grep` definition.
fn grep_definition() -> &'static super::Definition {
    all()
        .iter()
        .find(|definition| definition.segment == "grep")
        .expect("the grep definition exists")
}

#[test]
fn the_grep_description_names_the_dialect_the_limits_and_what_is_skipped() {
    let text = &grep_definition().description;
    for phrase in [
        "Rust regex",
        "literal",
        "15000",
        "16777216",
        "100000",
        "skipped",
        ".gitignore",
        "1000 bytes",
        "absolute",
        "N:",
        "N-",
        "Read shows",
        "no look-around",
        "no back-references",
    ] {
        assert!(
            text.contains(phrase),
            "the description names {phrase}: {text}"
        );
    }
    for absent in ["ripgrep", "rg ", "several thousand", "Shell"] {
        assert!(
            !text.contains(absent),
            "the description does not name {absent}: {text}"
        );
    }
    for placeholder in ["{body_cap}", "{file_ceiling}"] {
        assert!(
            !text.contains(placeholder),
            "{placeholder} is filled in: {text}"
        );
    }
}

#[test]
fn the_grep_schema_has_the_thirteen_parameters_in_order_with_their_types() {
    let properties = grep_definition().parameters["properties"]
        .as_object()
        .expect("the schema has properties");
    // The parsed object is sorted by name, so the order the file declares
    // them in is read from the file's own text.
    let declared = [
        "pattern",
        "path",
        "glob",
        "output_mode",
        "-B",
        "-A",
        "-C",
        "-i",
        "type",
        "head_limit",
        "offset",
        "multiline",
        "literal",
    ];
    let source = include_str!("../schemas/grep.json");
    let positions: Vec<usize> = declared
        .iter()
        .map(|name| {
            source
                .find(&format!("\n      \"{name}\": {{"))
                .unwrap_or_else(|| panic!("{name} is declared"))
        })
        .collect();
    assert!(
        positions.windows(2).all(|pair| pair[0] < pair[1]),
        "the parameters are declared in order: {positions:?}"
    );
    assert_eq!(properties.len(), declared.len());
    for name in declared {
        assert!(properties.contains_key(name), "{name}");
    }
    assert!(!properties.contains_key("-n"));
    assert!(!properties.contains_key("context"));
    for name in ["pattern", "path", "glob", "type", "output_mode"] {
        assert_eq!(properties[name]["type"], "string", "{name}");
    }
    for name in ["-B", "-A", "-C", "head_limit", "offset"] {
        assert_eq!(properties[name]["type"], "number", "{name}");
    }
    for name in ["-i", "multiline", "literal"] {
        assert_eq!(properties[name]["type"], "boolean", "{name}");
    }
    assert_eq!(
        properties["output_mode"]["enum"],
        serde_json::json!(["content", "files_with_matches", "count"])
    );
    assert_eq!(properties["output_mode"]["default"], "content");
    assert_eq!(properties["literal"]["default"], false);
    assert_eq!(properties["head_limit"]["minimum"], 0);
    assert!(properties["head_limit"].get("default").is_none());
    assert_eq!(
        grep_definition().parameters["required"],
        serde_json::json!(["pattern"])
    );
}

#[test]
fn the_grep_glob_and_path_texts_say_what_they_take() {
    let properties = &grep_definition().parameters["properties"];
    let glob = properties["glob"]["description"]
        .as_str()
        .expect("glob has a description");
    assert!(glob.contains("\"*.js\""), "{glob}");
    assert!(glob.contains("\"**/*.tsx\""), "{glob}");
    assert!(glob.contains("**/*.{rs,toml}"), "{glob}");
    let path = properties["path"]["description"]
        .as_str()
        .expect("path has a description");
    assert!(path.contains("absolute"), "{path}");
    let head_limit = properties["head_limit"]["description"]
        .as_str()
        .expect("head_limit has a description");
    assert!(head_limit.contains("0 for no limit"), "{head_limit}");
}
