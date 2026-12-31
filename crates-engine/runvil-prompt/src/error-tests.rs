//! Tests for the failures a parse returns: each code's message, location,
//! facts, and prose.

use std::collections::BTreeMap;
use std::num::NonZeroU32;

use runvil_lua::LuaProgram;
use runvil_types::{Error, ErrorCode, ErrorFact, SourceSpan};

use super::{make_internal_error, with_prompt_context};
use crate::tests::location;
use crate::{Frontmatter, Prompt};

/// The file label every source here is parsed from.
const FILE: &str = "agents/demo.md";

/// The failure parsing `src` from [`FILE`] returns.
#[track_caller]
fn failure_of(src: &str) -> Error {
    match Prompt::parse(&|_: &str| Ok(src.to_owned()), FILE) {
        Ok(prompt) => panic!(
            "expected a failure, parsed `{}`",
            prompt.frontmatter().name()
        ),
        Err(error) => error,
    }
}

/// The prompt `x` with the section `S` holding `content`: the heading is
/// on file line 6 and `content` starts on file line 8.
fn in_section(content: &str) -> String {
    format!("---\nname: x\ndescription: d\n---\n\n## S\n\n{content}")
}

/// The prose of a failure with `code` and `message` located at `line`.
fn prose_at(code: ErrorCode, line: u32, message: &str) -> String {
    format!("{FILE}:{line}: {message}. {}", code.prose())
}

#[test]
fn a_yaml_failure_is_frontmatter_invalid_at_its_line_and_column() {
    let yaml = "name: x\ndescription: d\nuses:\n  - not a Pack id\n";
    let error = failure_of(&format!("---\n{yaml}---\n\n## S\n\np\n"));
    let Err(cause) = serde_yaml_ng::from_str::<Frontmatter>(yaml) else {
        panic!("the frontmatter must not decode");
    };
    let message =
        format!("invalid frontmatter: {cause}").replace("at line 4 column ", "at line 5 column ");
    assert_eq!(error.code, ErrorCode::FrontmatterInvalid);
    assert_eq!(error.message, message);
    assert_eq!(location(&error), Some((FILE, 5, 5, 5, 5)));
    assert_eq!(error.facts, BTreeMap::new());
    assert_eq!(
        error.prose,
        prose_at(ErrorCode::FrontmatterInvalid, 5, &message)
    );
}

#[test]
fn yaml_problem_and_context_both_use_file_lines() {
    for (src, line, column) in [
        ("---\nuses: [a, b}\n---\n", 2, 12),
        ("\u{feff}---  \r\nuses: [abc\r\n\r\n---\r\n", 4, 1),
    ] {
        let error = failure_of(src);
        assert_eq!(location(&error), Some((FILE, line, column, line, column)));
        let marks = format!(
            "at line {line} column {column}, while parsing a flow sequence at line 2 column 7"
        );
        assert!(error.message.ends_with(&marks), "{}", error.message);
    }
}

#[test]
fn yaml_locations_inside_an_unknown_key_are_author_text() {
    let error = failure_of("---\nbad at line 1 column 9: x\n---\n");
    assert_eq!(location(&error), Some((FILE, 2, 1, 2, 1)));
    assert!(
        error.message.contains("`bad at line 1 column 9`"),
        "{}",
        error.message
    );
}

#[test]
fn a_failure_with_no_line_names_only_the_file_in_its_prose() {
    // A flow mapping declares `uses` on no line of its own, so the refusal
    // has no line to point at.
    let error = failure_of("---\n{ name: x, description: d, uses: [web, web] }\n---\n");
    assert_eq!(error.code, ErrorCode::FrontmatterInvalid);
    assert_eq!(
        error.message,
        "invalid frontmatter: Pack id web is declared more than once under uses"
    );
    assert_eq!(error.at, None);
    assert_eq!(
        error.prose,
        "agents/demo.md: invalid frontmatter: Pack id web is declared more than once under uses. \
         The frontmatter is invalid. Fix the YAML in the `---` header or trailing ```yaml fence \
         so it matches the frontmatter schema."
    );
}

#[test]
fn a_failure_that_knows_its_line_is_located_on_it() {
    let prologue = in_section("```lua\nreturn 1\n");
    let epilog = in_section("Prose.\n\n```lua\nreturn 1\n");
    let preamble = "---\nname: x\ndescription: d\n---\n\n```lua\nreturn 1\n";
    for (src, code, message, line) in [
        (
            "## S\n\np\n",
            ErrorCode::FrontmatterInvalid,
            "file must begin with a --- frontmatter delimiter or end with a ```yaml fence",
            1,
        ),
        (
            "---\nname: x\ndescription: d\n\n## S\n",
            ErrorCode::FrontmatterInvalid,
            "frontmatter was not closed with ---",
            1,
        ),
        (
            "---\nname: x\ndescription: d\n---\n\n## S\n\np\n\n# U\n",
            ErrorCode::StructureInvalid,
            "section `S` is an orphan H2 heading with no parent H1",
            6,
        ),
        (
            "---\nname: x\ndescription: d\n---\n\n#\n\n## S\n\np\n",
            ErrorCode::StructureInvalid,
            "an H1 section heading must not be empty",
            6,
        ),
        (
            prologue.as_str(),
            ErrorCode::FenceInvalid,
            "section `S` prologue `lua` fence is not closed",
            8,
        ),
        (
            epilog.as_str(),
            ErrorCode::FenceInvalid,
            "section `S` epilog `lua` fence is not closed",
            10,
        ),
        (
            preamble,
            ErrorCode::FenceInvalid,
            "preamble prologue `lua` fence is not closed",
            6,
        ),
    ] {
        let error = failure_of(src);
        assert_eq!((error.code, error.message.as_str()), (code, message));
        assert_eq!(
            location(&error),
            Some((FILE, line, 1, line + 1, 1)),
            "{message}"
        );
        assert_eq!(error.prose, prose_at(code, line, message));
    }
}

#[test]
fn a_refused_uses_list_names_its_reason_and_the_pack_id() {
    for (entries, reason, pack, message) in [
        (
            "[web, acme/web]",
            "pack_duplicate",
            "web",
            "invalid frontmatter: Pack id web is declared more than once under uses",
        ),
        (
            "[web, acme/adhoc]",
            "pack_reserved",
            "adhoc",
            "invalid frontmatter: Pack id adhoc is reserved by the Engine and is never declared \
             under uses",
        ),
    ] {
        let error = failure_of(&format!(
            "---\nname: x\ndescription: d\nuses: {entries}\n---\n\n## S\n\np\n"
        ));
        assert_eq!(error.code, ErrorCode::FrontmatterInvalid, "{entries}");
        assert_eq!(error.message, message);
        assert_eq!(
            location(&error),
            Some((FILE, 4, 1, 5, 1)),
            "the `uses:` line: {entries}"
        );
        assert_eq!(
            error.facts,
            BTreeMap::from([
                (ErrorFact::Reason, reason.into()),
                (ErrorFact::Name, pack.into())
            ]),
            "the Pack id is the name, not the prompt's: {entries}"
        );
        assert_eq!(
            error.prose,
            prose_at(ErrorCode::FrontmatterInvalid, 4, message)
        );
    }
}

#[test]
fn body_spans_count_unicode_scalars_at_both_endpoints() {
    for title in ["猫", "🙂", "e\u{301}"] {
        // End the repeated heading at EOF so its exclusive end stays on this line.
        let src = format!("---\nname: x\ndescription: d\n---\n\n## {title}\n\na\n\n## {title}");
        let error = failure_of(&src);
        assert_eq!(error.code, ErrorCode::StructureInvalid);
        let end = 4 + u32::try_from(title.chars().count()).expect("short title");
        assert_eq!(location(&error), Some((FILE, 10, 1, 10, end)), "{title}");
    }
    let body = "a\n猫🙂e\u{301}";
    let span = super::span_location(body, 5..body.len(), 4).expect("character boundaries");
    assert_eq!((span.start_column.get(), span.end_column.get()), (2, 5));
    assert!(super::span_location(body, 3..body.len(), 4).is_none());
    assert!(super::span_location(body, 0..body.len(), u32::MAX - 1).is_none());
}

#[test]
fn a_duplicate_sibling_is_structure_invalid_at_its_heading() {
    let error = failure_of(&in_section("a\n\n## S\n\nb\n"));
    let message = "duplicate sibling section name `S`: first declared at line 6, again at line \
                   10; sibling section names must be unique";
    assert_eq!(error.code, ErrorCode::StructureInvalid);
    assert_eq!(error.message, message);
    assert_eq!(location(&error), Some((FILE, 10, 1, 11, 1)));
    assert_eq!(error.facts, BTreeMap::from([(ErrorFact::Name, "x".into())]));
    assert_eq!(
        error.prose,
        prose_at(ErrorCode::StructureInvalid, 10, message)
    );
}

#[test]
fn a_fence_violation_names_the_rule_it_breaks() {
    let opener = "`lua` fence opening line must be exactly ```lua";
    let label = "unrecognized fence label `Lua`; the only Lua fence label is `lua`";
    for (content, rule, message, line, end_column) in [
        ("```Lua\nreturn 1\n```\n", "label", label, 8, 7),
        ("~~~lua\nreturn 1\n~~~\n", "opener", opener, 8, 7),
        (
            "```lua\nvar.a = 1\n  ```\n",
            "closer",
            "`lua` fence closing line must be exactly ```",
            10,
            6,
        ),
        (
            "Prose.\n\n    ```lua\n    return 1\n    ```\n",
            "lookalike",
            opener,
            10,
            11,
        ),
    ] {
        let error = failure_of(&in_section(content));
        assert_eq!(error.code, ErrorCode::FenceInvalid, "{rule}");
        assert_eq!(error.message, message, "{rule}");
        assert_eq!(
            location(&error),
            Some((FILE, line, 1, line, end_column)),
            "{rule}"
        );
        assert_eq!(
            error.facts,
            BTreeMap::from([
                (ErrorFact::Name, "x".into()),
                (ErrorFact::Reason, rule.into())
            ])
        );
        assert_eq!(
            error.prose,
            prose_at(ErrorCode::FenceInvalid, line, message)
        );
    }
}

#[test]
fn a_lua_compile_failure_is_located_at_the_line_its_diagnostic_names() {
    // The block's source starts on file line 9, and the compiler reports
    // its second line, file line 10.
    let source = "local a = 1\nlocal b =";
    let error = failure_of(&in_section(&format!("```lua\n{source}\n```\n")));
    let start = NonZeroU32::new(9).expect("9 is non-zero");
    let Err(compiled) = LuaProgram::compile(source, FILE, "section `S` prologue", start) else {
        panic!("the block must not compile");
    };
    let message = compiled.to_string();
    assert!(
        message.contains("[string \"line 9\"]:2:"),
        "the diagnostic names the chunk line: {message}"
    );
    assert_eq!(error.code, ErrorCode::LuaCompile);
    assert_eq!(error.message, message);
    assert_eq!(location(&error), Some((FILE, 10, 1, 11, 1)));
    assert_eq!(error.facts, BTreeMap::from([(ErrorFact::Name, "x".into())]));
    assert_eq!(error.prose, prose_at(ErrorCode::LuaCompile, 10, &message));
}

#[test]
fn a_parser_invariant_failure_is_located_at_its_rust_call_site_with_the_default_prose() {
    let expected_line = line!() + 1;
    let fault = make_internal_error("parser: test");
    let error = with_prompt_context(fault, Some("x"), FILE);
    assert_eq!(error.code, ErrorCode::Internal);
    assert_eq!(error.message, "internal invariant violated: parser: test");
    assert_eq!(
        error.at,
        Some(SourceSpan::line(
            file!(),
            NonZeroU32::new(expected_line).expect("a line is non-zero")
        )),
        "the call site's Rust file and line survive the prompt context"
    );
    assert_eq!(error.facts, BTreeMap::new());
    assert_eq!(error.prose, ErrorCode::Internal.prose());
}

#[test]
fn an_internal_failure_keeps_its_rust_location_in_the_prompt_context() {
    let fault = runvil_lua::make_internal_at_error(
        "a test invariant broke",
        std::panic::Location::caller(),
    );
    assert!(fault.at.is_some(), "an internal failure is located in Rust");
    let error = with_prompt_context(fault.clone(), Some("x"), FILE);
    assert_eq!(
        error.at, fault.at,
        "the prompt's file never replaces the Rust file"
    );
    assert_eq!(error.facts, BTreeMap::new());
    assert_eq!(error.prose, ErrorCode::Internal.prose());
}
