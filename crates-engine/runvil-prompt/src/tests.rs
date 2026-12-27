//! Crate-wide parser tests: frontmatter, headings, the preamble, fences, lists, breaks,
//! line mapping, and the prompts a prompt lists.

use runvil_lua::LuaProgram;
use runvil_types::{Error, ErrorCode, ErrorFact};

use super::*;
use crate::test_support::{
    PromptSource, assert_parse_error, one_section, parse_err, parse_ok, prompt,
};

mod breaks;
mod frontmatter;
mod headings;
mod line_mapping;
mod linked;
mod lists;
mod preamble_fences;
mod section_fences;

/// `lua` fences whose opening line breaks the Opener rule, each closed by a
/// line that matches its opener.
const NON_EXACT_OPENERS: [&str; 9] = [
    "```lua \nreturn 1\n```",
    "```lua\t\nreturn 1\n```",
    "``` lua\nreturn 1\n```",
    " ```lua\nreturn 1\n ```",
    "   ```lua\nreturn 1\n   ```",
    "~~~lua\nreturn 1\n~~~",
    "````lua\nreturn 1\n````",
    "> ```lua\n> return 1\n> ```",
    "- ```lua\n  return 1\n  ```",
];

/// Indented or HTML-wrapped `lua` fence lookalikes outside every fence.
const LOOKALIKES: [&str; 6] = [
    "Intro.\n\n    ```lua\n    return 1\n    ```",
    "Intro.\n\n    ~~~lua\n    return 1\n    ~~~",
    "Intro.\n\n    ``` lua\n    return 1\n    ```",
    "Intro.\n\n    ```\tlua\n    return 1\n    ```",
    "Intro.\n\n    ```LUA\n    return 1\n    ```",
    "<div>\n```lua\nreturn 1\n```\n</div>",
];

/// Fence labels that start with `lua` (case-insensitively) without being exact `lua`.
const LABEL_NEAR_MISSES: [&str; 4] = ["lua extra", "Lua", "LUA", "luau"];

/// Closing lines that close a Markdown fence without being exact ` ``` `.
const BAD_CLOSERS: [&str; 3] = ["``` ", "  ```", "````"];

const OPENER_MESSAGE: &str = "`lua` fence opening line must be exactly ```lua";
const CLOSER_MESSAGE: &str = "`lua` fence closing line must be exactly ```";

#[track_caller]
fn assert_fence_error(src: &str, expected: &str) {
    let error = parse_err(src);
    assert_eq!(error.code, ErrorCode::FenceInvalid, "{error} in {src:?}");
    assert_eq!(error.to_string(), expected, "{src:?}");
}

#[track_caller]
fn assert_unrecognized_label(src: &str, label: &str) {
    assert_fence_error(
        src,
        &format!("unrecognized fence label `{label}`; the only Lua fence label is `lua`"),
    );
}

#[track_caller]
fn assert_fence_refusals(wrap: impl Fn(&str) -> String) {
    for fence in NON_EXACT_OPENERS {
        for intro in ["", "Intro.\n\n"] {
            assert_fence_error(&wrap(&format!("{intro}{fence}")), OPENER_MESSAGE);
        }
    }
    for lookalike in LOOKALIKES {
        assert_fence_error(&wrap(lookalike), OPENER_MESSAGE);
    }
    for label in LABEL_NEAR_MISSES {
        for opener in [
            format!("```{label}\nreturn 1\n```"),
            format!("````{label}\nreturn 1\n````"),
            format!(" ```{label}\nreturn 1\n ```"),
        ] {
            for intro in ["", "Intro.\n\n"] {
                assert_unrecognized_label(&wrap(&format!("{intro}{opener}")), label);
            }
        }
    }
    for bad_close in BAD_CLOSERS {
        for after in [
            "```lua\nvar.b = 2\n```",
            "Prose.\n\n```python\nprint(1)\n```",
        ] {
            assert_fence_error(
                &wrap(&format!("```lua\nvar.a = 1\n{bad_close}\n\n{after}")),
                CLOSER_MESSAGE,
            );
        }
    }
}

/// The failure's location as its file, start line, start column, end
/// line, and end column, when it has one.
pub(crate) fn location(error: &Error) -> Option<(&str, u32, u32, u32, u32)> {
    error.at.as_ref().map(|at| {
        (
            at.file.as_str(),
            at.start_line.get(),
            at.start_column.get(),
            at.end_line.get(),
            at.end_column.get(),
        )
    })
}

#[test]
fn frontmatter_syntax_errors_report_a_position_without_a_name() {
    // A malformed-YAML frontmatter is located at the serde_yaml_ng position
    // (1-based, file-absolute), a point at the line and column; the failure
    // predates the prompt's name, so none is reported.
    let error = parse_err("---\nname: p\ndescription: d\n: : :\n---\n\n## S\n\nhi\n");
    assert_eq!(error.code, ErrorCode::FrontmatterInvalid);
    let Some((file, line, column, end_line, end_column)) = location(&error) else {
        panic!("the malformed line is located: {error:?}");
    };
    assert_eq!((file, line), ("prompt", 4), "the malformed line: {error}");
    assert_eq!((end_line, end_column), (line, column), "{error:?}");
    assert_eq!(error.facts.get(&ErrorFact::Name), None);
}

#[test]
fn structured_errors_report_the_prompt_name_and_source_position() {
    // A structured failure postdates the frontmatter, so the parse
    // error reports the prompt's frontmatter name plus the offending
    // span's 1-based start and end lines and columns, computed against the
    // source.
    let src = concat!(
        "---\nname: dup\ndescription: d\n---\n", // lines 1-4
        "\n## S\n\np\n\n## S\n\nq\n",            // the second `## S` heads line 10
    );
    let error = parse_err(src);
    assert_eq!(error.code, ErrorCode::StructureInvalid);
    assert_eq!(error.facts.get(&ErrorFact::Name), Some(&"dup".into()));
    assert_eq!(
        location(&error),
        Some(("prompt", 10, 1, 11, 1)),
        "the duplicate heading's line, through its newline: {error}"
    );
}

#[test]
fn orphan_and_empty_heading_errors_report_a_line() {
    // The frontmatter takes lines 1-4, so the first heading is on line 6.
    // In turn: `D` skips a level under `A`, `A` is deeper than the later
    // `B`, and the lone heading is empty. Each span is the heading line
    // through its newline.
    for (body, line) in [
        ("## A\n\na\n\n#### D\n\nd\n", 10),
        ("## A\n\na\n\n# B\n\nb\n", 6),
        ("## \n\na\n", 6),
    ] {
        let error = parse_err(&format!("---\nname: x\ndescription: d\n---\n\n{body}"));
        assert_eq!(error.code, ErrorCode::StructureInvalid, "{error}");
        assert_eq!(
            location(&error),
            Some(("prompt", line, 1, line + 1, 1)),
            "{error}"
        );
    }
}

#[test]
fn parsed_prompt_value_types_are_equatable() {
    // Parsing the same source twice yields equal values, and a differing
    // source yields unequal values, across the finalized parser value types
    // (`Prompt`, `Frontmatter`, `Section`, `Block`).
    let source = |heading: &str| PromptSource::new().prose(heading, "do a thing").build();
    let a = parse_ok(&source("One"));
    let b = parse_ok(&source("One"));
    assert_eq!(a, b, "identical sources must parse equal");
    assert_eq!(a.frontmatter, b.frontmatter);
    assert_eq!(a.sections, b.sections);

    let c = parse_ok(&source("Two"));
    assert_ne!(a, c, "differing section headings must parse unequal");
}

#[test]
fn parses_multi_section_with_all_features() {
    let src = PromptSource::new()
        .name("demo")
        .preamble_prose("Human-readable intro text.")
        .preamble("local ready = true")
        .prose(
            "First",
            "```lua\nlocal x = 1\n```\n\nProse for the first section.",
        )
        .prose("### Child", "Child prose.")
        .prose("Second", "Prose for the second section.")
        .build();

    let p = parse_ok(&src);
    assert_eq!(p.frontmatter.name(), "demo");
    assert_eq!(p.frontmatter.description(), "d");

    assert_eq!(p.sections.len(), 3);
    let preamble = &p.sections[0];
    assert_eq!(preamble.name, "");
    assert_eq!(preamble.level, 2);
    assert!(preamble.children.is_empty());
    assert_eq!(
        preamble.blocks[0],
        Block::Prose {
            text: BodyText::from_owned("Human-readable intro text.".to_owned()),
            line: std::num::NonZeroU32::new(7).expect("7 is non-zero"),
        }
    );
    assert_eq!(
        preamble.epilog().map(LuaProgram::source),
        Some("local ready = true")
    );

    let first = &p.sections[1];
    assert_eq!(first.name, "First");
    assert_eq!(first.level, 2);
    assert_eq!(
        first.prologue().map(LuaProgram::source),
        Some("local x = 1")
    );
    assert_eq!(first.prose(), "Prose for the first section.");
    assert!(first.epilog().is_none());
    assert_eq!(first.children.len(), 1);
    assert_eq!(first.children[0].name, "Child");
    assert_eq!(first.children[0].level, 3);
    assert_eq!(first.children[0].prose(), "Child prose.");

    assert_eq!(p.sections[2].name, "Second");
    assert!(p.sections[2].prologue().is_none());
    assert!(p.sections[2].epilog().is_none());
}

#[test]
fn parses_single_minimal_section() {
    let p = parse_ok(&PromptSource::new().prose("Greet", "Say hi").build());
    assert_eq!(p.sections.len(), 1);
    assert_eq!(p.sections[0].name, "Greet");
    assert_eq!(p.sections[0].prose(), "Say hi");
}

#[test]
fn parse_finds_the_source_by_name_and_names_the_prompt_by_it() {
    let src = PromptSource::new().prose("Greet", "Say hi").build();
    let asked = std::sync::Mutex::new(Vec::new());
    let finder = |name: &str| {
        asked
            .lock()
            .expect("the finder's log is not poisoned")
            .push(name.to_owned());
        Ok(src.clone())
    };
    let prompt = Prompt::parse(&finder, "research.md").expect("the minimal prompt parses");
    assert_eq!(prompt.file(), "research.md");
    assert_eq!(
        *asked.lock().expect("the finder's log is not poisoned"),
        ["research.md"],
        "the finder is asked once, for the prompt's name"
    );
}

#[test]
fn a_finder_error_comes_back_unchanged() {
    let refusal = Error::new(
        ErrorCode::NotFound,
        "no prompt named missing.md",
        "The prompt named missing.md does not exist.",
    );
    let result = Prompt::parse(&|_: &str| Err(refusal.clone()), "missing.md");
    assert_eq!(result.expect_err("a finder error fails the parse"), refusal);
}

#[test]
fn a_found_source_that_fails_to_parse_is_located_in_the_named_prompt() {
    let src = "---\nname: p\ndescription: d\n---\n\n## S\n\n```lua\nreturn 1\n";
    let error = Prompt::parse(&|_: &str| Ok(src.to_owned()), "research.md")
        .expect_err("an unclosed fence fails");
    assert_eq!(error.code, ErrorCode::FenceInvalid, "{error:?}");
    let Some((file, ..)) = location(&error) else {
        panic!("the failure is located: {error:?}");
    };
    assert_eq!(file, "research.md", "{error:?}");
}

#[test]
fn line_cursor_rejects_broken_and_backwards_offsets() {
    let start = crate::sections::LineCursor::new("é\n", 1);
    let end = start.at(3).expect("at the end of the source");
    for invalid in [start.at(1), start.at(4), end.at(0)] {
        let error = invalid.expect_err("invalid byte offset must return an error");
        assert_eq!(error.code, ErrorCode::Internal);
        assert_eq!(
            error.message,
            "internal invariant violated: parser: source byte offset invariant broken"
        );
    }
}

#[test]
fn body_text_reads_in_place_refuses_outside_slices_and_compares_by_text() {
    use std::sync::Arc;
    let text: Arc<str> = Arc::from("# Tété\n\nFirst prose.\n\n## S\n");
    let start = text.find("First").unwrap();
    let part = &text[start..start + "First prose.".len()];
    let body = BodyText::within(&text, part).expect("a stretch of the shared text");
    assert_eq!(body.as_str(), "First prose.");
    assert_eq!(body.as_str().as_ptr(), part.as_ptr());

    let copy = String::from("# Tété\n\nFirst prose.\n\n## S\n");
    assert!(BodyText::within(&text, &copy).is_none());
    assert!(BodyText::within(&text, "First").is_none());

    let dup: Arc<str> = Arc::from("alpha\nalpha\nbeta");
    let first = BodyText::within(&dup, &dup[0..5]).unwrap();
    let second = BodyText::within(&dup, &dup[6..11]).unwrap();
    let third = BodyText::within(&dup, &dup[12..16]).unwrap();
    assert_eq!(first, second);
    assert_ne!(first, third);
    assert_eq!(first, "alpha");
    assert_eq!(format!("{second:?}"), format!("{:?}", "alpha"));
}

#[test]
fn parse_validates_prose_placeholders_and_honors_escapes() {
    let valid = PromptSource::new()
        .prose(
            "Only",
            r"Tight {{args.name}} {{var.x}} {{item}} \{{ args.spaced \}} \\{{sys.id}}",
        )
        .build();
    parse_ok(&valid);

    for (body, expected_reason, expected_line) in [
        ("Line 1\nBad {{ args.name }}", "whitespace", 10),
        ("Line 1\nOpen {{unclosed", "unclosed", 10),
        ("Line 1\nEmpty {{}}", "empty_segment", 10),
        ("Line 1\nDot {{var.}}", "empty_segment", 10),
        ("Line 1\nDouble {{var..x}}", "empty_segment", 10),
        ("Line 1\nBare {{var}}", "bad_path", 10),
        ("Line 1\nBare {{sys}}", "bad_path", 10),
        ("Line 1\nSelf {{prose}}", "serialize", 10),
        ("Line 1\nSelf {{prose.x}}", "serialize", 10),
    ] {
        // Section with no lua fence, with a trailing fence, and trailing prose after a fence.
        for wrapped in [
            body.to_owned(),
            format!("{body}\n\n```lua\nreturn prose\n```"),
            format!("```lua\nreturn 1\n```\n\n{body}"),
        ] {
            let err = parse_err(&PromptSource::new().prose("Only", &wrapped).build());
            assert_eq!(err.code, ErrorCode::Substitution, "{wrapped:?}: {err:?}");
            assert_eq!(
                err.facts.get(&ErrorFact::Reason).and_then(|v| v.as_str()),
                Some(expected_reason),
                "{wrapped:?}: {err:?}"
            );
            let offset = if wrapped.starts_with("```lua") { 4 } else { 0 };
            assert_eq!(
                err.at.as_ref().map(|at| at.start_line.get()),
                Some(expected_line + offset),
                "{wrapped:?}: {err:?}"
            );
        }
    }
}
