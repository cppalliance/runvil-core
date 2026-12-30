//! Tests for live `models.infer` against a scripted model, including preamble blocks and required libraries.

use runvil_engine_types::cancel::CancelHandle;
use runvil_prompt::test_support::PromptSource;

use super::fixtures::echo_tool;
use super::*;

/// The prompt whose preamble infers once through the `default` handle
/// into `var.answer`, which its `Result` section returns.
fn preamble_handle_infer() -> String {
    PromptSource::new()
        .preamble(
            "
            local writer = models.get('default')
            var.answer = models.infer(writer, 'answer once')",
        )
        .section("Result", "return var.answer")
        .build()
}

#[test]
fn the_callers_client_serves_a_run_the_params_never_name() {
    // The params are the Engine's input; the scripted model lives on the
    // scenario, which answers the run's completions with it. Nothing about
    // the scripted model crosses the Engine's boundary.
    let scripted = ScriptedChat::new(vec![text("canned answer")]);
    let trace = Scenario::new(preamble_handle_infer())
        .bound()
        .chat(&scripted)
        .run();

    assert_eq!(trace.text(), "canned answer");
    assert_eq!(
        scripted.call_count(),
        1,
        "the completion must have gone to the scenario's model"
    );
}

#[test]
fn unread_preamble_prose_stays_inert_and_explicit_infer_requires_a_model() {
    // Preamble prose does not drive inference, as in any section: an unread
    // buffer - even one whose substitution would fail or stay empty - is
    // discarded at the section's end without requiring a model. Only an
    // explicit `models.infer` of the prose requires a binding.
    let unread = PromptSource::new()
        .preamble("var.omit = ''")
        .preamble_prose("{{var.omit}}")
        .section("Result", "return 'ok'");
    let trace = Scenario::new(unread.build()).run();
    assert_eq!(
        trace.text(),
        "ok",
        "unread preamble prose must not require a model"
    );

    let reading = PromptSource::new()
        .preamble_prose("ask")
        .preamble("return models.infer(prose)");
    let trace = Scenario::new(reading.build()).run();
    let error = trace.error();
    assert_eq!(
        error.code,
        ErrorCode::ModelRequired,
        "expected ModelRequired, got {error}"
    );
    assert!(
        error.to_string().contains("model binding required"),
        "expected ModelRequired, got {error}"
    );
}

#[test]
fn a_library_function_resolves_engine_globals_when_called() {
    let source = PromptSource::new()
        .section("Result", "require '/helpers'\nreturn read_args()")
        .section("helpers", "function read_args() return args.text end");
    let trace = Scenario::new(source.build())
        .args(r#"{"text":"later canned value"}"#)
        .bound()
        .run();

    assert_eq!(trace.text(), "later canned value");
}

#[test]
fn a_library_calls_engine_globals_at_load_time() {
    // A library loads into the requiring section's environment with every
    // Engine global installed, so its top-level code may use `store`,
    // `log`, and `args` at load.
    let source = PromptSource::new()
        .section(
            "Result",
            "require '/loader'\nreturn store.read('loaded.txt')",
        )
        .section(
            "loader",
            "
            store.write('loaded.txt', args.text)
            log('library loaded')",
        )
        .build();
    let trace = Scenario::new(source)
        .args(r#"{"text":"load-time args"}"#)
        .bound()
        .run();

    assert_eq!(trace.text(), "load-time args");
    assert_eq!(
        trace
            .read("loaded.txt")
            .expect("the load-time write persists"),
        "load-time args"
    );
}

#[test]
fn tool_objects_and_roles_reach_section_call_and_fanout_vms() {
    // The offering arrives from the catalog: the Pack installs the tool,
    // and every section VM reads its tool object by id - no Lua binds it.
    let source = PromptSource::new()
        .front("uses: [tools]")
        .section(
            "Parent",
            "
            require '/bindings'
            local direct = binding_names()
            local called = call('../Called')
            local arms = tasks.fanout('Worker', prompt.section('Items', 'list').items)
            return direct .. '|' .. called .. '|' .. table.concat(arms, ',')",
        )
        .section(
            "### Worker",
            "require '/bindings'\nreturn binding_names() .. ':' .. item",
        )
        .prose("### Items", "- one\n- two")
        .section("Called", "require '/bindings'\nreturn binding_names()")
        .section(
            "bindings",
            "function binding_names() return tools.get('tools/echo').id .. ':' .. models.get('default').name end",
        );
    // The fixture tool's info goes into the catalog and its
    // implementation answers the run's calls; the run offers every
    // catalog tool.
    let trace = Scenario::new(source.build())
        .bound()
        .tool(echo_tool())
        .run();

    assert_eq!(
        trace.text(),
        "tools/echo:default|tools/echo:default|tools/echo:default:one,tools/echo:default:two"
    );
}

#[test]
fn nested_lua_infer_emits_a_model_turn_observation() {
    // A nested Lua infer must surface its model-turn observation to the
    // run's observer, proving owned-observer propagation reaches the nested
    // inference path.
    let scripted = ScriptedChat::new(vec![text("pong")]);
    let source = PromptSource::new()
        .preamble(
            "
            local writer = models.get('default')
            var.answer = models.infer(writer, 'ping')",
        )
        .section("Result", "return var.answer");
    let trace = Scenario::new(source.build()).bound().chat(&scripted).run();

    assert_eq!(trace.text(), "pong");
    let details: Vec<String> = trace
        .records()
        .into_iter()
        .map(|record| record.detail)
        .collect();
    let model_turns = details
        .iter()
        .filter(|d| **d == detail::MODEL_TURN_COMPLETED.to_string())
        .count();
    assert_eq!(
        model_turns, 1,
        "the nested infer drives exactly one model round trip: {details:?}"
    );
    assert!(
        details
            .iter()
            .all(|d| *d != detail::TOOL_CALL_SUCCEEDED.to_string()),
        "infer advertises no tools, so no tool call can be observed: {details:?}"
    );
}

#[test]
fn canceled_nested_infer_does_not_report_model_turn_failed() {
    let scripted = ScriptedChat::new(vec![]);
    let source = PromptSource::new().preamble(
        "
        local writer = models.get('default')
        return models.infer(writer, 'must cancel')",
    );
    let cancel = CancelHandle::new();
    let canceller = cancel.clone();
    let mut driving = Scenario::new(source.build())
        .bound()
        .chat(&scripted)
        .params(move |ctx| ctx.with_cancel(canceller))
        .hold(|effect| matches!(effect, Effect::Chat { .. }))
        .start();
    while driving.step() {}
    cancel.cancel();
    let trace = driving.finish();
    assert!(
        trace.error().is_canceled(),
        "canceling an in-flight infer must cancel the run: {:?}",
        trace.result()
    );
    assert!(
        matches!(
            trace.effects(),
            [
                (EffectRecord::Models(_), AnswerRecord::Models(_)),
                (EffectRecord::Chat { .. }, AnswerRecord::Dropped)
            ]
        ),
        "the cancellation must occur after infer reached the caller: {:?}",
        trace.effects()
    );
    let records = trace.records();
    assert!(
        records
            .iter()
            .all(|record| record.detail != detail::MODEL_TURN_FAILED.to_string()),
        "cancellation must not report a model failure: {records:?}"
    );
}

#[test]
fn handle_infer_tool_call_violation_uses_entry_point_neutral_wording() {
    let scripted = ScriptedChat::new(vec![calls(&[("call_1", "ghost", "{}")])]);
    let source = PromptSource::new().preamble(
        "
        local writer = models.get('default')
        return models.infer(writer, 'answer without tools')",
    );
    let trace = Scenario::new(source.build()).bound().chat(&scripted).run();
    let rendered = trace.error().to_string();
    assert!(
        rendered.contains("the round sent tool calls, but no tools were advertised"),
        "the violation must use neutral wording: {rendered}"
    );
    assert!(
        !rendered.contains("models.infer received"),
        "handle-form infer must not be misreported as models.infer: {rendered}"
    );
}

#[test]
fn preamble_prose_infers_explicitly_and_var_accumulates_into_the_next_section() {
    // The preamble reads its pending buffer only through an explicit
    // infer, and `var` writes accumulate across its blocks into the next
    // section.
    let scripted = ScriptedChat::new(vec![text("final answer")]);
    let source = PromptSource::new()
        .preamble("var.executions = (var.executions or 0) + 1")
        .preamble_prose("Ask for one round.")
        .preamble(
            "
            var.first = models.infer(prose)
            var.executions = var.executions + 1",
        )
        .section("Result", "return var.first .. ':' .. var.executions");
    let trace = Scenario::new(source.build()).bound().chat(&scripted).run();

    assert_eq!(trace.text(), "final answer:2");
    assert_eq!(scripted.call_count(), 1);
}

#[test]
fn the_preamble_and_the_next_section_each_infer_their_own_prose_in_source_order() {
    // The preamble and the section after it each read their own pending
    // buffer into an explicit infer: two completions, in source order.
    let scripted = ScriptedChat::new(vec![text("preamble reply"), text("section reply")]);
    let source = PromptSource::new()
        .preamble_prose("preamble prose turn")
        .preamble("var.first = models.infer(prose)")
        .prose(
            "Section Two",
            "
            section prose turn

            ```lua
            return models.infer(prose)
            ```",
        );
    let trace = Scenario::new(source.build()).bound().chat(&scripted).run();

    assert_eq!(trace.text(), "section reply");
    assert_eq!(
        scripted.call_count(),
        2,
        "the preamble prose and the section prose each drive exactly one completion"
    );
    let requests = scripted.requests();
    let first_prose = requests[0].messages[0].content();
    let second_prose = requests[1].messages[0].content();
    assert!(
        first_prose.contains("preamble prose turn"),
        "the first completion is the preamble prose: {first_prose}"
    );
    assert!(
        second_prose.contains("section prose turn"),
        "the second completion is the section prose: {second_prose}"
    );
}
