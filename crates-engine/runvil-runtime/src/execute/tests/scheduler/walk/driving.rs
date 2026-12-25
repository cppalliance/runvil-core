//! Whole runs on the calling thread: a nested call with two infers,
//! cancellation while suspended on an infer, the call depth cap, a prose
//! infer through the run's configured client, and a dispatch failure
//! caught by `pcall`.

use runvil_prompt::test_support::PromptSource;

use super::*;

#[test]
fn nested_call_and_inference_run_end_to_end_on_a_current_thread_runtime() {
    let scripted = ScriptedChat::new(vec![text("inner answer"), text("outer answer")]);
    let md = sections(&[
        (
            "Outer",
            "local inner = call('../Inner')\n\
             return models.infer('outer saw: ' .. inner)",
        ),
        ("Inner", "return models.infer('inner ask')"),
    ]);
    let trace = scheduler_scenario(md).chat(&scripted).run();

    assert_eq!(trace.text(), "outer answer");
    assert_eq!(scripted.call_count(), 2);
    assert_eq!(
        scripted.user_prompts(),
        ["inner ask", "outer saw: inner answer"]
    );
}

#[test]
fn cancellation_while_suspended_on_infer_cancels_the_run() {
    let scripted = ScriptedChat::new(vec![]);
    let md = sections(&[("Only", "return models.infer('hang')")]);
    let is_round = |effect: &Effect| matches!(effect, Effect::Chat { .. });
    let trace = scheduler_scenario(md)
        .chat(&scripted)
        .hold(is_round)
        .cancel_when(is_round)
        .run();

    assert!(trace.error().is_canceled());
    assert!(matches!(
        trace.effects(),
        [(EffectRecord::Chat { .. }, AnswerRecord::Dropped)]
    ));
}

#[test]
fn call_depth_cap_reads_the_chain_field() {
    let md = sections(&[
        ("Alpha", "return call('../Beta')"),
        ("Beta", "return call('../Alpha')"),
    ]);
    let trace = scheduler_scenario(md).run();

    let error = trace.error();
    assert_eq!(
        error,
        &crate::test_support::with_author_prose(
            crate::error::make_call_depth_exceeded_error(8),
            10
        )
    );
    assert_eq!(error.code, ErrorCode::CallDepthExceeded);
    assert_eq!(error.to_string(), "recursion exceeded cap of 8");
}

#[test]
fn a_lua_infer_of_prose_uses_the_run_configured_client() {
    let scripted = ScriptedChat::new(vec![text("prose answer")]);
    let md = PromptSource::new()
        .prose(
            "Only",
            "Say something.\n\n```lua\nreturn models.infer(prose)\n```",
        )
        .build();
    let trace = scheduler_scenario(md).chat(&scripted).run();

    assert_eq!(trace.text(), "prose answer");
    assert_eq!(scripted.call_count(), 1);
    assert!(scripted.user_prompts()[0].contains("Say something."));
}

#[test]
fn a_dispatch_failure_resumes_through_the_envelope_into_pcall() {
    let md = sections(&[(
        "Only",
        "local ok, err = pcall(call, '../Missing')\n\
         if ok then return 'uncaught' end\n\
         return 'caught: ' .. tostring(err)",
    )]);
    let trace = scheduler_scenario(md).run();

    let out = trace.text();
    assert!(out.starts_with("caught: ") && out.contains("not found"));
}
