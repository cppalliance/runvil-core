//! Preamble returns, fall-through, and prose.

use runvil_prompt::test_support::PromptSource;

use super::*;
use crate::execute::tests::context::sequence;

#[test]
fn a_preamble_only_prompt_returns_its_value_or_ends_with_done() {
    let hello = sections(&[("", "return \"hello\"")]);
    assert_eq!(preamble_scenario(&hello).run().text(), "hello");

    let done = sections(&[("", "local x = 1")]);
    assert_eq!(preamble_scenario(&done).run().text(), "done");
}

#[test]
fn a_preamble_return_ends_the_run_with_its_value_and_no_later_section_runs() {
    let md = sections(&[
        ("", "return 'early'"),
        ("Never", "error('no section runs after a preamble return')"),
    ]);
    assert_eq!(preamble_scenario(&md).run().text(), "early");
}

#[test]
fn a_preamble_return_with_no_value_ends_the_run_with_done() {
    for ending in [
        "return",
        "return nil",
        "if true then return end",
        "return store.write('preamble.txt', 'kept')",
    ] {
        let md = PromptSource::new()
            .preamble(ending)
            .preamble("error('a later preamble block must not run')")
            .section("Never", "error('no section runs after a preamble return')")
            .build();
        let trace = preamble_scenario(&md).run();
        assert_eq!(trace.text(), "done", "{ending:?}");
    }
}

#[test]
fn a_preamble_that_runs_off_its_end_falls_through_to_the_next_section() {
    let md = PromptSource::new()
        .preamble("if false then return end\nvar.trail = 'first'")
        .preamble("var.trail = var.trail .. ',second'")
        .section("Result", "return var.trail .. ',section'")
        .build();
    assert_eq!(preamble_scenario(&md).run().text(), "first,second,section");
}

#[test]
fn a_preamble_chains_into_the_next_section_with_no_jump() {
    let md = sections(&[
        ("", "log(\"test\")"),
        ("Research", "return \"chained with no jump\""),
    ]);
    let trace = preamble_scenario(&md).run();

    assert_eq!(trace.text(), "chained with no jump");
    let observed = sequence(&trace);
    let logged = (
        String::new(),
        Observation::Lua("test".to_owned()).to_string(),
    );
    let entered = ("Research".to_owned(), detail::SECTION_STARTED.to_string());
    let logged_at = observed.iter().position(|record| *record == logged);
    let entered_at = observed.iter().position(|record| *record == entered);
    assert!(logged_at.is_some() && logged_at < entered_at);
}

#[test]
fn preamble_prose_inferred_explicitly_is_the_run_result() {
    let scripted = ScriptedChat::new(vec![text("preamble reply")]);
    let md = PromptSource::new()
        .preamble_prose("say something")
        .preamble("return models.infer(prose)")
        .build();
    let trace = preamble_scenario(&md).chat(&scripted).run();

    assert_eq!(trace.text(), "preamble reply");
    assert_eq!(request_prompts(&scripted), ["say something"]);
}

#[test]
fn preamble_prose_and_section_prose_each_infer_explicitly_in_source_order() {
    let scripted = ScriptedChat::new(vec![text("preamble reply"), text("section reply")]);
    let md = PromptSource::new()
        .preamble_prose("preamble prose turn")
        .preamble("var.first = models.infer(prose)")
        .prose(
            "Section Two",
            "section prose turn\n\n```lua\nreturn models.infer(prose)\n```",
        )
        .build();
    let trace = preamble_scenario(&md).chat(&scripted).run();

    assert_eq!(trace.text(), "section reply");
    assert_eq!(scripted.call_count(), 2);
    let prompts = request_prompts(&scripted);
    assert!(prompts[0].contains("preamble prose turn"));
    assert!(prompts[1].contains("section prose turn"));
}

#[test]
fn unread_preamble_prose_stays_inert_and_explicit_infer_requires_a_model() {
    let unread = PromptSource::new()
        .preamble("var.omit = ''")
        .preamble_prose("{{ var.omit }}")
        .section("Result", "return 'ok'")
        .build();
    assert_eq!(Scenario::new(unread).run().text(), "ok");

    let reading = PromptSource::new()
        .preamble_prose("ask")
        .preamble("return models.infer(prose)")
        .build();
    let trace = Scenario::new(reading).run();
    assert_eq!(trace.error().code, ErrorCode::ModelRequired);
}

#[test]
fn preamble_prose_infers_explicitly_and_var_accumulates_into_the_next_section() {
    let scripted = ScriptedChat::new(vec![text("final answer")]);
    let md = PromptSource::new()
        .preamble("var.executions = (var.executions or 0) + 1")
        .preamble_prose("Ask for one round.")
        .preamble("var.first = models.infer(prose)\nvar.executions = var.executions + 1")
        .section("Result", "return var.first .. ':' .. var.executions")
        .build();
    let trace = preamble_scenario(&md).chat(&scripted).run();
    assert_eq!(trace.text(), "final answer:2");
}

#[test]
fn a_prose_only_preamble_is_no_section_and_the_first_heading_takes_entry_0_0() {
    let md = PromptSource::new()
        .preamble_prose("Notes for whoever maintains this prompt.")
        .section("First", "return sys.section_name .. ':' .. sys.id")
        .build();
    let trace = preamble_scenario(&md).run();

    assert_eq!(trace.text(), "First:0.0");
    let observed = sequence(&trace);
    assert!(!observed.iter().any(|(section, _)| section.is_empty()));
}

#[test]
fn a_prompt_with_no_section_ends_with_done() {
    let md = PromptSource::new()
        .name("no-section")
        .preamble_prose("Only commentary: no heading and no Lua.")
        .build();
    let trace = preamble_scenario(&md).run();

    assert_eq!(trace.text(), "done");
    assert_eq!(
        sequence(&trace),
        vec![
            ("no-section".to_owned(), detail::RUN_STARTED.to_string()),
            ("no-section".to_owned(), detail::RUN_SUCCEEDED.to_string()),
        ]
    );
}
