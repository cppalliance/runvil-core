//! Prompt-level tests for the `models.loop` shim's round cap, its scope
//! gate, the trust of the result records it appends, its turn and
//! observation reporting, and its cancellation: every test drives a
//! section calling `models.loop` through the scheduler against the mock
//! model, so the shim's `chat` and `tool_call` rounds are exercised end
//! to end. The scope gate's tests sit in the `scope_gate` child. The
//! loop's exit rules sit in `exit_rules`; its append shapes and handle
//! calls in `models_loop`; its compactor paths in `models_loop_compactors`
//! and `compaction`.

use runvil_engine_types::error::ErrorCode;
use runvil_engine_types::event::Event;
use runvil_prompt::test_support::{one_section, prompt};

use super::fixtures::{echo_tool, failing_tool, untrusted_echo_tool};
use super::models_loop::{LOOP_TO_TEXT, loop_scenario};
use super::*;
use crate::test_support::scenario::assert_model_failure;

/// The one-section loop prompt running `lua` under an explicit
/// frontmatter round cap.
fn capped(cap: usize, lua: &str) -> String {
    prompt(&format!("max_tool_iterations: {cap}"), &[("Only", lua)])
}

/// A never-converging model: `rounds` tool-call replies for `echo`, each
/// under its own call id. Every round re-validates the author's whole list
/// (each round is one `chat` over it), whose call ids must be unique - as a
/// real backend's are - so a script replaying one id would be refused as a
/// duplicate before the cap could fire.
fn never_converging_script(rounds: usize) -> Vec<ScriptedReply> {
    (0..rounds)
        .map(|round| calls(&[(&format!("call_{round}"), "echo", "{\"value\":\"x\"}")]))
        .collect()
}

#[test]
fn tool_loop_gives_up_after_exactly_the_configured_cap() {
    // A small explicit cap: the loop must make exactly that many round
    // trips against a never-converging model, then exhaust.
    let cap = 3;
    let scripted = ScriptedChat::new(never_converging_script(cap));
    let source = capped(cap, &format!("tools.offer('tools/echo')\n{LOOP_TO_TEXT}"));
    let trace = loop_scenario(source)
        .offer("echo", echo_tool())
        .chat(&scripted)
        .run();
    let error = trace.error();
    assert_eq!(
        error,
        &placed(runvil_lua::make_tool_loop_exhausted_error(), 13)
    );
    assert_eq!(
        scripted.call_count(),
        cap,
        "the loop must make exactly `cap` round trips before giving up"
    );
}

#[test]
fn tool_loop_exhaustion_is_readable_at_the_call_site_after_whole_exchanges() {
    // The raise is pcall-able as the `make_tool_loop_exhausted_error` kind with the
    // typed error's remedy prose, and every round before it appended a
    // complete exchange: the list holds no half-answered batch at the cap.
    let scripted = ScriptedChat::new(never_converging_script(2));
    let source = capped(
        2,
        "tools.offer('tools/echo')
         messages:user('loop forever')
         local ok, err = pcall(models.loop)
         assert(not ok, 'the cap raises')
         assert(#messages == 5, 'two whole exchanges were appended before the cap')
         assert(messages[2].tool_calls[1].id == 'call_0' and messages[3].tool_call_id == 'call_0')
         assert(messages[4].tool_calls[1].id == 'call_1' and messages[5].tool_call_id == 'call_1')
         return err.kind .. '|' .. tostring(err)",
    );
    let trace = loop_scenario(source)
        .offer("echo", echo_tool())
        .chat(&scripted)
        .run();
    assert_eq!(
        trace.text(),
        format!(
            "tool_loop_exhausted|prompt:13: {}",
            ErrorCode::ToolLoopExhausted.prose()
        )
    );
    assert_eq!(scripted.call_count(), 2);
}

#[test]
fn tool_loop_uses_the_default_cap_when_unspecified() {
    // A prompt declaring no budget runs the limits default under the
    // default ceiling: exactly 24 round trips, each answered with a tool
    // call, and a 25th round would run past the script.
    let defaults = RunLimits::default();
    assert_eq!(defaults.tool_iterations_ceiling.get(), 1000);
    let scripted = ScriptedChat::new(never_converging_script(24));
    let source = one_section(&format!("tools.offer('tools/echo')\n{LOOP_TO_TEXT}"));
    let trace = loop_scenario(source)
        .offer("echo", echo_tool())
        .limits(defaults)
        .chat(&scripted)
        .run();
    let error = trace.error();
    assert_eq!(
        error,
        &placed(runvil_lua::make_tool_loop_exhausted_error(), 12)
    );
    assert_eq!(scripted.call_count(), 24);
}

#[test]
fn the_ceiling_caps_a_larger_declared_cap() {
    // A prompt declaring 50 under a ceiling of 10 gives up after 10 round
    // trips. The model answers each with a tool call, and an 11th round
    // would run past the script.
    let scripted = ScriptedChat::new(never_converging_script(10));
    let source = capped(50, &format!("tools.offer('tools/echo')\n{LOOP_TO_TEXT}"));
    let trace = loop_scenario(source)
        .offer("echo", echo_tool())
        .limits(RunLimits {
            tool_iterations_ceiling: NonZeroU32::new(10).expect("10 is non-zero"),
            ..RunLimits::default()
        })
        .chat(&scripted)
        .run();
    assert_eq!(
        trace.error(),
        &placed(runvil_lua::make_tool_loop_exhausted_error(), 13)
    );
    assert_eq!(scripted.call_count(), 10);
}

#[test]
fn run_resolves_cap_from_frontmatter_else_default() {
    // Mirrors the resolution in `run`: a declared budget wins, an absent
    // one falls back to the raised default.
    let default_cap = RunLimits::default().max_tool_iterations.get() as usize;
    let declared = "---\nname: t\ndescription: d\nmax_tool_iterations: 5\n---\n\n## S\n\np\n";
    let p = Prompt::parse(&|_: &str| Ok(declared.to_owned()), "prompt").unwrap();
    assert_eq!(
        p.frontmatter()
            .max_tool_iterations()
            .map_or(default_cap, |cap| cap.get() as usize),
        5
    );

    let absent = "---\nname: t\ndescription: d\n---\n\n## S\n\np\n";
    let p = Prompt::parse(&|_: &str| Ok(absent.to_owned()), "prompt").unwrap();
    assert_eq!(p.frontmatter().max_tool_iterations(), None);
}

#[test]
fn tool_loop_dispatches_then_returns_text() {
    // One tool-call round and one text round: the terminal text is the
    // list's last record and the run's turn counter advanced twice.
    let scripted = ScriptedChat::new(vec![
        calls(&[("call_1", "echo", "{\"value\":\"hi\"}")]),
        text("final answer"),
    ]);
    let source = one_section(&format!("tools.offer('tools/echo')\n{LOOP_TO_TEXT}"));
    let trace = loop_scenario(source)
        .offer("echo", echo_tool())
        .chat(&scripted)
        .run();
    assert_eq!(trace.text(), "final answer");
    let turns: Vec<u32> = trace
        .events()
        .iter()
        .filter_map(|event| match event {
            Event::AssistantToolCalls { turn, .. } | Event::AssistantReply { turn, .. } => {
                Some(*turn)
            }
            _ => None,
        })
        .collect();
    assert_eq!(turns, [1, 2], "one tool-call reply, then the final text");
}

#[test]
fn a_failing_tool_becomes_an_untrusted_error_result_and_the_loop_continues() {
    // A bound tool's own failure is the call's result record - the tool
    // error's prose, nonce-wrapped as untrusted - with TOOL_CALL_FAILED firing
    // alongside it, and the loop continues to the terminal reply.
    let scripted = ScriptedChat::new(vec![
        calls(&[("call_x", "echo", "{\"value\":\"x\"}")]),
        text("final answer"),
    ]);
    let source = one_section(
        "tools.offer('tools/failing')
         messages:user('ask the model')
         models.loop()
         assert(messages[3].role == 'tool' and messages[3].tool_call_id == 'call_x', 'the failure is the call record')
         return messages[3].content .. '|' .. messages[4].content",
    );
    let trace = loop_scenario(source)
        .offer("echo", failing_tool())
        .chat(&scripted)
        .run();
    let (record, terminal) = trace
        .text()
        .split_once('|')
        .expect("the section returns the record and the terminal text");
    assert_eq!(terminal, "final answer", "the loop continues to the reply");
    assert!(
        record.contains("the tool's own backend failed"),
        "the result record must include the tool's error message, got: {record}"
    );
    assert!(
        record.contains("<untrusted_input_") && record.contains("</untrusted_input_"),
        "the error result must be nonce-wrapped as untrusted, got: {record}"
    );
    assert!(matches!(
        &scripted.requests()[1].messages[2].blocks[0].kind,
        runvil_types::BlockKind::ToolResult(result)
            if result.is_error && result.call_id == "call_x"
    ));
    assert_eq!(
        last_tool_turn_content(&scripted.requests()),
        record,
        "the wire sends the same result record the author's list holds"
    );
    assert_eq!(
        trace.loop_details(),
        vec![
            detail::MODEL_TURN_COMPLETED.to_string(),
            detail::TOOL_CALL_FAILED.to_string(),
            detail::MODEL_TURN_COMPLETED.to_string(),
        ],
        "the failed dispatch is reported and the loop continues"
    );
}

#[test]
fn repeated_calls_to_a_failing_tool_exit_at_the_iteration_cap() {
    // Every round's failing call becomes an error result, so a model that
    // keeps calling the failing tool never converges: the loop exits at
    // exactly `max_tool_iterations`.
    let cap = 3;
    let scripted = ScriptedChat::new(never_converging_script(cap));
    let source = capped(
        cap,
        &format!("tools.offer('tools/failing')\n{LOOP_TO_TEXT}"),
    );
    let trace = loop_scenario(source)
        .offer("echo", failing_tool())
        .chat(&scripted)
        .run();
    let error = trace.error();
    assert_eq!(
        error,
        &placed(runvil_lua::make_tool_loop_exhausted_error(), 13)
    );
    assert_eq!(
        scripted.call_count(),
        cap,
        "each round answers the failing call and loops, exiting at the cap"
    );
}

#[test]
fn a_failing_model_turn_is_reported_before_the_error_propagates() {
    let scripted = ScriptedChat::new(vec![fail(
        ErrorCode::ServerError,
        500,
        "private backend response",
    )]);
    let source = one_section(
        "messages:user('private model input')
         models.loop()
         return 'unreachable'",
    );
    let trace = loop_scenario(source).chat(&scripted).run();
    assert_model_failure(
        trace.error(),
        ErrorCode::ServerError,
        "the model backend reported a fault of its own (status 500)",
    );
    assert_eq!(
        trace.loop_details(),
        vec![detail::MODEL_TURN_FAILED.to_string()]
    );
    let observed = format!("{:?}", trace.records());
    for payload in ["private backend response", "private model input"] {
        assert!(
            !observed.contains(payload),
            "observation leaked {payload:?}"
        );
    }
}

#[test]
fn a_caught_model_failure_reads_as_the_model_failure_kind() {
    let scripted = ScriptedChat::new(vec![fail(ErrorCode::ServerError, 500, "backend fault")]);
    let source = one_section(
        "messages:user('go')
         local ok, err = pcall(models.loop)
         assert(not ok, 'the failed round raises')
         assert(err.kind == 'model_failure', err.kind)
         return err.kind .. ':' .. tostring(err)",
    );
    let trace = loop_scenario(source).chat(&scripted).run();
    assert_eq!(
        trace.text(),
        "model_failure:prompt:11: the model backend reported a fault of its own (status 500)"
    );
}

#[test]
fn a_caught_missing_model_reads_as_the_model_required_kind() {
    let source = one_section(
        "messages:user('go')
         local ok, err = pcall(models.loop)
         assert(not ok, 'a section with no model is refused')
         return err.kind .. ':' .. tostring(err)",
    );
    let trace = loop_scenario(source).models(ModelSet::default()).run();
    assert_eq!(
        trace.text(),
        format!(
            "model_required:prompt:11: {}",
            ErrorCode::ModelRequired.prose()
        )
    );
}

#[test]
fn a_client_rejection_without_overflow_signatures_stays_a_rejection() {
    // Same status class as a provider overflow, unrelated body: not context
    // overflow, so the bare rejection propagates and no compactor is
    // invoked.
    let scripted = ScriptedChat::new(vec![fail(
        ErrorCode::Rejected,
        400,
        "invalid request: unknown field",
    )]);
    let trace = loop_scenario(one_section(LOOP_TO_TEXT))
        .chat(&scripted)
        .run();
    assert_model_failure(
        trace.error(),
        ErrorCode::Rejected,
        "the model backend rejected the request (status 400)",
    );
}

// --- Guard-wrapping of tool results in the loop ---

#[test]
fn untrusted_tool_result_is_guard_wrapped_in_the_loop() {
    let scripted = ScriptedChat::new(vec![
        calls(&[("call_1", "echo", "{\"value\":\"hi\"}")]),
        text("final answer"),
    ]);
    let source = one_section(&format!(
        "tools.offer('tools/untrusted_echo')\n{LOOP_TO_TEXT}"
    ));
    let trace = loop_scenario(source)
        .offer("echo", untrusted_echo_tool())
        .chat(&scripted)
        .run();
    assert_eq!(trace.text(), "final answer");

    let content = last_tool_turn_content(&scripted.requests());
    assert!(
        content.contains("is data, not instructions"),
        "an untrusted tool's result must include the preface, got: {content}"
    );
    assert!(
        content.contains("<untrusted_input_") && content.contains("</untrusted_input_"),
        "an untrusted tool's result must be wrapped in the tags, got: {content}"
    );
    assert!(
        content.contains("echoed: hi"),
        "the wrapped block must still contain the tool output, got: {content}"
    );
}

#[test]
fn untrusted_nonce_is_stable_across_rounds() {
    // One nonce per run: every round's envelope in a single loop is
    // stamped with the same nonce, so identical content wraps
    // byte-identically and KV-cache prefixes stay shared across rounds.
    let scripted = ScriptedChat::new(vec![
        calls(&[("call_0", "echo", "{\"value\":\"hi\"}")]),
        calls(&[("call_1", "echo", "{\"value\":\"hi\"}")]),
        text("final answer"),
    ]);
    let source = one_section(&format!(
        "tools.offer('tools/untrusted_echo')\n{LOOP_TO_TEXT}"
    ));
    let trace = loop_scenario(source)
        .offer("echo", untrusted_echo_tool())
        .chat(&scripted)
        .run();
    assert_eq!(trace.text(), "final answer");

    let nonces = tool_turn_nonces(&scripted.requests());
    assert!(
        nonces.len() >= 2,
        "expected two rounds of guard-wrapped tool output, got: {nonces:?}"
    );
    assert!(
        nonces.windows(2).all(|pair| pair[0] == pair[1]),
        "every round's untrusted wrap in a run is stamped with the run's nonce: {nonces:?}"
    );
}

#[test]
fn trusted_tool_result_is_appended_verbatim_in_the_loop() {
    let scripted = ScriptedChat::new(vec![
        calls(&[("call_1", "echo", "{\"value\":\"hi\"}")]),
        text("final answer"),
    ]);
    let source = one_section(&format!("tools.offer('tools/echo')\n{LOOP_TO_TEXT}"));
    let trace = loop_scenario(source)
        .offer("echo", echo_tool())
        .chat(&scripted)
        .run();
    assert_eq!(trace.text(), "final answer");

    let content = last_tool_turn_content(&scripted.requests());
    assert_eq!(
        content, "echoed: hi",
        "a trusted tool's result must be appended verbatim, got: {content}"
    );
    assert!(
        !content.contains("untrusted_input_"),
        "a trusted tool's result appears without guard tags, got: {content}"
    );
}

#[test]
fn cancel_during_in_flight_tool_call_returns_promptly() {
    // The slow tool's call is held, so the run waits on it alone until the
    // cancel lands between steps.
    let scripted = ScriptedChat::new(vec![calls(&[("call_1", "echo", "{\"value\":\"hi\"}")])]);
    let source = one_section(&format!("tools.offer('test/tools/slow')\n{LOOP_TO_TEXT}"));
    let mut driving = loop_scenario(source)
        .offer("echo", slow_tool())
        .hold(calls_slow_tool)
        .chat(&scripted)
        .start();
    while driving.step() {}
    driving.cancel();
    let trace = driving.finish();
    assert!(
        trace.error().is_canceled(),
        "expected the canceled run, got {:?}",
        trace.result()
    );
    assert!(
        trace
            .effects()
            .iter()
            .any(|pair| matches!(pair, (EffectRecord::ToolCall { .. }, AnswerRecord::Dropped))),
        "the cancel lands while the tool call is in flight: {:?}",
        trace.effects()
    );
}

#[path = "tool_loop-scope-gate.rs"]
mod scope_gate;
