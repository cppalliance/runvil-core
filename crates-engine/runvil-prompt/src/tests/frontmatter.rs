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

#[test]
fn trailing_yaml_fence_appends_to_top_frontmatter_and_strips_from_body() {
    //  1: ---
    //  2: name: split
    //  3: description: Top description
    //  4: ---
    //  5:
    //  6: ## Run
    //  7:
    //  8: Body text.
    //  9:
    // 10: ```yaml
    // 11: runvil: 0
    // 12: uses: [web]
    // 13: max_tool_iterations: 12
    // 14: ```
    let src = concat!(
        "---\n",
        "name: split\n",
        "description: Top description\n",
        "---\n",
        "\n",
        "## Run\n",
        "\n",
        "Body text.\n",
        "\n",
        "```yaml\n",
        "runvil: 0\n",
        "uses: [web]\n",
        "max_tool_iterations: 12\n",
        "```\n",
    );
    let prompt = parse_ok(src);
    assert_eq!(prompt.frontmatter().name(), "split");
    assert_eq!(prompt.frontmatter().description(), "Top description");
    assert_eq!(prompt.frontmatter().runvil(), Some(0));
    assert_eq!(prompt.frontmatter().uses().len(), 1);
    assert_eq!(prompt.frontmatter().uses()[0].id().to_string(), "web");
    assert_eq!(
        prompt.frontmatter().max_tool_iterations(),
        NonZeroU32::new(12)
    );
    assert_eq!(prompt.sections.len(), 1);
    assert_eq!(prompt.sections[0].prose(), "Body text.");
    assert_eq!(prompt.sections[0].markdown(), "Body text.");
    assert_eq!(prompt.source(), src);
    assert_eq!(
        crate::detail::key_line(&prompt, "name").map(NonZeroU32::get),
        Some(2)
    );
    assert_eq!(
        crate::detail::key_line(&prompt, "runvil").map(NonZeroU32::get),
        Some(11)
    );
    assert_eq!(
        crate::detail::key_line(&prompt, "uses").map(NonZeroU32::get),
        Some(12)
    );
}

#[test]
fn trailing_yaml_fence_works_without_top_frontmatter_and_preserves_body_lines() {
    //  1: # Title
    //  2:
    //  3: ## Run
    //  4:
    //  5: Say hi.
    //  6:
    //  7: ```lua
    //  8: return prose
    //  9: ```
    // 10:
    // 11: ```yaml
    // 12: name: tail_only
    // 13: description: All metadata at the end
    // 14: runvil: 0
    // 15: ```
    let src = concat!(
        "# Title\n",
        "\n",
        "## Run\n",
        "\n",
        "Say hi.\n",
        "\n",
        "```lua\n",
        "return prose\n",
        "```\n",
        "\n",
        "```yaml\n",
        "name: tail_only\n",
        "description: All metadata at the end\n",
        "runvil: 0\n",
        "```\n",
    );
    let prompt = parse_ok(src);
    assert_eq!(prompt.frontmatter().name(), "tail_only");
    assert_eq!(
        prompt.frontmatter().description(),
        "All metadata at the end"
    );
    assert_eq!(prompt.frontmatter().runvil(), Some(0));
    assert_eq!(prompt.sections.len(), 1);
    let section = &prompt.sections[0];
    assert_eq!(section.name(), "Run");
    assert_eq!(section.markdown_line().get(), 5);
    assert_eq!(section.markdown(), "Say hi.\n\n```lua\nreturn prose\n```");
    assert!(matches!(
        section.blocks(),
        [Block::Prose { text, line }, Block::Lua(program)]
            if text == "Say hi." && line.get() == 5 && program.source_line().get() == 8
    ));
    assert_eq!(
        crate::detail::key_line(&prompt, "runvil").map(NonZeroU32::get),
        Some(14)
    );
}

#[test]
fn trailing_yaml_handles_empty_top_empty_tail_keep_chomping_and_tail_only_file() {
    // Empty top header with all keys in the tail (`name: x` sits on line 9).
    let empty_top = "---\n---\n\n## S\n\np\n\n```yaml\nname: x\ndescription: d\nrunvil: 0\n```\n";
    let prompt = parse_ok(empty_top);
    assert_eq!(prompt.frontmatter().name(), "x");
    assert_eq!(
        crate::detail::key_line(&prompt, "name").map(NonZeroU32::get),
        Some(9)
    );

    // Empty trailing yaml fence is stripped without altering top frontmatter.
    let empty_tail = "---\nname: x\ndescription: d\n---\n\n## S\n\np\n\n```yaml\n```\n";
    let prompt = parse_ok(empty_tail);
    assert_eq!(prompt.sections[0].prose(), "p");
    assert_eq!(prompt.sections[0].markdown(), "p");

    // A `|+` keep-chomping block scalar at the end of top frontmatter must not
    // absorb the blank padding lines used to align the tail's line numbers.
    let keep_chomp = concat!(
        "---\n",
        "name: x\n",
        "description: |+\n",
        "  first\n",
        "  second\n",
        "---\n",
        "\n",
        "## S\n",
        "\n",
        "p\n",
        "\n",
        "```yaml\n",
        "runvil: 0\n",
        "```\n",
    );
    let prompt = parse_ok(keep_chomp);
    assert_eq!(prompt.frontmatter().description(), "first\nsecond\n");
    assert_eq!(prompt.frontmatter().runvil(), Some(0));

    // A file containing only a trailing yaml fence parses with zero sections.
    let only_fence = "```yaml\nname: x\ndescription: d\nrunvil: 0\n```";
    let prompt = parse_ok(only_fence);
    assert_eq!(prompt.frontmatter().name(), "x");
    assert!(prompt.sections.is_empty());

    // A trailing yaml fence immediately after the closing `---` with zero body lines.
    let adjacent = "---\nname: x\n---\n```yaml\ndescription: d\n```\n";
    let prompt = parse_ok(adjacent);
    assert_eq!(prompt.frontmatter().description(), "d");
    assert_eq!(
        crate::detail::key_line(&prompt, "description").map(NonZeroU32::get),
        Some(5)
    );
}

#[test]
fn trailing_yaml_errors_report_exact_file_line_and_column() {
    // Syntax error inside the tail (split across top and tail).
    // 10: ```yaml
    // 11: uses: [a, b}
    let syntax_src = concat!(
        "---\n",            // 1
        "name: x\n",        // 2
        "description: d\n", // 3
        "---\n",            // 4
        "\n",               // 5
        "## S\n",           // 6
        "\n",               // 7
        "p\n",              // 8
        "\n",               // 9
        "```yaml\n",        // 10
        "uses: [a, b}\n",   // 11
        "```\n",            // 12
    );
    let error = parse_err(syntax_src);
    assert_eq!(error.code, ErrorCode::FrontmatterInvalid);
    assert_eq!(location(&error), Some(("prompt", 11, 12, 11, 12)));
    assert!(
        error.message.contains("at line 11 column 12"),
        "{}",
        error.message
    );
    assert!(
        error.message.contains("at line 11 column 7"),
        "{}",
        error.message
    );

    // Schema error inside a tail-only prompt (no top `---`).
    //  5: ```yaml
    //  6: name: 9bad
    let schema_src = concat!(
        "## S\n",           // 1
        "\n",               // 2
        "p\n",              // 3
        "\n",               // 4
        "```yaml\n",        // 5
        "name: 9bad\n",     // 6
        "description: d\n", // 7
        "```\n",            // 8
    );
    let error = parse_err(schema_src);
    assert_eq!(error.code, ErrorCode::FrontmatterInvalid);
    assert_eq!(location(&error), Some(("prompt", 6, 7, 6, 7)));
    assert!(
        error.message.contains("at line 6 column 7"),
        "{}",
        error.message
    );

    // Unknown field inside the tail points at the tail key's line and column.
    let unknown_src = concat!(
        "---\n",            // 1
        "name: x\n",        // 2
        "description: d\n", // 3
        "---\n",            // 4
        "\n",               // 5
        "## S\n",           // 6
        "\n",               // 7
        "```yaml\n",        // 8
        "runvil: 0\n",      // 9
        "unknown_key: 1\n", // 10
        "```\n",            // 11
    );
    let error = parse_err(unknown_src);
    assert_eq!(error.code, ErrorCode::FrontmatterInvalid);
    assert_eq!(location(&error), Some(("prompt", 10, 1, 10, 1)));
    assert!(
        error.message.contains("unknown field `unknown_key`"),
        "{}",
        error.message
    );
    assert!(
        error.message.contains("at line 10 column 1"),
        "{}",
        error.message
    );

    // Invalid contract entry inside the tail points at the offending scalar's line and column.
    let bad_pack_src = concat!(
        "---\n",               // 1
        "name: x\n",           // 2
        "description: d\n",    // 3
        "---\n",               // 4
        "\n",                  // 5
        "## S\n",              // 6
        "\n",                  // 7
        "```yaml\n",           // 8
        "uses:\n",             // 9
        "  - not a Pack id\n", // 10
        "```\n",               // 11
    );
    let error = parse_err(bad_pack_src);
    assert_eq!(error.code, ErrorCode::FrontmatterInvalid);
    assert_eq!(location(&error), Some(("prompt", 10, 5, 10, 5)));
    assert!(
        error.message.contains("at line 10 column 5"),
        "{}",
        error.message
    );

    // Duplicate key across top header and tail is rejected as a duplicate field.
    let dup_src = concat!(
        "---\n",            // 1
        "name: x\n",        // 2
        "description: d\n", // 3
        "uses: [web]\n",    // 4
        "---\n",            // 5
        "\n",               // 6
        "## S\n",           // 7
        "\n",               // 8
        "```yaml\n",        // 9
        "uses: [std]\n",    // 10
        "```\n",            // 11
    );
    let error = parse_err(dup_src);
    assert_eq!(error.code, ErrorCode::FrontmatterInvalid);
    assert_eq!(location(&error), Some(("prompt", 10, 1, 11, 1)));
    assert!(
        error.message.contains("duplicate field `uses`"),
        "{}",
        error.message
    );
    assert!(
        error
            .message
            .contains("at line 10 (first declared at line 4)"),
        "{}",
        error.message
    );

    // Key-level refusal (`uses` duplicate Pack id) in the tail points at the tail line.
    let pack_src = concat!(
        "---\n",                   // 1
        "name: x\n",               // 2
        "description: d\n",        // 3
        "---\n",                   // 4
        "\n",                      // 5
        "## S\n",                  // 6
        "\n",                      // 7
        "```yaml\n",               // 8
        "uses: [web, acme/web]\n", // 9
        "```\n",                   // 10
    );
    let error = parse_err(pack_src);
    assert_eq!(error.code, ErrorCode::FrontmatterInvalid);
    assert_eq!(location(&error), Some(("prompt", 9, 1, 10, 1)));

    // `prompts:` declared in the tail locates a missing linked prompt on the tail line.
    let linked_src = concat!(
        "---\n",                   // 1
        "name: x\n",               // 2
        "description: d\n",        // 3
        "---\n",                   // 4
        "\n",                      // 5
        "## S\n",                  // 6
        "\n",                      // 7
        "```yaml\n",               // 8
        "prompts: [missing.md]\n", // 9
        "```\n",                   // 10
    );
    let error = Prompt::parse(
        &|name: &str| match name {
            "main.md" => Ok(linked_src.to_owned()),
            _ => Err(runvil_types::make_failure_error(
                ErrorCode::NotFound,
                format!("no prompt named {name}"),
            )),
        },
        "main.md",
    )
    .expect_err("missing linked prompt must fail");
    assert_eq!(error.code, ErrorCode::NotFound);
    assert_eq!(location(&error), Some(("main.md", 9, 1, 10, 1)));

    // `check_version` reports unsupported `runvil` declared in the tail on its tail line.
    let version_src = concat!(
        "---\n",            // 1
        "name: x\n",        // 2
        "description: d\n", // 3
        "---\n",            // 4
        "\n",               // 5
        "## S\n",           // 6
        "\n",               // 7
        "```yaml\n",        // 8
        "runvil: 99\n",     // 9
        "```\n",            // 10
    );
    let prompt = parse_ok(version_src);
    let error = prompt
        .check_version()
        .expect_err("version 99 must be refused");
    assert_eq!(error.code, ErrorCode::UnsupportedVersion);
    assert_eq!(location(&error), Some(("prompt", 9, 1, 10, 1)));
}

#[test]
fn trailing_yaml_above_thematic_break_or_other_content_stays_markdown() {
    // A thematic break below a yaml fence keeps it as ordinary Markdown, not frontmatter.
    for rule in ["---", "***", "___"] {
        let src = format!(
            "---\nname: x\ndescription: d\n---\n\n## S\n\n```yaml\nnot_a_real_field: 1\n```\n\n{rule}\n"
        );
        let prompt = parse_ok(&src);
        assert!(
            prompt.sections[0]
                .markdown()
                .contains("not_a_real_field: 1"),
            "rule {rule} below yaml fence must keep it in body"
        );
    }

    // A thematic break ABOVE the trailing yaml fence still allows it as frontmatter.
    let below_rule = concat!(
        "---\n",
        "name: x\n",
        "description: d\n",
        "---\n",
        "\n",
        "## S\n",
        "\n",
        "```lua\n",
        "return 1\n",
        "```\n",
        "\n",
        "---\n",
        "\n",
        "```yaml\n",
        "runvil: 0\n",
        "```\n",
    );
    let prompt = parse_ok(below_rule);
    assert_eq!(prompt.frontmatter().runvil(), Some(0));
    assert!(!prompt.sections[0].markdown().contains("runvil: 0"));

    // Trailing prose or a link reference definition below a yaml fence keeps it in body.
    for after in ["\nAfter.\n", "\n[ref]: https://example.com\n"] {
        let src = format!(
            "---\nname: x\ndescription: d\n---\n\n## S\n\n```yaml\nnot_a_real_field: 1\n```\n{after}"
        );
        let prompt = parse_ok(&src);
        assert!(
            prompt.sections[0]
                .markdown()
                .contains("not_a_real_field: 1"),
            "content {after:?} below yaml fence must keep it in body"
        );
    }

    // Nested or non-exact yaml fences stay ordinary Markdown.
    for non_tail in [
        "> ```yaml\n> not_a_real_field: 1\n> ```\n",
        "- ```yaml\n  not_a_real_field: 1\n  ```\n",
        "````markdown\n```yaml\nnot_a_real_field: 1\n```\n````\n",
        "~~~yaml\nnot_a_real_field: 1\n~~~\n",
        " ```yaml\nnot_a_real_field: 1\n ```\n",
        "```yaml \nnot_a_real_field: 1\n```\n",
        "```YAML\nnot_a_real_field: 1\n```\n",
        "```yml\nnot_a_real_field: 1\n```\n",
    ] {
        let src = format!("---\nname: x\ndescription: d\n---\n\n## S\n\n{non_tail}");
        let prompt = parse_ok(&src);
        assert!(
            prompt.sections[0]
                .markdown()
                .contains("not_a_real_field: 1"),
            "non-exact fence {non_tail:?} must stay in body"
        );
    }
}

#[test]
fn unclosed_or_malformed_closer_on_trailing_yaml_fence_fails_at_its_line() {
    // Unclosed exact column-0 ```yaml at EOF fails on its opening line (line 7).
    let unclosed = "---\nname: x\ndescription: d\n---\n\n## S\n```yaml\nrunvil: 0\n";
    let error = parse_err(unclosed);
    assert_eq!(error.code, ErrorCode::FrontmatterInvalid);
    assert_eq!(
        error.message,
        "trailing yaml frontmatter fence was not closed with ```"
    );
    assert_eq!(location(&error), Some(("prompt", 7, 1, 7, 8)));

    // Malformed closer on exact column-0 ```yaml fails on the closing line (line 9).
    for bad_closer in ["  ```", "``` ", "````"] {
        let src = format!(
            "---\nname: x\ndescription: d\n---\n\n## S\n```yaml\nrunvil: 0\n{bad_closer}\n"
        );
        let error = parse_err(&src);
        assert_eq!(error.code, ErrorCode::FrontmatterInvalid, "{bad_closer:?}");
        assert_eq!(
            error.message,
            "trailing yaml frontmatter fence closing line must be exactly ```"
        );
        let end_col = u32::try_from(bad_closer.len()).expect("short") + 1;
        assert_eq!(
            location(&error),
            Some(("prompt", 9, 1, 9, end_col)),
            "{bad_closer:?}"
        );
    }
}

#[test]
fn trailing_yaml_handles_crlf_bare_cr_bom_and_trailing_blank_lines() {
    for end in ["\n", "\r\n", "\r"] {
        let src = format!(
            "\u{feff}## S{end}{end}Body.{end}{end}```yaml{end}name: x{end}description: d{end}runvil: 0{end}```{end}{end}  \t{end}"
        );
        let prompt = parse_ok(&src);
        assert_eq!(prompt.frontmatter().name(), "x");
        assert_eq!(prompt.frontmatter().description(), "d");
        assert_eq!(prompt.frontmatter().runvil(), Some(0));
        assert_eq!(prompt.sections[0].prose(), "Body.");
        assert_eq!(
            crate::detail::key_line(&prompt, "runvil").map(NonZeroU32::get),
            Some(8)
        );
    }
}

#[test]
fn duplicate_top_level_keys_in_header_or_tail_report_both_lines() {
    // Duplicate inside the opening header (lines 4 and 5).
    let top_dup = concat!(
        "---\n",            // 1
        "name: x\n",        // 2
        "description: d\n", // 3
        "models: {}\n",     // 4
        "models: {}\n",     // 5
        "---\n",            // 6
    );
    let err = parse_err(top_dup);
    assert_eq!(err.code, ErrorCode::FrontmatterInvalid);
    assert_eq!(location(&err), Some(("prompt", 5, 1, 6, 1)));
    assert!(
        err.message
            .contains("duplicate field `models` at line 5 (first declared at line 4)"),
        "{}",
        err.message
    );

    // Duplicate inside the trailing yaml fence (lines 7 and 8).
    let tail_dup = concat!(
        "## S\n",           // 1
        "\n",               // 2
        "Body.\n",          // 3
        "\n",               // 4
        "```yaml\n",        // 5
        "name: x\n",        // 6
        "description: a\n", // 7
        "description: b\n", // 8
        "```\n",            // 9
    );
    let err = parse_err(tail_dup);
    assert_eq!(err.code, ErrorCode::FrontmatterInvalid);
    assert_eq!(location(&err), Some(("prompt", 8, 1, 9, 1)));
    assert!(
        err.message
            .contains("duplicate field `description` at line 8 (first declared at line 7)"),
        "{}",
        err.message
    );
}

#[test]
fn model_key_line_tracks_block_flow_quoted_and_tail_role_declarations() {
    // Block mapping in opening header with comments, nested keys, and quoted role names.
    let block_src = concat!(
        "---\n",                           // 1
        "name: x\n",                       // 2
        "description: d\n",                // 3
        "runvil: 0\n",                     // 4
        "models:\n",                       // 5
        "  # primary tier\n",              // 6
        "  default:\n",                    // 7
        "    min_context: 4096\n",         // 8
        "  \"strong\":\n",                 // 9
        "    thinking: true\n",            // 10
        "  'fast': { thinking: false }\n", // 11
        "---\n",                           // 12
    );
    let prompt = parse_ok(block_src);
    let role_line = |role: &str| crate::detail::model_key_line(&prompt, role).map(NonZeroU32::get);
    assert_eq!(role_line("default"), Some(7));
    assert_eq!(role_line("strong"), Some(9));
    assert_eq!(role_line("fast"), Some(11));
    assert_eq!(role_line("creative"), None);

    // Multiline flow mapping inside a trailing yaml fence with custom job names.
    let flow_src = concat!(
        "---\n",                                   // 1
        "name: x\n",                               // 2
        "description: d\n",                        // 3
        "---\n",                                   // 4
        "\n",                                      // 5
        "## S\n",                                  // 6
        "\n",                                      // 7
        "```yaml\n",                               // 8
        "runvil: 0\n",                             // 9
        "models: {\n",                             // 10
        "  \"writer\": { min_context: 16384 },\n", // 11
        "  judge: { thinking: false }\n",          // 12
        "}\n",                                     // 13
        "```\n",                                   // 14
    );
    let flow = parse_ok(flow_src);
    let flow_line = |role: &str| crate::detail::model_key_line(&flow, role).map(NonZeroU32::get);
    assert_eq!(flow_line("writer"), Some(11));
    assert_eq!(flow_line("judge"), Some(12));
    assert_eq!(flow_line("default"), None);
}

fn check_site(error: &runvil_types::Error, file: &str, line: u32, name: Option<&str>) {
    assert_eq!(error.code, ErrorCode::FrontmatterInvalid);
    let at = error.at.as_ref().unwrap();
    assert_eq!((at.file.as_str(), at.start_line.get()), (file, line));
    assert_eq!(
        error
            .facts
            .get(&runvil_types::ErrorFact::Name)
            .and_then(|v| v.as_str()),
        name
    );
}

fn parse_graph(files: &[(&str, &str)], entry: &str) -> Result<Prompt> {
    let map: std::collections::BTreeMap<String, String> = files
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect();
    Prompt::parse(
        &move |name: &str| {
            map.get(name)
                .cloned()
                .ok_or_else(|| runvil_types::Error::from_text(ErrorCode::NotFound, name))
        },
        entry,
    )
}

#[test]
fn linked_capabilities_keep_each_first_role_line_and_locate_bad_list_items() {
    use crate::ModelCapability::{ImageInput, ImageOutput, TextOutput, Tools};

    let root = "---\nname: root\ndescription: d\nprompts: [branch.md, leaf.md]\nmodels:\n  reviewer: { requires: [vision, no-tools] }\n---\n";
    let branch = "---\nname: branch\ndescription: d\nprompts: [leaf.md]\n---\n";
    let parse = |declaration: &str| {
        let leaf = format!(
            "## Review\n\n```yaml\nname: leaf\ndescription: d\nmodels:\n  reviewer: {declaration}\n```\n"
        );
        parse_graph(
            &[("root.md", root), ("branch.md", branch), ("leaf.md", &leaf)],
            "root.md",
        )
    };
    for (item, reason) in [
        ("vision", "duplicate"),
        ("tools", "tools"),
        ("null", "null"),
    ] {
        let err = parse(&format!("\n    requires:\n      - vision\n      - {item}")).unwrap_err();
        check_site(&err, "leaf.md", 10, None);
        assert_eq!(err.at.as_ref().unwrap().start_column.get(), 9);
        assert!(
            err.message.contains("models.reviewer.requires[1]") && err.message.contains(reason),
            "{err}"
        );
    }
    for declaration in ["{}", "{ requires: [] }"] {
        let graph = parse(declaration).unwrap();
        let reviewer = graph.model_requirements().get("reviewer").unwrap();
        assert_eq!(reviewer.locations().len(), 2);
        assert!(
            reviewer
                .capabilities()
                .map(|(ability, site)| { (ability, site.file(), site.line()) })
                .eq([
                    (TextOutput, "root.md", NonZeroU32::new(6)),
                    (Tools, "leaf.md", NonZeroU32::new(7)),
                    (ImageInput, "root.md", NonZeroU32::new(6)),
                ])
        );
    }
    let graph = parse("{ requires: [images, vision] }").unwrap();
    let reviewer = graph.model_requirements().get("reviewer").unwrap();
    let [root, leaf] = reviewer.locations() else {
        panic!("expected the root and linked declarations");
    };
    assert!(reviewer.capabilities().eq([
        (TextOutput, root),
        (Tools, leaf),
        (ImageInput, root),
        (ImageOutput, leaf),
    ]));
}

#[test]
fn list_declarations_report_local_and_linked_sources() {
    for declaration in [
        "default: { multiple: true }",
        "clerks: { multiple: false, min: 0 }",
        "clerks: { max: 4 }",
        "clerks: { multiple: true, max: 0 }",
        "clerks: { multiple: true, fallback: default }",
    ] {
        let source = format!("---\nname: root\ndescription: d\nmodels:\n  {declaration}\n---\n");
        let err = parse_graph(&[("root.md", &source)], "root.md").unwrap_err();
        check_site(&err, "root.md", 5, None);
    }
    let root = "---\nname: root\ndescription: d\nprompts: [a.md]\nmodels:\n  clerks: { multiple: true, min: 0 }\n---\n";
    let linked = "---\nname: first\ndescription: d\nprompts: [b.md]\nmodels:\n  clerks: { multiple: true, min: 3 }\n---\n";
    let parse = |role: &str| {
        let tail = format!("```yaml\nname: leaf\ndescription: d\nmodels:\n  {role}\n```\n");
        parse_graph(
            &[("root.md", root), ("a.md", linked), ("b.md", &tail)],
            "root.md",
        )
    };
    let graph = parse("clerks: { multiple: true, max: 3 }").unwrap();
    let req = graph.model_requirements().get("clerks").unwrap();
    assert_eq!(
        (req.multiple(), req.min(), req.max()),
        (true, Some(3), Some(3))
    );
    for (role, other) in [
        ("clerks: {}", "root.md:6"),
        ("clerks: { multiple: true, max: 2 }", "a.md:6"),
        ("judge: { fallback: clerks }", "root.md:6"),
    ] {
        let err = parse(role).unwrap_err();
        check_site(&err, "b.md", 5, Some("leaf"));
        assert!(
            err.message.contains("b.md:5") && err.message.contains(other),
            "{err}"
        );
    }
}

#[test]
fn graph_model_requirements_merge_validate_fallbacks_and_report_dual_sources() {
    // Parent declares writer (16K), child raises writer to 64K and declares judge fallback -> writer.
    let root_src = concat!(
        "---\n",                              // 1
        "name: root\n",                       // 2
        "description: root\n",                // 3
        "runvil: 0\n",                        // 4
        "prompts: [child.md]\n",              // 5
        "models:\n",                          // 6
        "  writer: { min_context: 16384 }\n", // 7
        "---\n",                              // 8
    );
    let child_src = concat!(
        "---\n",                                              // 1
        "name: child\n",                                      // 2
        "description: child\n",                               // 3
        "runvil: 0\n",                                        // 4
        "models:\n",                                          // 5
        "  writer: { min_context: 65536, thinking: true }\n", // 6
        "  judge: { fallback: writer }\n",                    // 7
        "---\n",                                              // 8
    );
    let graph = parse_graph(&[("root.md", root_src), ("child.md", child_src)], "root.md")
        .expect("parent + child graph parses cleanly");
    let writer = graph
        .model_requirements()
        .get("writer")
        .expect("writer merged");
    assert_eq!(writer.min_context(), NonZeroU32::new(65536));
    assert_eq!(
        writer
            .min_context_site()
            .map(crate::ModelDeclarationSite::file),
        Some("child.md")
    );
    assert_eq!(
        writer
            .min_context_site()
            .and_then(crate::ModelDeclarationSite::line)
            .map(NonZeroU32::get),
        Some(6)
    );
    assert_eq!(writer.thinking(), Some(true));
    assert_eq!(
        writer
            .thinking_site()
            .map(crate::ModelDeclarationSite::file),
        Some("child.md")
    );
    assert_eq!(writer.locations().len(), 2);
    assert_eq!(
        graph
            .model_requirements()
            .get("judge")
            .and_then(|r| r.fallback())
            .map(runvil_types::ModelRole::as_str),
        Some("writer")
    );

    // A child declaring fallback -> writer (declared only by its parent) parses in the parent graph
    // but fails when parsed standalone.
    let orphan_child = concat!(
        "---\n",
        "name: orphan\n",
        "description: orphan\n",
        "runvil: 0\n",
        "models:\n",
        "  judge: { fallback: writer }\n",
        "---\n",
    );
    let parent_with_orphan = concat!(
        "---\n",
        "name: parent\n",
        "description: parent\n",
        "runvil: 0\n",
        "prompts: [orphan.md]\n",
        "models:\n",
        "  writer: {}\n",
        "---\n",
    );
    assert!(
        parse_graph(
            &[
                ("parent.md", parent_with_orphan),
                ("orphan.md", orphan_child)
            ],
            "parent.md",
        )
        .is_ok()
    );
    let child_alone = parse_graph(&[("orphan.md", orphan_child)], "orphan.md")
        .expect_err("standalone child lacks writer declaration");
    check_site(&child_alone, "orphan.md", 6, Some("orphan"));
    assert!(child_alone.message.contains("writer"), "{child_alone}");

    // Default cannot declare a fallback.
    let bad_default = concat!(
        "---\n",
        "name: bad\n",
        "description: d\n",
        "runvil: 0\n",
        "models:\n",
        "  writer: {}\n",
        "  default: { fallback: writer }\n",
        "---\n",
    );
    let err = parse_graph(&[("bad.md", bad_default)], "bad.md")
        .expect_err("default cannot declare fallback");
    // A rejected header has not supplied a validated prompt name yet.
    check_site(&err, "bad.md", 7, None);
    assert!(err.message.contains("default"), "{err}");
    let self_reference = bad_default
        .replace("default:", "editor:")
        .replace("fallback: writer", "fallback: editor");
    let err = parse_graph(&[("self.md", &self_reference)], "self.md").unwrap_err();
    check_site(&err, "self.md", 7, None);
    assert!(err.message.contains("itself"));

    // Contradictory thinking across root and child names both files and lines.
    let conflict_child = concat!(
        "---\n",
        "name: c\n",
        "description: d\n",
        "runvil: 0\n",
        "models:\n",
        "  writer: { thinking: false }\n",
        "---\n",
    );
    let conflict_root = concat!(
        "---\n",
        "name: r\n",
        "description: d\n",
        "runvil: 0\n",
        "prompts: [c.md]\n",
        "models:\n",
        "  writer: { thinking: true }\n",
        "---\n",
    );
    let err = parse_graph(&[("r.md", conflict_root), ("c.md", conflict_child)], "r.md")
        .expect_err("conflicting thinking must fail");
    check_site(&err, "c.md", 6, Some("c"));
    assert!(err.message.contains("r.md:7"), "{err}");
    assert!(err.message.contains("c.md:6"), "{err}");

    // Disagreeing fallback across root and child names both files.
    let fb_root = concat!(
        "---\n",
        "name: r\n",
        "description: d\n",
        "runvil: 0\n",
        "prompts: [c.md]\n",
        "models:\n",
        "  writer: {}\n",
        "  judge: { fallback: writer }\n",
        "---\n",
    );
    let fb_child = concat!(
        "---\n",
        "name: c\n",
        "description: d\n",
        "runvil: 0\n",
        "models:\n",
        "  judge: {}\n",
        "---\n",
    );
    let err = parse_graph(&[("r.md", fb_root), ("c.md", fb_child)], "r.md")
        .expect_err("disagreeing fallback must fail");
    check_site(&err, "c.md", 6, Some("c"));
    assert!(err.message.contains("r.md:8"), "{err}");
    assert!(err.message.contains("c.md:6"), "{err}");

    // Two-hop cycle across root and child fails at parse time.
    let cyc_root = concat!(
        "---\n",
        "name: r\n",
        "description: d\n",
        "runvil: 0\n",
        "prompts: [c.md]\n",
        "models:\n",
        "  a: { fallback: b }\n",
        "---\n",
    );
    let cyc_child = concat!(
        "---\n",
        "name: c\n",
        "description: d\n",
        "runvil: 0\n",
        "models:\n",
        "  b: { fallback: a }\n",
        "---\n",
    );
    let err = parse_graph(&[("r.md", cyc_root), ("c.md", cyc_child)], "r.md")
        .expect_err("fallback cycle must fail");
    check_site(&err, "r.md", 7, Some("r"));
    assert!(err.message.contains("a -> b -> a"), "{err}");

    // Role `description` merges in graph order (entry prompt wins over child;
    // child fills when entry omits it), and empty/whitespace descriptions fail.
    let desc_root = concat!(
        "---\n",
        "name: r\n",
        "description: d\n",
        "runvil: 0\n",
        "prompts: [c.md]\n",
        "models:\n",
        "  writer: { description: Draft and revise the article. }\n",
        "  judge: {}\n",
        "---\n",
    );
    let desc_child = concat!(
        "---\n",
        "name: c\n",
        "description: d\n",
        "runvil: 0\n",
        "models:\n",
        "  writer: { description: Generic child writer. }\n",
        "  judge: { description: Fact-check each claim. }\n",
        "---\n",
    );
    let desc_graph = parse_graph(&[("r.md", desc_root), ("c.md", desc_child)], "r.md")
        .expect("role descriptions parse and merge");
    assert_eq!(
        desc_graph
            .model_requirements()
            .get("writer")
            .and_then(crate::ModelRequirement::description),
        Some("Draft and revise the article.")
    );
    assert_eq!(
        desc_graph
            .model_requirements()
            .get("judge")
            .and_then(crate::ModelRequirement::description),
        Some("Fact-check each claim.")
    );

    let blank_desc = concat!(
        "---\n",
        "name: bad\n",
        "description: d\n",
        "runvil: 0\n",
        "models:\n",
        "  writer: { description: \"   \" }\n",
        "---\n",
    );
    assert_eq!(
        parse_graph(&[("bad.md", blank_desc)], "bad.md")
            .expect_err("blank role description must fail")
            .code,
        ErrorCode::FrontmatterInvalid
    );
}
