//! Section fence tests: exact `lua` fences around section prose and their
//! compile failures.

use super::*;
use runvil_lua::LuaProgram;

#[test]
fn lua_fence_separated_from_prose() {
    let body = "```lua\nreturn 42\n```\n\nActual prose here.";
    let p = parse_ok(&PromptSource::new().prose("S", body).build());
    assert_eq!(
        p.sections[0].prologue().map(LuaProgram::source),
        Some("return 42")
    );
    assert_eq!(p.sections[0].prose(), "Actual prose here.");
    assert!(p.sections[0].epilog().is_none());
}

#[test]
fn section_compiles_prologue_and_epilog_around_prose() {
    let src = "---\r\nname: x\r\ndescription: d\r\n---\r\n\r\n## Transform\r\n\r\n \t\r\n```lua\r\nvar.before = args\r\n```\r\n\r\nAsk about {{var.before}}.\r\n\r\n```lua\r\nreturn reply\r\n```\r\n";
    let prompt = parse_ok(src);
    let section = prompt.entry().expect("has sections");

    assert_eq!(
        section.prologue().map(LuaProgram::source),
        Some("var.before = args")
    );
    assert_eq!(section.prose(), "Ask about {{var.before}}.");
    assert_eq!(
        section.epilog().map(LuaProgram::source),
        Some("return reply")
    );
}

#[test]
fn section_compiles_epilog_after_prose_without_prologue() {
    let body = "Ask the model.\n\n```lua\nreturn reply\n```";
    let prompt = parse_ok(&PromptSource::new().prose("Transform", body).build());
    let section = prompt.entry().expect("has sections");

    assert!(section.prologue().is_none());
    assert_eq!(section.prose(), "Ask the model.");
    assert_eq!(
        section.epilog().map(LuaProgram::source),
        Some("return reply")
    );
}

#[test]
fn exact_middle_lua_fences_become_compiled_blocks() {
    let body = "Before.\n\n```lua\nvar.mid = 1\n```\n\nAfter.";
    let prompt = parse_ok(&PromptSource::new().prose("S", body).build());
    let section = prompt.entry().expect("has sections");

    assert!(section.prologue().is_none());
    assert!(section.epilog().is_none());
    assert_eq!(section.prose(), "After.");
    assert_eq!(section.blocks.len(), 3);
    match &section.blocks[0] {
        Block::Prose { text, .. } => assert_eq!(text, "Before."),
        other => panic!("expected leading prose, got {other:?}"),
    }
    match &section.blocks[1] {
        Block::Lua(program) => assert_eq!(program.source(), "var.mid = 1"),
        other => panic!("expected lua block, got {other:?}"),
    }
    match &section.blocks[2] {
        Block::Prose { text, .. } => assert_eq!(text, "After."),
        other => panic!("expected trailing prose, got {other:?}"),
    }
}

#[test]
fn invalid_middle_lua_fence_fails_parse() {
    let body = "Before.\n\n```lua\nnot valid lua =\n```\n\nAfter.";
    let err = parse_err(&PromptSource::new().prose("S", body).build());
    assert_eq!(err.code, ErrorCode::LuaCompile);
}

#[test]
fn one_exact_fence_is_the_prologue_and_two_can_surround_empty_prose() {
    let prompt = parse_ok(&one_section("var.x = 1"));
    let entry = prompt.entry().expect("has sections");
    assert!(entry.prologue().is_some());
    assert!(entry.epilog().is_none());

    // With a blank line between the two fences, and with none.
    for two in [
        "```lua\nvar.x = 1\n```\n\n```lua\nreturn reply\n```",
        "```lua\nvar.x = 1\n```\n```lua\nreturn reply\n```",
    ] {
        let prompt = parse_ok(&PromptSource::new().prose("S", two).build());
        let entry = prompt.entry().expect("has sections");
        assert_eq!(entry.prose(), "", "{two:?}");
        assert!(entry.prologue().is_some(), "{two:?}");
        assert!(entry.epilog().is_some(), "{two:?}");
    }
}

#[test]
fn non_exact_openers_lookalikes_label_near_misses_and_bad_closers_fail_in_a_section() {
    assert_fence_refusals(|content| {
        format!("---\nname: x\ndescription: d\n---\n\n## S\n\n{content}\n")
    });
}

#[test]
fn non_lua_fences_and_fewer_markers_stay_in_prose() {
    // A Lookalike has three or more markers and then `lua`. Fewer markers
    // before `lua`, or three markers before another label, is prose.
    for content in [
        "`lua` blocks run in order.",
        "``lua`` is the only label.",
        "~~lua",
        "Intro.\n\n    ```python\n    print(1)\n    ```",
        "```\nreturn 1\n```",
        "```json\n{}\n```",
        "```text lua\nreturn 1\n```",
        "```moonlua\nreturn 1\n```",
        "Here is code:\n\n```python\nprint(1)\n```",
    ] {
        let src = format!("---\nname: x\ndescription: d\n---\n\n## S\n\n{content}\n");
        let prompt = parse_ok(&src);
        let entry = prompt.entry().expect("has sections");
        assert!(entry.prologue().is_none(), "{src:?}");
        assert!(entry.epilog().is_none(), "{src:?}");
        assert_eq!(entry.prose(), content, "{src:?}");
    }
}

#[test]
fn a_lookalike_line_and_a_bad_closing_line_report_whichever_comes_first() {
    let lookalike = "Intro.\n\n    ```lua";
    let fence = "```lua\nvar.a = 1\n````";
    for (content, message) in [
        (format!("{lookalike}\n\n{fence}"), OPENER_MESSAGE),
        (format!("{fence}\n\n{lookalike}"), CLOSER_MESSAGE),
    ] {
        let src = format!("---\nname: x\ndescription: d\n---\n\n## S\n\n{content}\n");
        let error = parse_err(&src);
        assert_eq!(error.code, ErrorCode::FenceInvalid, "{error}");
        assert_eq!(error.to_string(), message, "{src:?}");
    }
}

#[test]
fn closer_and_lookalike_errors_report_the_offending_line() {
    // `## S` is on line 6 and the content starts on line 8. Each span is
    // the offending line without its newline.
    for (content, message, line, end_column) in [
        (
            "```lua\nvar.a = 1\nvar.b = 2\n  ```\n",
            CLOSER_MESSAGE,
            11,
            6,
        ),
        (
            "Prose.\n\n    ```lua\n    return 1\n    ```\n",
            OPENER_MESSAGE,
            10,
            11,
        ),
    ] {
        let error = parse_err(&format!(
            "---\nname: x\ndescription: d\n---\n\n## S\n\n{content}"
        ));
        assert_eq!(error.code, ErrorCode::FenceInvalid, "{error}");
        assert_eq!(error.to_string(), message);
        assert_eq!(
            location(&error),
            Some(("prompt", line, 1, line, end_column)),
            "{error}"
        );
    }
}

#[test]
fn prose_skips_the_lua_diagnostic_label() {
    let shared: std::sync::Arc<str> = std::sync::Arc::from("Only prose.");
    let body = crate::sections::PromptBody {
        shared: &shared,
        frontmatter_lines: 9,
        file: "prompt",
        lua_openings: Vec::new(),
        rules: Vec::new(),
        preamble_start: 0,
    };
    let blocks = crate::fence::compile_section_blocks(
        &body,
        &shared,
        || -> &str { panic!("a prose section requested its Lua label") },
        10,
    )
    .expect("a prose section compiles");
    assert!(matches!(blocks.as_slice(), [crate::Block::Prose { .. }]));
}

#[test]
fn a_fence_split_that_disagrees_with_the_markdown_parser_is_an_internal_error() {
    // The parse refuses the four-backtick closing line before any split, so
    // only a direct split can reach the disagreement.
    let shared: std::sync::Arc<str> =
        std::sync::Arc::from("```lua\nvar.a = 1\n````\n\n```lua\nvar.b = 2\n```\n");
    let body = crate::sections::PromptBody {
        shared: &shared,
        frontmatter_lines: 9,
        file: "prompt",
        lua_openings: vec![0, 23],
        rules: Vec::new(),
        preamble_start: 0,
    };
    let Err(error) = crate::fence::compile_section_blocks(&body, &shared, || "S", 10) else {
        panic!("required a split failure, actual a split of {shared:?}");
    };
    assert_eq!(error.code, ErrorCode::Internal, "{error:?}");
    assert!(
        error
            .message
            .starts_with("internal invariant violated: parser: "),
        "{error:?}"
    );
}

#[test]
fn section_markers_inside_longer_fences_remain_prose() {
    let src =
        "---\nname: x\ndescription: d\n---\n\n## S\n\n````markdown\n```lua\nreturn 1\n```\n````\n";
    let prompt = parse_ok(src);

    let entry = prompt.entry().expect("has sections");
    assert!(entry.prologue().is_none());
    assert!(entry.epilog().is_none());
    assert!(entry.prose().contains("```lua"));
}

#[test]
fn lines_inside_another_fence_body_are_never_inspected() {
    for fence in [
        "````\nsome crap example\n```lua caca\nblahblah\n```\nmore\n````",
        "````\n```lua \nreturn 1\n```\n````",
        "````\n    ```lua\nreturn 1\n```\n````",
    ] {
        let src = format!("---\nname: x\ndescription: d\n---\n\n## S\n\n{fence}\n");
        let prompt = parse_ok(&src);
        let entry = prompt.entry().expect("has sections");
        assert!(entry.prologue().is_none());
        assert!(entry.epilog().is_none());
        assert_eq!(entry.prose(), fence);
    }
}

#[test]
fn malformed_section_phases_report_locations() {
    for (phase, content, expected_location) in [
        (
            "prologue",
            "```lua\nprivate_payload =\n```\n\nProse.",
            "section `Private section` prologue",
        ),
        (
            "epilog",
            "Prose.\n\n```lua\nprivate_payload =\n```",
            "section `Private section` epilog",
        ),
    ] {
        let src = PromptSource::new()
            .prose("Private section", content)
            .build();
        let error = parse_err(&src);
        assert_eq!(error.code, ErrorCode::LuaCompile, "{phase}: {error:?}");
        assert!(
            error.message.starts_with(&format!(
                "lua compilation error at {expected_location} (line "
            )),
            "{error:?}"
        );
    }
}

#[test]
fn unclosed_reserved_section_fences_are_location_errors() {
    for (content, phase) in [
        ("```lua\nreturn 1", "prologue"),
        ("Prose.\n\n```lua\nreturn reply", "epilog"),
    ] {
        let error = parse_err(&PromptSource::new().prose("S", content).build());
        assert!(error.to_string().contains(phase));
        assert!(error.to_string().contains("not closed"));
    }
    // A file that ends on the opening line, with no newline after it.
    let error = parse_err("---\nname: x\ndescription: d\n---\n\n## S\n\n```lua");
    assert_eq!(
        error.to_string(),
        "section `S` prologue `lua` fence is not closed"
    );
}

#[test]
fn backtick_lines_that_cannot_close_a_lua_fence_leave_it_unclosed() {
    for last_line in ["    ```", "``` x", "`` ", "\t\t"] {
        let src =
            format!("---\nname: x\ndescription: d\n---\n\n## S\n\n```lua\nreturn 1\n{last_line}\n");
        assert_fence_error(&src, "section `S` prologue `lua` fence is not closed");
    }
}
