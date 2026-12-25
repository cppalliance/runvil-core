//! The preamble as the root chain's first section entry: its infer and
//! default-model selection, its entry id and empty section name, the
//! section boundaries it reports and the run boundaries around them, the
//! `var`, concurrency limit, and task that last into the next section,
//! read-only `args`, a Lua error that ends the run as `LuaRuntime` on its
//! line, `var` read back at a return and at the fall-through, a failed
//! substitution that keeps its own code, and a failing library.

use runvil_prompt::test_support::PromptSource;

use super::*;
use crate::execute::tests::context::sequence;

#[test]
fn a_preamble_infer_on_a_model_handle_runs_one_round() {
    let scripted = ScriptedChat::new(vec![text("preamble answer")]);
    let md = sections(&[
        (
            "",
            "local writer = models.get('default')\n\
             var.answer = models.infer(writer, 'answer once')",
        ),
        ("Result", "return var.answer"),
    ]);
    let trace = preamble_scenario(&md).chat(&scripted).run();

    assert_eq!(trace.text(), "preamble answer");
    assert_eq!(scripted.call_count(), 1);
}

#[test]
fn a_preamble_models_infer_resolves_the_default_model_without_touching_sys() {
    let scripted = ScriptedChat::new(vec![text("preamble answer")]);
    let md = sections(&[
        (
            "",
            "var.answer = models.infer('answer once')\n\
             var.sys_untouched = not pcall(function() return sys.reply_finish_reason end)",
        ),
        (
            "Result",
            "return var.answer .. ':' .. tostring(var.sys_untouched)",
        ),
    ]);
    let trace = preamble_scenario(&md).chat(&scripted).run();

    assert_eq!(trace.text(), "preamble answer:true");
    assert_eq!(scripted.call_count(), 1);
    let body = scripted
        .last_request()
        .expect("infer must reach the scripted model");
    assert_eq!(body.model.name(), "claude-sonnet-4-6");
    assert!(body.tools.is_empty(), "{body:?}");
    assert_eq!(body.messages.len(), 1, "{body:?}");
}

#[test]
fn sys_id_is_0_0_in_the_preamble_and_0_1_in_the_next_section() {
    let md = sections(&[
        ("", "var.preamble_id = sys.id"),
        ("Result", "return var.preamble_id .. ',' .. sys.id"),
    ]);
    assert_eq!(preamble_scenario(&md).run().text(), "0.0,0.1");
}

#[test]
fn with_no_preamble_the_first_section_takes_sys_id_0_0() {
    let md = sections(&[
        ("First", "var.first_id = sys.id"),
        ("Second", "return var.first_id .. ',' .. sys.id"),
    ]);
    assert_eq!(preamble_scenario(&md).run().text(), "0.0,0.1");
}

#[test]
fn sys_section_name_is_the_empty_string_in_the_preamble() {
    let md = sections(&[
        ("", "var.preamble_name = sys.section_name"),
        (
            "Result",
            "return '[' .. var.preamble_name .. ']|' .. sys.section_name",
        ),
    ]);
    assert_eq!(preamble_scenario(&md).run().text(), "[]|Result");
}

#[test]
fn the_preamble_reports_its_section_boundaries_under_the_empty_section_name() {
    let md = sections(&[("", "var.x = 1"), ("Only", "return 'done-now'")]);
    let trace = preamble_scenario(&md).run();

    assert_eq!(trace.text(), "done-now");
    let started = detail::SECTION_STARTED.to_string();
    let finished = detail::SECTION_FINISHED.to_string();
    let boundaries: Vec<(String, String)> = sequence(&trace)
        .into_iter()
        .filter(|(_, event)| event == &started || event == &finished)
        .collect();
    assert_eq!(
        boundaries,
        vec![
            (String::new(), started.clone()),
            (String::new(), finished.clone()),
            ("Only".to_owned(), started),
            ("Only".to_owned(), finished),
        ]
    );
}

#[test]
fn the_run_boundaries_report_under_the_frontmatter_name() {
    let md = PromptSource::new()
        .name("boundaries")
        .preamble("var.x = 1")
        .section("Only", "return 'done-now'")
        .build();
    let trace = preamble_scenario(&md).run();

    assert_eq!(trace.text(), "done-now");
    let observed = sequence(&trace);
    assert_eq!(
        observed.first(),
        Some(&("boundaries".to_owned(), detail::RUN_STARTED.to_string())),
    );
    assert_eq!(
        observed.last(),
        Some(&("boundaries".to_owned(), detail::RUN_SUCCEEDED.to_string())),
    );
    let under_the_name = observed
        .iter()
        .filter(|(section, _)| section == "boundaries")
        .count();
    assert_eq!(under_the_name, 2);
}

#[test]
fn var_set_in_the_preamble_reads_in_the_next_section() {
    let md = sections(&[
        ("", "var.note = 'set in the preamble'"),
        ("Result", "return var.note"),
    ]);
    assert_eq!(preamble_scenario(&md).run().text(), "set in the preamble");
}

#[test]
fn a_limit_lowered_in_the_preamble_is_the_next_sections_limit() {
    let md = sections(&[
        (
            "",
            "local n = tasks.concurrency(2)\n\
             assert(n == 2, 'the preamble sets its own limit, got ' .. n)",
        ),
        ("Result", "return 'limit: ' .. tasks.concurrency()"),
    ]);
    let trace = preamble_scenario(&md).limits(ceiling(8)).run();
    assert_eq!(trace.text(), "limit: 2");
}

#[test]
fn a_task_spawned_in_the_preamble_is_joined_in_the_next_section() {
    let md = sections(&[
        ("", "var.worker = tasks.spawn('../Worker')"),
        (
            "Result",
            "local results = tasks.join({ var.worker })\n\
             assert(results[1].ok, 'the task succeeded')\n\
             return var.worker.task .. ':' .. results[1].result",
        ),
        ("Worker", "return 'worked'"),
    ]);
    assert_eq!(preamble_scenario(&md).run().text(), "0.0:worked");
}

#[test]
fn args_refuses_a_write_in_the_preamble_and_in_a_later_section() {
    let md = sections(&[
        (
            "",
            "local ok, err = pcall(function() args = 'rewritten' end)\n\
             assert(not ok, 'the preamble write is refused')\n\
             var.refusal = tostring(err)",
        ),
        (
            "Result",
            "local ok, err = pcall(function() args = 'rewritten' end)\n\
             assert(not ok, 'the section write is refused')\n\
             return var.refusal .. '|' .. tostring(err)",
        ),
    ]);
    let trace = preamble_scenario(&md).run();
    let out = trace.text();
    assert_eq!(
        out.matches("args is read-only: assign to `var` or a section global instead")
            .count(),
        2
    );
}

#[test]
fn a_preamble_lua_error_ends_the_run_as_lua_runtime() {
    let md = PromptSource::new()
        .preamble("assert(false, 'the input is not ready')")
        .preamble("store.write('later.txt', 'ran')")
        .section(
            "Result",
            "store.write('section.txt', 'ran')\nreturn 'unexpected'",
        )
        .build();
    let trace = preamble_scenario(&md).run();

    let error = trace.error();
    assert_eq!(error.code, ErrorCode::LuaRuntime);
    assert!(error.message.contains("the input is not ready"));
    assert!(trace.read("later.txt").is_err());
    assert!(trace.read("section.txt").is_err());
}

#[test]
fn a_preamble_lua_error_is_placed_on_its_failing_line() {
    let md = sections(&[(
        "",
        "local ready = false\n\
         assert(ready, 'the input is not ready')",
    )]);
    let trace = preamble_scenario(&md).run();

    let error = trace.error();
    assert_eq!(error.code, ErrorCode::LuaRuntime);
    assert_eq!(error.at, at_line(9));
    assert!(error.located_message().ends_with(" (at prompt:9)"));
}

#[test]
fn a_failing_preamble_chunk_reports_failed_under_the_empty_section_name() {
    let md = PromptSource::new()
        .name("failing-preamble")
        .preamble("assert(false, 'the input is not ready')")
        .build();
    let trace = preamble_scenario(&md).run();

    let error = trace.error();
    assert_eq!(error.code, ErrorCode::LuaRuntime);
    let observed = sequence(&trace);
    assert!(observed.contains(&(String::new(), detail::SECTION_STARTED.to_string())));
    assert!(observed.contains(&(String::new(), detail::LUA_CHUNK_FAILED.to_string())));
    assert!(
        !observed
            .iter()
            .any(|(_, event)| event == &detail::SECTION_FINISHED.to_string())
    );
    assert_eq!(
        observed.last(),
        Some(&(
            "failing-preamble".to_owned(),
            detail::RUN_FAILED.to_string()
        )),
    );
}

#[test]
fn a_preamble_return_still_reads_var_back() {
    for ret in ["return 'early'", "return"] {
        let md = sections(&[("", &format!("var = 5\n{ret}"))]);
        let trace = preamble_scenario(&md).run();

        let error = trace.error();
        assert_eq!(error.code, ErrorCode::LuaRuntime, "{ret}");
        assert!(error.to_string().contains("global was reassigned"), "{ret}");
        assert_eq!(error.at, at_line(8), "{ret}");
    }
}

#[test]
fn a_preamble_var_read_back_failure_at_the_fall_through_is_placed_on_its_last_lua_block() {
    let md = PromptSource::new()
        .preamble("local first = true")
        .preamble("local broken = true\nvar = 5")
        .preamble_prose("Trailing commentary.")
        .section("Result", "return 'unexpected'")
        .build();
    let trace = preamble_scenario(&md).run();

    let error = trace.error();
    assert_eq!(error.code, ErrorCode::LuaRuntime);
    assert_eq!(error.at, at_line(12));
}

#[test]
fn a_failed_substitution_in_preamble_prose_keeps_its_code_on_its_template_line() {
    let md = PromptSource::new()
        .preamble_prose("Needs {{ var.missing }}.")
        .preamble("return prose")
        .build();
    let trace = preamble_scenario(&md).run();

    let error = trace.error();
    assert_eq!(error.code, ErrorCode::Substitution);
    assert_eq!(error.at, at_line(7));
}

#[test]
fn a_failing_library_required_from_the_preamble_ends_the_run_as_lua_runtime() {
    let md = sections(&[
        ("", "require '/broken'\nvar.ok = true"),
        ("broken", "error('library boom')"),
    ]);
    let trace = preamble_scenario(&md).run();

    let error = trace.error();
    assert_eq!(error.code, ErrorCode::LuaRuntime);
    assert!(error.message.contains("library boom"));
    assert_eq!(error.at, at_line(15));
}
