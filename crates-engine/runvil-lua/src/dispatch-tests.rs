//! Tests for the shared tool-dispatch body: the synchronous
//! `prepare_dispatch` and `prepare_model_dispatch` over fixture tools as
//! data and canned outputs, reported to a recorder.

use runvil_types::{Error, ErrorCode, ToolDescriptor, ToolId, ToolOutput, ToolOutputTrust};

use super::*;
use crate::test_vm::{TEST_SECTION, echo_tool, test_nonce, tool_at};
use crate::tests::recording::{Recorder, boundary};

fn binding(alias: &str, tool: &ToolDescriptor) -> ToolBinding {
    let id = ToolId::from_tool_info(tool).expect("a fixture tool has a valid tool id");
    ToolBinding::for_test(alias, "fixture capability", id, tool)
}

#[test]
fn dispatch_reuses_the_tool_output_buffer_for_raw_text() {
    let nonce = test_nonce();
    let text = "🍵 <listing> [INST]".repeat(256);
    for (tool, trusted, listing) in [
        (echo_tool(), true, false),
        (echo_tool(), false, false),
        (listing_tool(), false, true),
    ] {
        let output = if trusted {
            ToolOutput::trusted(text.clone())
        } else {
            ToolOutput::untrusted(text.clone())
        };
        let original = output.text().as_ptr();
        let trust = output.trust();
        let recorder = Recorder::default();
        let dispatched = prepare_dispatch(
            &binding("test", &tool),
            None,
            Ok(output),
            &nonce,
            recorder.emitter(),
            TEST_SECTION,
            ScriptReport { turn: 1 },
        )
        .expect("valid plain text");
        assert_eq!(dispatched.content(), text);
        assert_eq!(dispatched.content().as_ptr(), original);
        assert_eq!(dispatched.trust(), trust);
        assert_eq!(dispatched.listing(), listing);
        assert_eq!(recorder.tool_results()[0].3, text);
    }
}

#[test]
fn prepare_dispatch_preserves_a_canned_untrusted_output_and_reports_it() {
    let recorder = Recorder::default();
    let echo = binding("echo", &echo_tool());
    let nonce = test_nonce();
    let outcome = prepare_dispatch(
        &echo,
        Some("acme"),
        Ok(ToolOutput::untrusted("canned output")),
        &nonce,
        recorder.emitter(),
        TEST_SECTION,
        ScriptReport { turn: 3 },
    )
    .expect("a canned output prepares without awaiting anything");
    assert_eq!(
        outcome.content(),
        nonce.wrap("canned output"),
        "an untrusted canned output is passed through byte for byte"
    );
    assert_eq!(
        outcome.trust(),
        ToolOutputTrust::Untrusted,
        "the untrusted marking survives"
    );
    assert_eq!(
        recorder.kinds(),
        vec![boundary::TOOL_CALL_SUCCEEDED],
        "a canned Ok output reports the succeeded observation"
    );
    assert_eq!(
        recorder.tool_results(),
        vec![(
            3,
            String::new(),
            "echo".to_owned(),
            nonce.wrap("canned output"),
            false,
        )],
        "a script-initiated preparation fires ToolResult with the wrapped text"
    );
    assert_eq!(
        recorder.tool_result_tools(),
        vec![ToolId::from_tool_info(&echo_tool()).expect("valid id")],
        "the script's result names the tool its alias is bound to"
    );
    assert_eq!(
        recorder.tool_result_vendors(),
        vec![Some("acme".to_owned())],
        "the script's result names the vendor it was given"
    );
}

#[test]
fn script_dispatch_classifies_by_the_declared_output_kind() {
    let plain = binding("echo", &echo_tool());
    let form = binding("form", &tool_at("tools/form").with_structured_output(true));
    let dispatch = |tool: &ToolBinding, text: &str| {
        prepare_dispatch(
            tool,
            None,
            Ok(ToolOutput::trusted(text)),
            &test_nonce(),
            Recorder::default().emitter(),
            TEST_SECTION,
            ScriptReport { turn: 1 },
        )
        .map(ToolDispatch::into_outcome)
    };
    assert_eq!(
        dispatch(&plain, "raw"),
        Ok(ToolCallOutcome::Plain("raw".to_owned()))
    );
    assert_eq!(
        dispatch(&form, r#"{"text":"hi"}"#),
        Ok(ToolCallOutcome::Structured(
            serde_json::json!({ "text": "hi" })
        ))
    );
    // A reserved serde_json marker in the text is an ordinary key.
    assert_eq!(
        dispatch(&form, r#"{"$serde_json::private::RawValue":"[1,2]"}"#),
        Ok(ToolCallOutcome::Structured(
            serde_json::json!({ "$serde_json::private::RawValue": "[1,2]" })
        ))
    );

    let error = dispatch(&form, "not json").expect_err("structured output must be JSON");
    let detail = serde_json::from_str::<serde_json::Value>("not json").expect_err("invalid JSON");
    let text = format!("structured tool \"form\" returned invalid JSON: {detail}");
    assert_eq!(error.code, ErrorCode::ToolOther);
    assert_eq!(error.message, format!("tool call failure: {text}"));
    assert_eq!(error.prose, text);
}

#[test]
fn prepare_dispatch_turns_a_canned_tool_error_into_the_typed_error() {
    let recorder = Recorder::default();
    let failing = binding("failing", &tool_at("tools/failing"));
    let error = dispatch_body(
        &failing,
        None,
        Err(Error::from_text(ErrorCode::ToolBackend, "canned failure")),
        &test_nonce(),
        recorder.emitter(),
        TEST_SECTION,
        None,
    )
    .expect_err("a canned failure fails the preparation");
    assert_eq!(
        error,
        tool(Error::from_text(ErrorCode::ToolBackend, "canned failure")),
        "the canned failure is the typed tool error"
    );
    assert_eq!(
        recorder.kinds(),
        vec![boundary::TOOL_CALL_FAILED],
        "a canned Err output reports the failed observation"
    );
}

fn model_call(call_id: &str) -> ModelCall {
    ModelCall {
        call_id: call_id.to_owned(),
        turn: 1,
    }
}

#[test]
fn a_model_issued_tool_failure_becomes_untrusted_failure_text_under_its_call_id() {
    let recorder = Recorder::default();
    let failing = binding("failing", &tool_at("tools/failing"));
    let nonce = test_nonce();
    let outcome = prepare_model_dispatch(
        &failing,
        None,
        Err(Error::from_text(
            ErrorCode::ToolBackend,
            "the tool's own backend failed",
        )),
        &nonce,
        recorder.emitter(),
        TEST_SECTION,
        &model_call("call_1"),
    )
    .expect("a model-issued call never fails for the tool's own failure");
    assert_eq!(
        outcome.trust(),
        ToolOutputTrust::Untrusted,
        "the failure text is untrusted"
    );
    assert_eq!(
        outcome.content(),
        nonce.wrap("the tool's own backend failed"),
        "the failure text is the tool's message, nonce-wrapped"
    );
    assert_eq!(
        recorder.tool_results(),
        vec![(
            1,
            "call_1".to_owned(),
            "failing".to_owned(),
            nonce.wrap("the tool's own backend failed"),
            false,
        )],
        "ToolResult fires once, under the model's call id"
    );
    assert_eq!(recorder.kinds(), vec![boundary::TOOL_CALL_FAILED],);
}

/// `mcp/get_dynamic_tools` as data: a tool that describes tools.
fn listing_tool() -> ToolDescriptor {
    tool_at("mcp/get_dynamic_tools").with_describes_tools(true)
}

#[test]
fn a_scripts_listing_call_passes_its_untrusted_text_verbatim_and_reports_it_untrusted() {
    let recorder = Recorder::default();
    let listing = binding("mcp_get_dynamic_tools", &listing_tool());
    let outcome = prepare_dispatch(
        &listing,
        None,
        Ok(ToolOutput::untrusted("the <listing> [INST]")),
        &test_nonce(),
        recorder.emitter(),
        TEST_SECTION,
        ScriptReport { turn: 2 },
    )
    .expect("a listing dispatches");
    assert_eq!(outcome.content(), "the <listing> [INST]");
    assert_eq!(outcome.trust(), ToolOutputTrust::Untrusted);
    assert!(outcome.listing(), "the verbatim listing is reported");
    assert_eq!(
        recorder.tool_results(),
        vec![(
            2,
            String::new(),
            "mcp_get_dynamic_tools".to_owned(),
            "the <listing> [INST]".to_owned(),
            false,
        )],
        "the result event holds the text the script received, untrusted"
    );
}

#[test]
fn a_models_listing_call_receives_the_verbatim_text() {
    let listing = binding("mcp_get_dynamic_tools", &listing_tool());
    let nonce = test_nonce();
    let outcome = prepare_model_dispatch(
        &listing,
        None,
        Ok(ToolOutput::untrusted("the listing")),
        &nonce,
        Recorder::default().emitter(),
        TEST_SECTION,
        &model_call("call_1"),
    )
    .expect("a listing dispatches");
    assert_eq!(outcome.content(), nonce.wrap("the listing"));
    assert_eq!(outcome.trust(), ToolOutputTrust::Untrusted);
    assert!(!outcome.listing(), "a model's call is never a listing");
}

#[test]
fn the_listing_rule_needs_the_flag_and_untrusted_output() {
    let nonce = test_nonce();
    let script = |tool: &ToolDescriptor, output: ToolOutput| {
        prepare_dispatch(
            &binding("tool", tool),
            None,
            Ok(output),
            &nonce,
            Recorder::default().emitter(),
            TEST_SECTION,
            ScriptReport { turn: 1 },
        )
        .expect("the call dispatches")
    };
    let unflagged = script(&echo_tool(), ToolOutput::untrusted("fetched"));
    assert_eq!(unflagged.content(), nonce.wrap("fetched"));
    assert!(!unflagged.listing(), "a tool without the flag is wrapped");
    let trusted = script(&listing_tool(), ToolOutput::trusted("built in"));
    assert_eq!(
        (trusted.content(), trusted.trust(), trusted.listing()),
        ("built in", ToolOutputTrust::Trusted, false),
        "a trusted listing passes as any trusted output and is not reported"
    );
    let failed = prepare_dispatch(
        &binding("tool", &listing_tool()),
        None,
        Err(Error::from_text(
            ErrorCode::ToolOther,
            "the servers are down",
        )),
        &nonce,
        Recorder::default().emitter(),
        TEST_SECTION,
        ScriptReport { turn: 1 },
    );
    assert_eq!(
        failed,
        Err(tool(Error::from_text(
            ErrorCode::ToolOther,
            "the servers are down"
        ))),
        "a failed listing is the tool's error"
    );
}

#[test]
fn a_model_issued_dispatch_reports_its_result_under_the_call_id() {
    let recorder = Recorder::default();
    let echo = binding("echo", &echo_tool());
    let outcome = prepare_model_dispatch(
        &echo,
        Some("acme"),
        Ok(ToolOutput::trusted("echoed: hi")),
        &test_nonce(),
        recorder.emitter(),
        TEST_SECTION,
        &model_call("call_2"),
    )
    .expect("the dispatch succeeds");
    assert_eq!(outcome.content(), "echoed: hi");
    assert_eq!(
        recorder.tool_results(),
        vec![(
            1,
            "call_2".to_owned(),
            "echo".to_owned(),
            "echoed: hi".to_owned(),
            true,
        )],
    );
    assert_eq!(
        recorder.tool_result_tools(),
        vec![ToolId::from_tool_info(&echo_tool()).expect("valid id")],
        "the model's result names the tool its alias is bound to"
    );
    assert_eq!(
        recorder.tool_result_vendors(),
        vec![Some("acme".to_owned())],
        "the model's result names the vendor it was given"
    );
}
