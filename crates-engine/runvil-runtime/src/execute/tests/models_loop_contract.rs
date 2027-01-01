//! Contract tests for `models.loop`: the behaviors the loop's other
//! suites leave unpinned, each driven through the public Lua surface over
//! the section's context and asserting only what an author or the
//! caller sees. The handle argument check, the empty-list check, an
//! uncaught argument error, and the single return value sit here; the exit
//! rules, the batch rule, tool results, and the event trace sit in `rounds`.

use runvil_prompt::test_support::one_section;

use super::fixtures::structured_tool;
use super::models_loop::loop_scenario;
use super::scripted::overflowing;
use super::*;
use crate::test_support::scenario::Trace;

#[path = "models_loop_contract-rounds.rs"]
mod rounds;

#[path = "models_loop_contract-stop.rs"]
mod stop;

/// Runs `source` against a model whose every round is a provider
/// overflow, returning the run's trace and the rounds the model answered.
fn run_overflowing(source: String) -> (Trace, usize) {
    let rounds = Arc::new(AtomicUsize::new(0));
    let trace = loop_scenario(source).chat_with(overflowing(&rounds)).run();
    (trace, rounds.load(Ordering::SeqCst))
}

#[test]
fn a_light_userdata_argument_is_named_userdata_as_lua_names_it() {
    // A JSON null in a structured tool's result is a null light userdata,
    // which Lua's `type()` calls `userdata`.
    let scripted = ScriptedChat::new(vec![]);
    let source = one_section(
        "tools.offer('tools/structured')
         local null = tools.call('tools/structured', {}).none
         context:user('hello')
         local ok, err = pcall(models.loop, null)
         assert(not ok, 'a light userdata model argument is refused')
         return type(null) .. '|' .. err.kind .. '|' .. tostring(err)",
    );
    let trace = loop_scenario(source)
        .offer("structured", structured_tool("{\"none\":null}", true))
        .chat(&scripted)
        .run();
    assert_eq!(
        trace.text(),
        format!(
            "userdata|lua|{}",
            refused(13, "model must be a model handle, got userdata")
        )
    );
    assert_eq!(scripted.call_count(), 0, "no round runs");
}

#[test]
fn the_arity_error_still_raises_when_the_author_has_rebound_error() {
    // A shim raise that read the global `error` would call the author's
    // no-op instead of raising. Had that sent a round, the run would wait
    // on nothing but the held round, and the cancel ends it canceled;
    // had it spun in the block, nextest's timeout ends the test.
    let scripted = ScriptedChat::new(vec![]);
    let source = one_section(
        "error = function() end
         context:user('hello')
         local ok, err = pcall(models.loop, nil, nil)
         return tostring(err)",
    );
    let mut driving = loop_scenario(source)
        .chat(&scripted)
        .hold(|effect| matches!(effect, Effect::Chat { .. }))
        .start();
    while driving.step() {}
    driving.cancel();
    let trace = driving.finish();
    assert!(
        !matches!(trace.result(), Err(error) if error.is_canceled()),
        "the raise ends the call before the cancel: {:?}",
        trace.result()
    );
    assert_eq!(trace.text(), refused(12, "models.loop takes () or (model)"));
    assert!(trace.effects().is_empty(), "no round runs");
}

#[test]
fn an_empty_list_raises_before_any_round() {
    let scripted = ScriptedChat::new(vec![]);
    let source = one_section(
        "local ok, err = pcall(models.loop)\n\
         assert(not ok, 'an empty list raises')\n\
         return err.kind .. ':' .. tostring(err)",
    );
    let trace = loop_scenario(source).chat(&scripted).run();
    assert_eq!(
        trace.text(),
        format!("lua:{}", refused(10, "messages must not be empty"))
    );
    assert_eq!(
        scripted.call_count(),
        0,
        "the refused call sends no request"
    );
}

#[test]
fn an_uncaught_loop_arity_error_fails_the_run_naming_the_authors_prompt_line() {
    // The loop block opens at prompt line 10, so its second line is 11.
    let scripted = ScriptedChat::new(vec![]);
    let source = one_section(
        "context:user('hello')
         models.loop(nil, nil)
         return 'unreachable'",
    );
    let trace = loop_scenario(source).chat(&scripted).run();
    let error = trace.error();
    assert_eq!(
        error.code,
        ErrorCode::LuaRuntime,
        "expected the mapped runtime error, got {error:?}"
    );
    let message = &error.message;
    assert!(
        message.contains("models.loop takes () or (model)"),
        "the runtime error keeps the shim's message: {message}"
    );
    assert!(
        message.contains("section `Only` prologue:11: in"),
        "the runtime error names the author's prompt line: {message}"
    );
    assert_eq!(scripted.call_count(), 0, "no round runs");
}

#[test]
fn each_loop_entry_returns_exactly_one_value() {
    let scripted = ScriptedChat::new(vec![text("one"), text("two")]);
    let source = runvil_prompt::test_support::prompt(
        "models: { strong: {} }",
        &[(
            "Only",
            "context:user('first')
         local n = select('#', models.loop())
         context:user('second')
         local other = models.get('strong')
         local m = select('#', models.loop(other))
         return n .. '|' .. m",
        )],
    );
    let trace = loop_scenario(source).chat(&scripted).run();
    assert_eq!(trace.text(), "1|1");
}

#[test]
fn an_uncompactable_overflow_raises_the_exact_exhaustion_text() {
    let (trace, rounds) = run_overflowing(one_section(
        "context:user('a small prompt')
         local ok, err = pcall(models.loop)
         assert(not ok, 'an uncompactable overflow raises')
         return err.kind .. '|' .. tostring(err)",
    ));
    assert_eq!(
        trace.text(),
        format!(
            "context_exhausted|prompt:11: {}",
            ErrorCode::ContextExhausted.prose()
        )
    );
    assert_eq!(rounds, 1, "the one round left and overflowed");
}
