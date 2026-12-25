//! Exit rules: the section walk's (fall-through, explicit return, a
//! `return` that gives no value, the generic result, prompts whose only
//! section is the preamble, the version gate, a caller code ending the run
//! as an internal error, cross-section store persistence) and the
//! `models.loop` shim's (the terminal reply, the model's clean empty exit
//! after tool work, and the empty rounds that raise `empty_model_reply`).

use runvil_engine_types::error::{ErrorCode, ErrorFact, SourceLoc};
use runvil_prompt::test_support::{PromptSource, one_section, prompt};

use super::fixtures::echo_tool;
use super::models_loop::{LOOP_TO_TEXT, loop_scenario};
use super::*;

fn finish_reason(error: &runvil_engine_types::error::Error) -> Option<&str> {
    error
        .facts
        .get(&ErrorFact::FinishReason)
        .and_then(Value::as_str)
}

#[test]
fn falls_through_and_explicit_return_and_generic_result() {
    let fall = prompt(
        "",
        &[("First", "local x = 1"), ("Second", "return \"second\"")],
    );
    assert_eq!(Scenario::new(fall).run().text(), "second");

    let stop = prompt(
        "",
        &[
            ("First", "return \"first\""),
            ("Second", "return \"unreached\""),
        ],
    );
    assert_eq!(Scenario::new(stop).run().text(), "first");
    assert_eq!(Scenario::one("local x = 1").run().text(), "done");
}

fn nothing_runs_after(first: &str) -> String {
    PromptSource::new()
        .prose(
            "First",
            &format!("```lua\n{first}\n```\n\n```lua\nerror('a later block must not run')\n```"),
        )
        .section("Second", "error('a later section must not run')")
        .build()
}

#[test]
fn a_return_with_no_value_ends_the_run_with_the_generic_result() {
    for ending in [
        "return",
        "return ...",
        "local function forward(...) return ... end\nreturn forward(...)",
        "return nil",
        "return nil, 'a second value is dropped'",
        "do return end",
        "local ready = false\nif not ready then return end\nerror('the rest of the block must not run')",
        "local missing\nreturn missing",
        "local function nothing() end\nreturn nothing()",
    ] {
        let trace = Scenario::new(nothing_runs_after(ending)).run();
        assert_eq!(trace.text(), "done", "{ending:?}");
    }
}

#[test]
fn a_return_of_varargs_after_a_store_write_ends_the_run() {
    let source = nothing_runs_after("store.write('note.txt', 'kept')\nreturn ...");
    let trace = Scenario::new(source).run();
    assert_eq!(trace.text(), "done");
    assert_eq!(trace.read("note.txt").expect("read"), "kept");
}

#[test]
fn only_fall_through_runs_the_next_library_block_after_a_call() {
    for (ending, expected) in [
        ("return ...", "true"),
        (
            "local function forward(...) return ... end\nreturn forward(...)",
            "true",
        ),
        ("return", "true"),
        ("return nil", "true"),
        ("if false then return ... end", "next"),
    ] {
        let source = PromptSource::new()
            .section("Main", "return require '/Lib'")
            .prose(
                "Lib",
                &format!(
                    "```lua\nassert(call('Child') == 'ready')\n{ending}\n```\n\n\
                     ```lua\nreturn 'next'\n```"
                ),
            )
            .section("### Child", "return 'ready'")
            .build();
        assert_eq!(Scenario::new(source).run().text(), expected, "{ending:?}");
    }
}

#[test]
fn a_return_of_an_engine_call_or_loop_that_gives_no_value_ends_the_run() {
    let trace = Scenario::new(nothing_runs_after("return store.write('note.txt', 'kept')")).run();
    assert_eq!(trace.text(), "done");
    assert_eq!(trace.read("note.txt").expect("read"), "kept");

    let source = nothing_runs_after("messages:user('ask the model')\nreturn models.loop()");
    let trace = loop_scenario(source)
        .chat(&ScriptedChat::new(vec![text_finish("all done", "stop")]))
        .run();
    assert_eq!(trace.text(), "done");
    assert_eq!(trace.turns(), 1);
}

#[test]
fn a_block_that_runs_off_its_end_or_returns_inside_a_function_lets_later_sections_run() {
    let source = PromptSource::new()
        .prose(
            "First",
            "```lua\nif false then return end\nvar.order = 'one'\n```\n\n\
             ```lua\nvar.order = var.order .. ',two'\n```",
        )
        .section("Second", "return var.order .. ',three'")
        .build();
    assert_eq!(Scenario::new(source).run().text(), "one,two,three");

    let source = prompt(
        "",
        &[
            (
                "First",
                "local function bare() return end
                 local function none() return nil end
                 bare()
                 local nothing = none()
                 pcall(function() return 'caught' end)
                 var.reached = 'first'",
            ),
            ("Second", "return var.reached .. ' then second'"),
        ],
    );
    assert_eq!(Scenario::new(source).run().text(), "first then second");
}

#[test]
fn sys_id_and_preamble_only_exit_rules() {
    let source = prompt(
        "",
        &[
            ("First", "local x = 1"),
            ("Second", "return tostring(sys.id)"),
        ],
    );
    assert_eq!(Scenario::new(source).run().text(), "0.1");

    let hello = PromptSource::new().preamble("return \"hello\"").build();
    assert_eq!(Scenario::new(hello).run().text(), "hello");
    let done = PromptSource::new().preamble("local x = 1").build();
    assert_eq!(Scenario::new(done).run().text(), "done");
}

fn ran_under(version: &str) -> String {
    one_section("return \"ran\"").replacen("runvil: 0\n", version, 1)
}

#[test]
fn version_gate_accepts_major_zero_and_refuses_unsupported_or_missing_versions() {
    assert_eq!(Scenario::new(ran_under("runvil: 0\n")).run().text(), "ran");

    for major in [1u32, 2, 3] {
        let trace = Scenario::new(ran_under(&format!("runvil: {major}\n"))).run();
        let message = format!("unsupported runvil version: {major} (this build supports major 0)");
        let mut expected = runvil_engine_types::error::Error::new(
            ErrorCode::UnsupportedVersion,
            message.clone(),
            format!(
                "prompt:4: {message}. {}",
                ErrorCode::UnsupportedVersion.prose()
            ),
        );
        expected.at = at_line(4);
        expected.facts.insert(ErrorFact::Name, Value::from("t"));
        assert_eq!(trace.error(), &expected, "major {major}");
        assert_eq!(
            trace.error().located_message(),
            format!("{message} (at prompt:4)")
        );
    }

    let trace = Scenario::new(ran_under("")).run();
    let error = trace.error();
    assert_eq!(error.code, ErrorCode::StructureInvalid);
    assert_eq!(error.at, None);
    assert_eq!(error.facts.get(&ErrorFact::Name), Some(&Value::from("t")));
    assert_eq!(
        error.located_message(),
        "not a runvil prompt: no runvil version (prompt t)"
    );
}

fn linking_under(version: &str, a: &str, b: &str) -> Scenario {
    let linked = |name: &str, version: &str| {
        PromptSource::new()
            .name(name)
            .section("Only", "return \"linked\"")
            .build()
            .replacen("runvil: 0\n", version, 1)
    };
    let listing = PromptSource::new()
        .front("prompts: [b.md, a.md]")
        .section("Only", "return \"ran\"")
        .build()
        .replacen("runvil: 0\n", version, 1);
    Scenario::new(listing)
        .prompt("a.md", linked("a", a))
        .prompt("b.md", linked("b", b))
}

#[test]
fn linked_prompt_version_gate_and_ordering() {
    let trace = linking_under("runvil: 0\n", "runvil: 0\n", "runvil: 2\n").run();
    let message = "unsupported runvil version: 2 (this build supports major 0)";
    let mut expected = runvil_engine_types::error::Error::new(
        ErrorCode::UnsupportedVersion,
        message,
        format!(
            "b.md:4: {message}. {}",
            ErrorCode::UnsupportedVersion.prose()
        ),
    );
    expected.at = Some(SourceLoc::line(
        "b.md",
        std::num::NonZeroU32::new(4).expect("4 is non-zero"),
    ));
    expected.facts.insert(ErrorFact::Name, Value::from("b"));
    assert_eq!(trace.error(), &expected);
    assert!(trace.events().is_empty());

    let trace = linking_under("runvil: 0\n", "", "runvil: 0\n").run();
    let error = trace.error();
    assert_eq!(error.code, ErrorCode::StructureInvalid);
    assert_eq!(
        error.located_message(),
        "not a runvil prompt: no runvil version (prompt a)"
    );
    assert!(error.prose.starts_with("a.md: not a runvil prompt"));
    assert!(error.prose.contains("runvil: 0") && !error.prose.contains("headings"));
    assert!(!ErrorCode::InvalidPath.prose().contains("relative path"));
    assert!(ErrorCode::InvalidRange.prose().contains("start <= end"));
    assert!(
        ErrorCode::ModelRequired
            .prose()
            .contains("Configure a model")
    );

    let refused = |scenario: Scenario| scenario.run().error().located_message();
    assert_eq!(
        refused(linking_under("runvil: 3\n", "runvil: 4\n", "runvil: 5\n")),
        "unsupported runvil version: 3 (this build supports major 0) (at prompt:4)"
    );
    assert_eq!(
        refused(linking_under("runvil: 0\n", "runvil: 4\n", "runvil: 5\n")),
        "unsupported runvil version: 4 (this build supports major 0) (at a.md:4)"
    );
    assert_eq!(
        linking_under("runvil: 0\n", "runvil: 0\n", "runvil: 0\n")
            .run()
            .text(),
        "ran"
    );
}

#[test]
fn caller_codes_cannot_be_forged_and_end_the_run_as_internal() {
    let source = one_section(
        "local ok, err = pcall(models.infer, 'a', 'b')
         assert(not ok and err.kind == 'lua', tostring(err))
         err.code = 'recorder_failed'
         err.message = 'the recorder refused the write'
         error(err)",
    );
    let trace = Scenario::new(source).run();
    let error = trace.error();
    assert_eq!(error.code, ErrorCode::LuaRuntime);
    assert!(
        error
            .located_message()
            .contains("models.infer takes (prompt) or (model, prompt)")
    );
    assert!(error.located_message().ends_with(" (at prompt:14)"));

    let refused = runvil_engine_types::error::make_failure_error(
        ErrorCode::RecorderFailed,
        "the recorder refused the round",
    );
    let trace = Scenario::one("return models.infer('hi')")
        .bound()
        .chat_with(move |_| EffectAnswer::Chat(Err(refused.clone())))
        .run();
    let error = trace.error();
    assert_eq!(
        (error.code, error.message.as_str(), error.prose.as_str()),
        (
            ErrorCode::Internal,
            "the recorder refused the round",
            ErrorCode::Internal.prose()
        )
    );
}

#[test]
fn store_persists_across_sections() {
    let source = prompt(
        "",
        &[
            ("Writer", "store.write('note.txt', 'handoff text')"),
            (
                "Reader",
                "var.seen = store.read('note.txt')\nreturn var.seen",
            ),
        ],
    );
    let trace = Scenario::new(source).run();
    assert_eq!(trace.text(), "handoff text");
    assert_eq!(trace.read("note.txt").expect("read"), "handoff text");
}

fn loop_to_count_and_text() -> String {
    LOOP_TO_TEXT.replacen("return ", "return #messages .. '|' .. ", 1)
}

fn exit_scenario(replies: Vec<ScriptedReply>, offered: Option<FnTool>) -> Scenario {
    let offer = offered.as_ref().map_or_else(String::new, |tool| {
        format!("tools.offer('{}')\n", tool.id())
    });
    let scenario = loop_scenario(one_section(&format!("{offer}{}", loop_to_count_and_text())))
        .chat(&ScriptedChat::new(replies));
    match offered {
        Some(tool) => scenario.offer("echo", tool),
        None => scenario,
    }
}

#[test]
fn models_loop_terminal_and_clean_empty_exit_rules() {
    let trace = exit_scenario(vec![text_finish("all done", "stop")], None).run();
    assert_eq!(trace.text(), "2|all done");
    assert_eq!(trace.turns(), 1);
    assert_eq!(
        trace.loop_details(),
        vec![detail::MODEL_TURN_COMPLETED.to_string()]
    );

    let trace = exit_scenario(vec![text_finish("partial answer", "length")], None).run();
    assert_eq!(trace.text(), "2|partial answer");
    assert_eq!(trace.turns(), 1);
    assert_eq!(
        trace.loop_details(),
        vec![
            detail::MODEL_TURN_COMPLETED.to_string(),
            detail::MODEL_TURN_TRUNCATED.to_string(),
        ]
    );

    let trace = exit_scenario(
        vec![
            calls(&[("call_1", "echo", "{\"value\":\"hi\"}")]),
            text_finish("", "stop"),
        ],
        Some(echo_tool()),
    )
    .run();
    assert_eq!(trace.text(), "4|");
    assert_eq!(trace.turns(), 2);
    assert_eq!(
        trace.loop_details(),
        vec![
            detail::MODEL_TURN_COMPLETED.to_string(),
            detail::TOOL_CALL_SUCCEEDED.to_string(),
            detail::MODEL_TURN_COMPLETED.to_string(),
        ]
    );
}

#[test]
fn models_loop_rejected_empty_replies_fail_with_finish_reason_and_completed_turn() {
    for offered in [None, Some(echo_tool())] {
        let trace = exit_scenario(vec![text_finish("", "stop")], offered).run();
        let error = trace.error();
        assert_eq!(error.code, ErrorCode::EmptyReply);
        assert_eq!(finish_reason(error), Some("stop"));
        assert_eq!(
            error.prose,
            "the model replied with no text and no tool calls"
        );
        assert_eq!(trace.turns(), 1);
        assert_eq!(
            trace.loop_details(),
            vec![detail::MODEL_TURN_COMPLETED.to_string()]
        );
    }

    for reason in ["length", "content_filter"] {
        let trace = exit_scenario(vec![text_finish("", reason)], None).run();
        let error = trace.error();
        assert_eq!(error.code, ErrorCode::EmptyReply);
        assert_eq!(finish_reason(error), Some(reason));
        assert_eq!(
            trace.loop_details(),
            vec![detail::MODEL_TURN_COMPLETED.to_string()]
        );
    }

    let trace = exit_scenario(
        vec![calls(&[("call_1", "echo", "{\"value\":\"hi\"}")]), text("")],
        Some(echo_tool()),
    )
    .run();
    let error = trace.error();
    assert_eq!(error.code, ErrorCode::EmptyReply);
    assert_eq!(finish_reason(error), None);
    assert_eq!(trace.turns(), 2);
    assert_eq!(
        trace.loop_details(),
        vec![
            detail::MODEL_TURN_COMPLETED.to_string(),
            detail::TOOL_CALL_SUCCEEDED.to_string(),
            detail::MODEL_TURN_COMPLETED.to_string(),
        ]
    );
}

#[test]
fn empty_reply_call_site_table_and_reasoning_diagnostics() {
    let scripted = ScriptedChat::new(vec![text_finish("", "stop")]);
    let source = one_section(
        "messages:user('say nothing')
         local ok, err = pcall(models.loop)
         assert(not ok, 'the empty round raises')
         assert(#messages == 1, 'a rejected round appends nothing')
         return err.kind .. '|' .. tostring(err.finish_reason) .. '|' .. tostring(err)",
    );
    let trace = loop_scenario(source).chat(&scripted).run();
    assert_eq!(
        trace.text(),
        "empty_model_reply|stop|prompt:11: the model replied with no text and no tool calls"
    );

    for (reasoning, expected_suffix) in [
        (
            Some("only thinking"),
            ": reasoning content was present but ignored",
        ),
        (Some("   \n\t "), ""),
    ] {
        let scripted = ScriptedChat::new(vec![ScriptedReply::Text {
            model: MOCK_MODEL.to_owned(),
            content: String::new(),
            finish_reason: Some("stop".to_owned()),
            reasoning: reasoning.map(str::to_owned),
            metrics: None,
        }]);
        let source = one_section(
            "messages:user('think')
             local ok, err = pcall(models.loop)
             return err.kind .. '|' .. tostring(err)",
        );
        let trace = loop_scenario(source).chat(&scripted).run();
        assert_eq!(
            trace.text(),
            format!(
                "empty_model_reply|prompt:11: the model replied with no text and no tool calls{expected_suffix}"
            )
        );
    }
}
