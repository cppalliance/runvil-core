//! Script-initiated `tools.call` dispatch on the scheduler by canonical id.

use runvil_prompt::test_support::{PromptSource, one_section};

use super::*;
use crate::execute::tests::fixtures::{
    echo_tool, make_model_only_tool_error, structured_tool, untrusted_echo_tool,
};

fn script_scenario(lua: &str) -> Scenario {
    scheduler_scenario(one_section(lua))
}

#[test]
fn a_script_tools_call_dispatches_by_id_or_object_and_reaches_catalog_tools_outside_section_scope()
{
    for (lua, expected) in [
        (
            "tools.offer('tools/echo')\n\
             local out = tools.call('tools/echo', { value = 'hi' })\n\
             return out .. '|' .. tostring(tools.stats.tools['tools/echo'])",
            "echoed: hi|1",
        ),
        (
            "tools.offer('tools/echo')\n\
             local echo = tools.get('tools/echo')\n\
             assert(type(echo) == 'userdata', 'tools.get reads a tool object')\n\
             return tools.call(echo, { value = 'hi' })",
            "echoed: hi",
        ),
        (
            "local out = tools.call('tools/echo', { value = 'hi' })\n\
             return out .. '|' .. tostring(tools.stats.tools['tools/echo'])",
            "echoed: hi|1",
        ),
        ("tools.offer('tools/echo')\nreturn 'plain'", "plain"),
    ] {
        let trace = script_scenario(lua).offer("echo", echo_tool()).run();
        assert_eq!(trace.text(), expected, "{lua}");
    }
}

#[test]
fn a_script_tools_call_with_an_unbound_name_lists_the_offered_ids() {
    let trace =
        script_scenario("tools.offer('tools/echo')\nreturn tools.call('tools/missing', {})")
            .offer("echo", echo_tool())
            .run();
    assert_eq!(
        trace.error(),
        &crate::test_support::placed(
            crate::error::make_unbound_tool_error("tools/missing", &["tools/echo"]),
            11
        )
    );
}

#[test]
fn a_script_tools_call_of_a_model_only_tool_is_refused_by_id_or_object_and_offerable() {
    let trace = script_scenario(
        "tools.offer('tools/echo')\n\
         return tools.call('tools/replace', { value = 'hi' })",
    )
    .offer("echo", echo_tool())
    .offer("replace", make_model_only_tool_error())
    .run();
    assert_eq!(
        trace.error(),
        &crate::test_support::placed(
            crate::error::make_model_only_tool_error("tools/replace", "tools/replace"),
            11
        )
    );

    let trace = script_scenario(
        "tools.offer('tools/replace')\n\
         local tool = tools.get('tools/replace')\n\
         return tools.call(tool, { value = 'hi' })",
    )
    .offer("replace", make_model_only_tool_error())
    .run();
    assert_eq!(trace.error().code, ErrorCode::ModelOnlyTool);
    assert!(
        trace
            .error()
            .message
            .contains("(tools/replace) is model-only")
    );

    let trace = script_scenario(
        "tools.offer('tools/replace')\n\
         local ok = pcall(tools.call, 'tools/replace', { value = 'hi' })\n\
         assert(not ok, 'the model-only call is refused')\n\
         tools.offer('tools')\n\
         return 'caught_and_offered'",
    )
    .offer("replace", make_model_only_tool_error())
    .run();
    assert_eq!(trace.text(), "caught_and_offered");
}

#[test]
fn cancellation_cancels_a_slow_script_tools_call() {
    let started = Arc::new(AtomicUsize::new(0));
    let dispatched = Arc::clone(&started);
    let trace =
        script_scenario("tools.offer('test/tools/slow')\nreturn tools.call('test/tools/slow', {})")
            .offer("slow", slow_tool())
            .hold(move |effect| {
                let slow = calls_slow_tool(effect);
                if slow {
                    dispatched.fetch_add(1, Ordering::SeqCst);
                }
                slow
            })
            .cancel_when(calls_slow_tool)
            .run();

    assert!(trace.error().is_canceled());
    assert_eq!(started.load(Ordering::SeqCst), 1);
}

#[test]
fn an_untrusted_script_tools_call_result_is_nonce_wrapped() {
    let trace = script_scenario(
        "tools.offer('tools/untrusted_echo')\n\
         return tools.call('tools/untrusted_echo', { value = 'hi' })",
    )
    .offer("fetch", untrusted_echo_tool())
    .run();
    let out = trace.text();
    assert!(out.contains("<untrusted_input_") && out.contains("</untrusted_input_"));
    assert!(out.contains("echoed: hi"));
}

#[test]
fn structured_binding_resumes_as_decoded_json_and_rejects_invalid_or_untrusted_json() {
    let boolean = script_scenario(
        "local r = tools.call('tools/structured', {})\n\
         assert(r == false)\n\
         return type(r)",
    )
    .offer("form", structured_tool("false", true))
    .run();
    assert_eq!(boolean.text(), "boolean");

    let trace = script_scenario(
        "tools.offer('tools/structured')\n\
         local r = tools.call('tools/structured', {})\n\
         return r.text .. '|' .. tostring(#r.images)",
    )
    .offer(
        "form",
        structured_tool("{\"text\":\"typed\",\"images\":[]}", true),
    )
    .run();
    assert_eq!(trace.text(), "typed|0");

    for (payload, trusted) in [("not json", true), ("{\"text\":\"typed\"}", false)] {
        let trace = script_scenario(
            "tools.offer('tools/structured')\n\
             return tools.call('tools/structured', {})",
        )
        .offer("form", structured_tool(payload, trusted))
        .run();
        let error = trace.error();
        assert_eq!(error.code, ErrorCode::ToolOther);
        assert!(error.message.contains("returned invalid JSON"));
        assert!(
            trace
                .loop_details()
                .contains(&detail::TOOL_CALL_FAILED.to_string())
        );
        assert!(
            !trace
                .loop_details()
                .contains(&detail::TOOL_CALL_SUCCEEDED.to_string())
        );
    }
}

#[test]
fn a_script_tools_call_before_infer_keeps_the_model_install_and_sets_sys_model() {
    let scripted = ScriptedChat::new(vec![text("prose answer")]);
    let md = PromptSource::new()
        .prose(
            "Only",
            "```lua\ntools.offer('tools/echo')\ntools.call('tools/echo', { value = 'x' })\n```\n\n\
             Say something.\n\n\
             ```lua\nreturn models.infer(prose)\n```",
        )
        .build();
    let trace = scheduler_scenario(md)
        .offer("echo", echo_tool())
        .chat(&scripted)
        .run();
    assert_eq!(trace.text(), "prose answer");

    let mut models = ModelSet::default();
    models.push(test_binding(
        "default",
        "A general model for tests",
        "test-model",
    ));
    models.push(test_binding("strong", "A second model", "other-model"));
    let trace = Scenario::one(
        "models.use('strong')\n\
         tools.call('tools/echo', { value = 'y' })\n\
         return sys.model",
    )
    .models(models)
    .offer("echo", echo_tool())
    .run();
    assert_eq!(trace.text(), "other-model");
}
