//! Tests for `models.loop`'s overflow exhaustion and argument checks:
//! precheck and provider exhaustion when nothing in the compaction window
//! can be compacted, typed context exhaustion raised at the call site, and
//! non-handle argument errors.

use runvil_prompt::test_support::one_section;

use super::models_loop::loop_scenario;
use super::scripted::overflowing;
use super::*;

#[test]
fn an_uncompactable_precheck_overflow_raises_typed_precheck_exhaustion() {
    let scripted = ScriptedChat::new(vec![]);
    let source = one_section(
        "messages:user(string.rep('x', 100000))
         models.loop()
         return 'unreachable'",
    );
    let trace = loop_scenario(source).chat(&scripted).run();
    let error = trace.error();
    assert!(
        error == &placed(runvil_lua::make_context_exhausted_error("precheck"), 11),
        "an uncompactable overflow raises context_exhausted with the precheck reason, on the \
         loop's line, got {error:?}"
    );
    assert_eq!(
        scripted.call_count(),
        0,
        "the precheck fires before any request leaves"
    );
}

#[test]
fn models_loop_raises_context_exhaustion_at_the_call_site() {
    let scripted = ScriptedChat::new(vec![]);
    let source = one_section(
        "messages:user(string.rep('x', 100000))
         local ok, err = pcall(models.loop)
         assert(not ok, 'the overflow raises')
         assert(#messages == 1, 'a refused dispatch appends nothing')
         return tostring(err)",
    );
    let trace = loop_scenario(source).chat(&scripted).run();
    assert_eq!(
        trace.text(),
        format!(
            "prompt:11: {}",
            runvil_engine_types::error::ErrorCode::ContextExhausted.prose()
        ),
        "the raised error renders the typed exhaustion's prose after the call's line"
    );
}

#[test]
fn an_uncompactable_provider_overflow_reports_the_provider_reason() {
    let scripted = ScriptedChat::new(vec![fail(
        runvil_engine_types::error::ErrorCode::ContextOverflow,
        400,
        "This model's maximum context length is 4096 tokens.",
    )]);
    let source = one_section(
        "messages:user('a small prompt')
         models.loop()
         return 'unreachable'",
    );
    let trace = loop_scenario(source).chat(&scripted).run();
    let error = trace.error();
    assert!(
        error == &placed(runvil_lua::make_context_exhausted_error("provider"), 11),
        "an uncompactable provider overflow reports the provider reason, got {error:?}"
    );
    assert_eq!(
        scripted.call_count(),
        1,
        "the request left and was rejected"
    );
}

#[test]
fn a_non_handle_argument_is_the_calls_error_in_the_engines_type_names() {
    let scripted = ScriptedChat::new(vec![]);
    let source = one_section(
        "messages:user('hello')
         local function refusal(entry, ...)
           local ok, err = pcall(entry, ...)
           assert(not ok, 'a non-handle argument raises')
           assert(err.kind == 'lua', 'the argument error is the lua kind')
           return tostring(err)
         end
         local out = {}
         for _, bad in ipairs({ 42, 4.5, 'summarize', {}, function() end }) do
           out[#out + 1] = refusal(models.loop, bad)
         end
         assert(#messages == 1, 'a refused call appends nothing')
         return table.concat(out, '|')",
    );
    let trace = loop_scenario(source).chat(&scripted).run();
    let expected: Vec<String> = ["integer", "number", "string", "table", "function"]
        .iter()
        .map(|kind| refused(12, &format!("model must be a model handle, got {kind}")))
        .collect();
    assert_eq!(trace.text(), expected.join("|"));
    assert_eq!(
        scripted.call_count(),
        0,
        "the argument check fires before any request leaves"
    );
}

#[test]
fn all_pinned_compaction_window_raises_context_exhaustion() {
    let rounds = Arc::new(AtomicUsize::new(0));
    let source = one_section(
        "messages:user('pinned first', { compact = 'pin' })
         messages:assistant('a1', nil, { compact = 'pin' })
         messages:user('q2')
         messages:assistant('a2')
         messages:user('q3')
         local ok, err = pcall(models.loop)
         assert(not ok, 'an all-pinned window cannot shrink')
         assert(#messages == 5, 'the records stay intact')
         return err.kind .. '|' .. err.reason",
    );
    let trace = loop_scenario(source).chat_with(overflowing(&rounds)).run();
    assert_eq!(trace.text(), "context_exhausted|provider");
    assert_eq!(
        rounds.load(Ordering::SeqCst),
        1,
        "the request left and was rejected, and nothing was retried"
    );
}
