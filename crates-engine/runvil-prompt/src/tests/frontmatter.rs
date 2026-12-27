//! Frontmatter tests: required keys and delimiters, the name grammar, the
//! tool-loop cap, the `runvil:` key, and the line of each key.

use std::collections::BTreeMap;
use std::num::NonZeroU32;

use super::*;

#[test]
fn the_last_source_line_is_representable_but_the_next_is_refused() {
    use crate::sections::line_add;

    let last = line_add(u32::MAX - 1, 1).expect("last source line");
    assert_eq!(last, u32::MAX);
    let error = line_add(last, 1).expect_err("one more line cannot wrap to zero");
    assert_eq!(error.code, ErrorCode::Internal);
    assert!(error.message.contains("source line arithmetic overflowed"));
}

#[test]
fn splitting_borrows_the_body_even_when_the_header_is_invalid() {
    for end in ["\n", "\r", "\r\n"] {
        let header = format!("---{end}uses: [a, b}}{end}---{end}");
        let src = format!("{header}{}{end}tail", "x".repeat(1 << 20));
        let split = crate::frontmatter::split_frontmatter(&src).expect("closed header");
        let original = &src[header.len()..];
        assert!(std::ptr::eq(split.body, original));
    }
}

#[test]
fn separate_header_and_body_normalization_preserves_mixed_endings() {
    for open in ["\n", "\r", "\r\n"] {
        for close in ["\n", "\r", "\r\n"] {
            let src =
                format!("\u{feff}---{open}name: x\rdescription: d\r\n---{close}α\rβ\r\nγ\n\n");
            let (_, split) = crate::frontmatter::parse_frontmatter(&src).expect("valid header");
            assert_eq!(split.frontmatter_lines, 4);
            assert_eq!(split.key_lines["description"].get(), 3);
            assert_eq!(&*split.shared_body(), "α\nβ\nγ\n");
        }
    }
}

#[test]
fn name_and_description_are_sufficient_frontmatter_for_parsing() {
    let prompt = parse_ok("---\nname: x\ndescription: d\n---\n\n## S\n\np\n");
    assert_eq!(prompt.frontmatter.name(), "x");
}

#[test]
fn a_name_in_the_tool_name_grammar_parses() {
    let longest = format!("a{}", "b".repeat(63));
    for name in ["research_person", "a", "A-b_9", longest.as_str()] {
        let prompt = parse_ok(&PromptSource::new().name(name).build());
        assert_eq!(prompt.frontmatter.name(), name);
    }
}

#[test]
fn a_name_outside_the_tool_name_grammar_is_refused_on_its_line() {
    // The opening newline puts the first YAML key on file line 2.
    let too_long = format!("a{}", "b".repeat(64));
    for (written, name) in [
        ("''", ""),
        // The YAML parser gives a plain scalar to a string field as its text.
        ("5", "5"),
        ("9lives", "9lives"),
        ("research person", "research person"),
        ("a.b", "a.b"),
        ("a/b", "a/b"),
        ("naïve", "naïve"),
        (too_long.as_str(), too_long.as_str()),
    ] {
        let error = parse_err(&PromptSource::new().name(written).build());
        assert_eq!(error.code, ErrorCode::FrontmatterInvalid, "{error:?}");
        assert_eq!(
            error.message,
            format!(
                "invalid frontmatter: name: invalid prompt name `{name}`: expected \
                 [A-Za-z][A-Za-z0-9_-]{{0,63}} at line 2 column 7"
            ),
        );
        assert_eq!(location(&error), Some(("prompt", 2, 7, 2, 7)), "{error:?}");
    }
}

#[test]
fn a_title_reads_back_and_is_absent_when_unset_or_null() {
    let titled = parse_ok(&prompt("title: Research a Person", &[]));
    assert_eq!(titled.frontmatter.title(), Some("Research a Person"));
    assert_eq!(parse_ok(&prompt("", &[])).frontmatter.title(), None);
    assert_eq!(parse_ok(&prompt("title: ~", &[])).frontmatter.title(), None);
}

#[test]
fn a_title_that_is_blank_padded_or_not_one_line_is_refused_naming_it_on_its_line() {
    // The `title:` line is file line 5, which serde counts as line 4, and
    // every value starts at column 8. The lines go in as written, so the
    // block scalar keeps its indentation.
    const COLUMN: u32 = 8;
    for (written, refusal) in [
        (
            "''",
            r#""": expected text that is not empty or all whitespace"#,
        ),
        (
            "'   '",
            r#""   ": expected text that is not empty or all whitespace"#,
        ),
        (
            "|\n  first\n  second",
            r#""first\nsecond\n": expected one line with no control character"#,
        ),
        (
            r#""tab\there""#,
            r#""tab\there": expected one line with no control character"#,
        ),
        (
            r#""line\u2028separator""#,
            r#""line\u{2028}separator": expected one line with no control character"#,
        ),
        (
            r#""paragraph\u2029separator""#,
            r#""paragraph\u{2029}separator": expected one line with no control character"#,
        ),
        (
            "' padded '",
            r#"" padded ": expected no leading or trailing whitespace"#,
        ),
    ] {
        let error = parse_err(&format!(
            "---\nname: t\ndescription: d\nrunvil: 0\ntitle: {written}\n---\n\n## S\n\np\n"
        ));
        assert_eq!(error.code, ErrorCode::FrontmatterInvalid, "{error:?}");
        assert_eq!(
            error.message,
            format!(
                "invalid frontmatter: title: invalid title {refusal} at line 5 column {COLUMN}"
            ),
        );
        assert_eq!(
            location(&error),
            Some(("prompt", 5, COLUMN, 5, COLUMN)),
            "{written}: {error:?}"
        );
    }
}

#[test]
fn missing_frontmatter_delimiter_errors() {
    assert_eq!(parse_err("## S\n\np\n").code, ErrorCode::FrontmatterInvalid);
}

#[test]
fn an_indented_delimiter_in_a_block_scalar_does_not_close_the_frontmatter() {
    let src = "---\nname: x\ndescription: |\n  first\n  ---\n  last\n---\n\n## S\n\np\n";
    let prompt = parse_ok(src);
    assert_eq!(prompt.frontmatter.description(), "first\n---\nlast\n");
}

#[test]
fn unknown_frontmatter_field_is_rejected() {
    let src = prompt("not_a_real_field: 1", &[]);
    assert_parse_error(&src, ErrorCode::FrontmatterInvalid, "not_a_real_field");
    // A known-field-only frontmatter still parses.
    parse_ok(&prompt("", &[]));
}

#[test]
fn frontmatter_decode_error_message_line_matches_file_line_in_at() {
    let src = "---\nname: t\ndescription: d\nrunvil: 0\ntitle: ' padded '\n---\n\n## S\n\np\n";
    let error = parse_err(src);
    assert_eq!(error.code, ErrorCode::FrontmatterInvalid);
    assert_eq!(
        error.at.as_ref().map(|at| at.start_line.get()),
        Some(5),
        "title sits on file line 5"
    );
    assert!(
        error.message.contains("at line 5 "),
        "YAML decode message must report file line 5 matching `at`, got: {}",
        error.message
    );
}

#[test]
fn bare_cr_line_endings_in_frontmatter_and_fences_parse_cleanly() {
    let body_cr = "---\nname: cr\ndescription: d\nrunvil: 0\n---\n\n## Only\n\n```lua\nreturn 'ok'\n```\rtext\n";
    let parsed = parse_ok(body_cr);
    assert_eq!(parsed.sections.len(), 1);
    let front_cr =
        "---\rname: cr\rdescription: d\rrunvil: 0\r---\r\r## Only\r\r```lua\rreturn 'ok'\r```\r";
    let parsed_front = parse_ok(front_cr);
    assert_eq!(parsed_front.sections.len(), 1);
}

#[test]
fn max_tool_iterations_parses_positive_and_is_absent_when_unset() {
    let p = parse_ok(&prompt("max_tool_iterations: 20", &[]));
    assert_eq!(
        p.frontmatter.max_tool_iterations(),
        Some(std::num::NonZeroU32::new(20).unwrap())
    );

    let p = parse_ok(&prompt("", &[]));
    assert_eq!(p.frontmatter.max_tool_iterations(), None);
}

#[test]
fn max_tool_iterations_rejects_zero_negative_and_overflow() {
    for bad in ["0", "-1", "1001", "100000000000"] {
        let error = parse_err(&prompt(&format!("max_tool_iterations: {bad}"), &[]));
        assert_eq!(
            error.code,
            ErrorCode::FrontmatterInvalid,
            "value {bad}: {error}"
        );
    }
}

#[test]
fn max_tool_iterations_reports_the_guides_messages() {
    for raw in ["0", "-1"] {
        assert_parse_error(
            &prompt(&format!("max_tool_iterations: {raw}"), &[]),
            ErrorCode::FrontmatterInvalid,
            &format!("max_tool_iterations must be a positive integer (>= 1), got {raw}"),
        );
    }
    for raw in ["1001", "100000000000"] {
        assert_parse_error(
            &prompt(&format!("max_tool_iterations: {raw}"), &[]),
            ErrorCode::FrontmatterInvalid,
            &format!("max_tool_iterations must be <= 1000, got {raw}"),
        );
    }
}

#[test]
fn max_tool_iterations_accepts_the_upper_boundary() {
    let p = parse_ok(&prompt(
        &format!("max_tool_iterations: {MAX_TOOL_ITERATIONS}"),
        &[],
    ));
    assert_eq!(
        p.frontmatter.max_tool_iterations(),
        Some(std::num::NonZeroU32::new(MAX_TOOL_ITERATIONS).unwrap())
    );
}

#[test]
fn frontmatter_exposes_runvil_field() {
    let with = "---\nname: x\ndescription: d\nrunvil: 0\n---\n\n## S\n\np\n";
    assert_eq!(parse_ok(with).frontmatter.runvil(), Some(0));

    let without = "---\nname: x\ndescription: d\n---\n\n## S\n\np\n";
    assert_eq!(parse_ok(without).frontmatter.runvil(), None);
}

#[test]
fn runvil_zero_is_accepted() {
    // `runvil: 0` is the active Engine major: it parses and is exposed on
    // the frontmatter.
    let src = "---\nname: x\ndescription: d\nrunvil: 0\n---\n\n## S\n\np\n";
    assert_eq!(parse_ok(src).frontmatter().runvil(), Some(0));
}

#[test]
fn a_key_line_is_the_one_column_0_line_that_declares_the_key() {
    // The scan reads lines, not YAML, so this frontmatter need not decode.
    let src = concat!(
        "---\n",
        "name: x\n",                 // 2: plain
        "\"description\": |\n",      // 3: double-quoted
        "  uses: [block scalar]\n",  // 4: indented block scalar text
        "  runvil: 1\n",             // 5: indented block scalar text
        "'runvil' \t: 0\n",          // 6: single-quoted, spaces and a tab
        "# uses: x\n",               // 7: a comment
        "args:\n",                   // 8: the colon ends the line
        "uses:x\n",                  // 9: no space after the colon
        "x-team.owner: a: b\n",      // 10: any key, up to the first such colon
        "models: {}\n",              // 11: declared twice
        "models: {}\n",              // 12: declared twice
        "max_tool_iterations : 3\n", // 13: a space before the colon
        "- uses: [web]\n",           // 14: a sequence entry
        "---\n",
    );
    let split = crate::frontmatter::split_frontmatter(src).expect("the frontmatter splits");
    let lines: BTreeMap<&str, u32> = split
        .key_lines
        .iter()
        .map(|(key, line)| (key.as_str(), line.get()))
        .collect();
    assert_eq!(
        lines,
        BTreeMap::from([
            ("args", 8),
            ("description", 3),
            ("max_tool_iterations", 13),
            ("name", 2),
            ("runvil", 6),
            ("x-team.owner", 10),
        ])
    );
}

#[test]
fn a_parsed_prompt_gives_the_engine_the_line_of_each_key_it_declares() {
    let prompt = parse_ok("---\nname: x\ndescription: d\nrunvil: 0\nuses: [web]\n---\n");
    let line = |key| crate::detail::key_line(&prompt, key).map(NonZeroU32::get);
    assert_eq!((line("runvil"), line("uses")), (Some(4), Some(5)));
    assert_eq!(line("models"), None, "an absent key has no line");
}
