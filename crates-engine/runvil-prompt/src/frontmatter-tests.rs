//! Tests for the frontmatter contract keys: `uses`, `args`, `models`, and
//! `annotations`.

use std::num::NonZeroU32;

use runvil_types::{ErrorCode, ErrorFact, ModelRole};
use serde_json::json;

use crate::Frontmatter;
use crate::test_support::{assert_parse_error, parse_err, parse_ok, prompt};
use crate::tests::location;

#[path = "frontmatter-tests-annotations.rs"]
mod annotations;
#[path = "frontmatter-tests-args.rs"]
mod args;
#[path = "frontmatter-tests-args-check.rs"]
mod args_check;
#[path = "frontmatter-tests-packs.rs"]
mod packs;

#[test]
fn direct_deserialization_checks_the_same_lists_as_a_prompt_file() {
    let mut accepted = Vec::new();
    for (declaration, reason) in [
        ("uses: [acme/adhoc]", "pack_reserved"),
        ("uses: [web, acme/web]", "pack_duplicate"),
        ("prompts: ['']", "prompt_empty"),
        ("prompts: [a, a]", "prompt_duplicate"),
    ] {
        let yaml = format!("name: t\ndescription: d\n{declaration}\n");
        let error = parse_err(&format!("---\n{yaml}---\n"));
        assert_eq!(error.code, ErrorCode::FrontmatterInvalid);
        assert_eq!(error.facts[&ErrorFact::Reason], reason);
        assert_eq!(location(&error), Some(("prompt", 4, 1, 5, 1)));
        match serde_yaml_ng::from_str::<Frontmatter>(&yaml) {
            Ok(_) => accepted.push(declaration),
            Err(cause) => assert!(cause.to_string().contains(&error.message), "{cause}"),
        }
    }
    assert!(accepted.is_empty(), "accepted {accepted:?}");
}

#[test]
fn direct_and_file_descriptions_keep_yaml_line_breaks() {
    let yaml = "name: t\ndescription: |\n  first\n  second\nuses: [web]\n";
    let direct: Frontmatter = serde_yaml_ng::from_str(yaml).expect("valid frontmatter");
    let file = parse_ok(&format!("---\n{yaml}---\n"));
    assert_eq!(&direct, file.frontmatter());
    assert_eq!(direct.description(), "first\nsecond\n");
    assert_eq!(file.tool_info().description(), direct.description());
}

/// Writes the prompt `t` whose frontmatter ends with the YAML block
/// `front`, minus the indentation every line of it shares, so a nested
/// declaration keeps its own indentation.
///
/// The block's first line is file line 5, which the YAML parser counts as
/// line 4, and a column counts from the block's left edge.
fn block_prompt(front: &str) -> String {
    let lines: Vec<&str> = front
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect();
    let shared = lines
        .iter()
        .map(|line| line.len() - line.trim_start().len())
        .min()
        .unwrap_or(0);
    let block: String = lines
        .iter()
        .flat_map(|line| [&line[shared..], "\n"])
        .collect();
    format!("---\nname: t\ndescription: d\nrunvil: 0\n{block}---\n\n## S\n\np\n")
}

#[test]
fn the_full_contract_declaration_parses_and_round_trips() {
    let prompt = parse_ok(&prompt(
        "
        uses: [web, mcp]
        args: { type: object, properties: { use_mcp: { type: boolean, default: true, \
                description: Search MCP-connected private sources } } }
        models: { strong: { min_context: 200000, thinking: true }, \
                  fast: { thinking: false } }
        annotations: { readOnlyHint: true, openWorldHint: true }
        ",
        &[],
    ));

    let fm = prompt.frontmatter();

    let packs = fm.uses();
    assert_eq!(packs.len(), 2);
    assert_eq!(packs[0].id().to_string(), "web");
    assert_eq!(packs[1].id().to_string(), "mcp");

    assert_eq!(
        fm.tool_info().input_schema()["properties"]["use_mcp"],
        json!({
            "type": "boolean",
            "default": true,
            "description": "Search MCP-connected private sources",
        })
    );

    let strong = fm
        .role_requirements("strong")
        .expect("the role is declared");
    assert_eq!(strong.min_context(), NonZeroU32::new(200_000));
    assert_eq!(strong.thinking(), Some(true));
    let fast = fm.role_requirements("fast").expect("the role is declared");
    assert_eq!(fast.min_context(), None);
    assert_eq!(fast.thinking(), Some(false));

    assert_eq!(fm.tool_info().read_only_hint(), Some(true));
    assert_eq!(fm.tool_info().destructive_hint(), None);
    assert!(std::sync::Arc::ptr_eq(prompt.tool_info(), fm.tool_info()));
}

#[test]
fn prompt_tool_info_mirrors_name_title_description_args_and_hints() {
    let prompt = parse_ok(&prompt(
        "
        title: Greeter Prompt
        args: { type: object, properties: { who: { type: string } }, required: [who] }
        annotations: { readOnlyHint: true, destructiveHint: false, idempotentHint: true, openWorldHint: false }
        ",
        &[],
    ));
    let info = prompt.tool_info();
    assert_eq!(info.name(), prompt.frontmatter().name());
    assert_eq!(info.title(), Some("Greeter Prompt"));
    assert_eq!(info.description(), prompt.frontmatter().description());
    assert_eq!(
        info.input_schema(),
        &json!({
            "type": "object", "properties": { "who": { "type": "string" } },
            "required": ["who"], "additionalProperties": false
        })
    );
    assert_eq!(info.pack(), None);
    assert_eq!(info.wire_name(), None);
    assert_eq!(info.output_schema(), None);
    assert_eq!(info.read_only_hint(), Some(true));
    assert_eq!(info.destructive_hint(), Some(false));
    assert_eq!(info.idempotent_hint(), Some(true));
    assert_eq!(info.open_world_hint(), Some(false));
}

#[test]
fn a_prompt_without_contract_keys_behaves_exactly_as_today() {
    let prompt = parse_ok(&prompt("", &[]));
    let fm = prompt.frontmatter();
    assert!(fm.uses().is_empty());
    assert!(fm.models().is_empty());
    assert!(prompt.model_requirements().is_empty());
    for role in ["default", "writer", "judge", "editor"] {
        assert!(
            fm.role_requirements(role).is_none(),
            "a prompt with no models key declares nothing for {role:?}"
        );
    }
}

#[test]
fn an_unknown_key_inside_a_contract_entry_is_rejected() {
    // A misspelled key inside a contract key's entry is an authoring
    // error, never a key the parse ignores.
    for front in [
        "args: { type: object, properties: { flag: { tipe: boolean } } }",
        "models: { writer: { tier: 1 } }",
    ] {
        let error = parse_err(&prompt(front, &[]));
        assert_eq!(error.code, ErrorCode::FrontmatterInvalid, "{error}");
    }
}

#[test]
fn arbitrary_lowercase_roles_with_requirements_and_fallback_read_back() {
    let front = "models: { writer: { min_context: 4096, thinking: true }, judge: { fallback: writer }, editor: { fallback: default } }";
    let prompt = parse_ok(&prompt(front, &[]));
    let writer = prompt
        .frontmatter()
        .role_requirements("writer")
        .expect("writer is declared");
    assert_eq!(writer.min_context(), NonZeroU32::new(4096));
    assert_eq!(writer.thinking(), Some(true));
    assert_eq!(writer.fallback(), None);

    let judge = prompt
        .frontmatter()
        .role_requirements("judge")
        .expect("judge is declared");
    assert_eq!(judge.fallback().map(ModelRole::as_str), Some("writer"));

    let editor = prompt
        .frontmatter()
        .role_requirements("editor")
        .expect("editor is declared");
    assert_eq!(editor.fallback().map(ModelRole::as_str), Some("default"));
    assert_eq!(
        prompt.model_requirements().valid_role_names(),
        vec!["default", "editor", "judge", "writer"]
    );
}

#[test]
fn an_empty_role_declares_neither_requirement() {
    let prompt = parse_ok(&prompt("models: { drafter: {} }", &[]));
    let drafter = prompt
        .frontmatter()
        .role_requirements("drafter")
        .expect("an empty entry still declares the role");
    assert_eq!(drafter.min_context(), None);
    assert_eq!(drafter.thinking(), None);
    assert_eq!(drafter.fallback(), None);
    assert!(
        prompt.frontmatter().role_requirements("reviewer").is_none(),
        "a role the prompt does not name has no entry"
    );
}

#[test]
fn an_invalid_role_name_is_a_parse_error() {
    for bad in ["Reviewer", "1writer", "_writer", "-writer"] {
        assert_parse_error(
            &prompt(&format!("models: {{ {bad}: {{}} }}"), &[]),
            ErrorCode::FrontmatterInvalid,
            "invalid model role",
        );
    }
}

#[test]
fn an_unknown_field_in_a_role_is_a_parse_error_that_names_the_fields() {
    assert_parse_error(
        &prompt("models: { writer: { tier: 1 } }", &[]),
        ErrorCode::FrontmatterInvalid,
        "unknown field `tier`, expected one of `multiple`, `min`, `max`, `description`, `min_context`, `thinking`, `fallback`, `requires`",
    );
}

#[test]
fn requires_accepts_only_a_list_of_distinct_keywords() {
    for invalid in [
        "null",
        "~",
        "",
        "vision",
        "true",
        "{}",
        "{ vision: true }",
        "[null]",
        "[[]]",
        "[{}]",
        "[1]",
        "[true]",
        "[text]",
        "[tools]",
        "[Vision]",
        "[image]",
        "[vision, vision]",
        "[no-text, images, 'no-text']",
    ] {
        let yaml =
            format!("name: t\ndescription: d\nmodels:\n  reviewer:\n    requires: {invalid}\n");
        assert!(
            serde_yaml_ng::from_str::<Frontmatter>(&yaml).is_err(),
            "{invalid}"
        );
        let err = parse_err(&format!("---\n{yaml}---\n"));
        assert_eq!(err.code, ErrorCode::FrontmatterInvalid);
        assert!(
            err.message.contains("models.reviewer.requires"),
            "{invalid}: {err}"
        );
        assert_eq!(
            err.at.as_ref().unwrap().start_line.get(),
            6,
            "{invalid}: {err}"
        );
    }
}

#[test]
fn list_shape_requires_a_boolean_and_unsigned_counts() {
    for fields in [
        "multiple: 'true'",
        "multiple: true, min: -1",
        "multiple: true, max: 4294967296",
        "multiple: true, min: 1.5",
    ] {
        let error = parse_err(&prompt(
            &format!("models: {{ clerks: {{ {fields} }} }}"),
            &[],
        ));
        assert_eq!(error.code, ErrorCode::FrontmatterInvalid, "{error}");
        assert!(error.message.contains("clerks"), "{error}");
    }
}

#[test]
fn a_duplicate_role_key_is_rejected() {
    let error = parse_err(&prompt(
        "models: { strong: { min_context: 1 }, strong: { thinking: true } }",
        &[],
    ));
    assert_eq!(error.code, ErrorCode::FrontmatterInvalid, "{error}");
    assert!(
        error.message.contains("duplicate model role `strong`"),
        "the refusal names the role: {error:?}"
    );
}

#[test]
fn a_zero_min_context_is_rejected() {
    let error = parse_err(&prompt("models: { strong: { min_context: 0 } }", &[]));
    assert_eq!(error.code, ErrorCode::FrontmatterInvalid);
}

#[test]
fn contract_errors_report_their_frontmatter_line_and_column() {
    // The retained serde_yaml_ng location surfaces on the parse
    // error, so a rejection inside a contract key points at its own line
    // and column instead of being a bare message.
    let src = concat!(
        "---\n",               // line 1
        "name: x\n",           // line 2
        "description: d\n",    // line 3
        "uses:\n",             // line 4
        "  - not a Pack id\n", // line 5: the offending scalar
        "---\n",
        "\n## S\n\np\n",
    );
    let error = parse_err(src);
    assert_eq!(error.code, ErrorCode::FrontmatterInvalid);
    assert_eq!(
        location(&error),
        Some(("prompt", 5, 5, 5, 5)),
        "the offending scalar's line and column: {error}"
    );
    assert_eq!(
        error.facts.get(&ErrorFact::Name),
        None,
        "a frontmatter failure predates the prompt's name"
    );
}
