//! Answer-to-envelope rendering: every [`Answer`] variant round-trips through
//! Lua as the `(ok, result)` envelope, and a failure retains its typed
//! error. A successful `chat` answer resumes as an opaque userdata, which
//! the `models.loop` adapter's tests read.

use super::*;

#[test]
fn ok_answers_round_trip_through_lua() {
    assert_ok_answers([
        (Answer::Infer("completion".to_owned()), json!("completion")),
        (
            Answer::Call(Some("chain text".to_owned())),
            json!("chain text"),
        ),
        (Answer::Call(None), json!(null)),
        (Answer::Call(Some(String::new())), json!("")),
        (Answer::Receive("as sent".to_owned()), json!("as sent")),
        (Answer::Receive(String::new()), json!("")),
        (
            Answer::Reply("now shorten it".to_owned()),
            json!("now shorten it"),
        ),
        (Answer::Reply(String::new()), json!("")),
        (Answer::Send(true), json!(true)),
        (Answer::Send(false), json!(false)),
        (
            Answer::Arrivals(vec!["first".to_owned(), "second".to_owned()]),
            json!(["first", "second"]),
        ),
        (Answer::Arrivals(vec![]), json!([])),
        (Answer::Spawn("0.2".parse().expect("task id")), json!("0.2")),
        (Answer::Timer("0.3".parse().expect("task id")), json!("0.3")),
        (
            Answer::ToolCallResult(ToolCallOutcome::Plain("echoed: hi".to_owned())),
            json!("echoed: hi"),
        ),
        (
            Answer::ToolCallResult(ToolCallOutcome::Structured(json!({
                "text": "typed",
                "images": [],
            }))),
            json!({ "text": "typed", "images": [] }),
        ),
    ]);
}

/// The quota failure every failed answer here holds, and the same failure
/// as it crossed into a VM with no call line, with its author prose.
fn quota_and_answered() -> (Error, Error) {
    let quota = crate::make_lua_quota_error(crate::QuotaResource::LogEvent);
    let mut answered = quota.clone();
    answered.prose = format!(
        "lua log event quota exceeded. {}",
        ErrorCode::LuaQuota.prose()
    );
    (quota, answered)
}

#[test]
fn a_failed_answer_round_trips_and_retains_the_typed_error() {
    let lua = Lua::new();
    let (quota, answered) = quota_and_answered();
    let (envelope, retained) = answer_envelope(&lua, Err(quota)).expect("the envelope renders");
    assert_eq!(
        retained.as_ref(),
        Some(&answered),
        "the typed error is retained"
    );
    let (ok, result) = echo_through_lua(&lua, envelope);
    assert!(!ok);
    let (kind, message) = failure_parts(&lua, result);
    assert_eq!(kind, "lua");
    assert_eq!(message, answered.prose);
}

#[test]
fn a_failed_tool_answer_keeps_the_tools_prose_and_names_coordinates_only_when_located() {
    let lua = Lua::new();
    crate::error::set_prompt_file(&lua, "agents/a.md");
    let prose = "the backend refused; try another source";
    let failure = crate::error::tool(runvil_engine_types::tools::make_tool_error(
        ErrorCode::ToolBackend,
        prose,
    ));
    let (envelope, retained) =
        answer_envelope(&lua, Err(failure.clone())).expect("the envelope renders");
    assert_eq!(
        retained.as_ref(),
        Some(&failure),
        "with no call line, a tool failure crosses into the VM unchanged"
    );
    let (ok, result) = echo_through_lua(&lua, envelope);
    assert!(!ok);
    let (kind, message) = failure_parts(&lua, result);
    assert_eq!(
        (kind.as_str(), message.as_str()),
        ("tool", prose),
        "an unlocated table's message is the tool's own prose"
    );
    crate::error::set_call_line(&lua, NonZeroU32::new(5));
    let (envelope, retained) =
        answer_envelope(&lua, Err(failure.clone())).expect("the envelope renders");
    let retained = retained.expect("the failure is retained");
    assert_eq!(retained.prose, prose, "the tool's prose is untouched");
    assert_eq!(
        retained.at,
        NonZeroU32::new(5)
            .map(|line| runvil_engine_types::error::SourceLoc::line("agents/a.md", line)),
        "the failure is placed on the call line"
    );
    let (_, result) = echo_through_lua(&lua, envelope);
    let (_, message) = failure_parts(&lua, result);
    assert_eq!(message, format!("agents/a.md:5: {prose}"));
}

#[test]
fn a_join_any_delivery_of_a_failed_member_retains_the_members_typed_error() {
    // The wait succeeded, so the envelope is `(true, id, false, table)`,
    // but the member's failure is handed back typed as well: a shim that
    // re-raises it at once (`fanout` on a fatal arm) lets the driver
    // substitute the member's own error for the raised table.
    let lua = Lua::new();
    let task: TaskId = "0.1".parse().expect("a task id parses");
    let (quota, answered) = quota_and_answered();
    let (envelope, retained) = answer_envelope(
        &lua,
        Ok(Answer::JoinAny(TaskDelivery {
            task,
            outcome: Err(quota),
        })),
    )
    .expect("the envelope renders");
    assert_eq!(
        retained.as_ref(),
        Some(&answered),
        "the member's typed error is retained"
    );
    let (ok, id, member_ok, kind, message): (bool, String, bool, String, String) = lua
        .load(
            "local ok, id, member_ok, err = ...; \
             return ok, id, member_ok, err.kind, tostring(err)",
        )
        .call(envelope)
        .expect("the delivery reads back through Lua");
    assert!(ok, "the wait itself succeeded");
    assert_eq!(id, "0.1");
    assert!(!member_ok, "the member failed");
    assert_eq!(kind, "lua");
    assert_eq!(message, answered.prose);
}

#[test]
fn a_join_any_delivery_of_a_finished_member_retains_nothing() {
    let lua = Lua::new();
    let task: TaskId = "0.1".parse().expect("a task id parses");
    let (envelope, retained) = answer_envelope(
        &lua,
        Ok(Answer::JoinAny(TaskDelivery {
            task,
            outcome: Ok("done".to_owned()),
        })),
    )
    .expect("the envelope renders");
    assert!(retained.is_none(), "a success retains nothing");
    let (ok, member_ok, text): (bool, bool, String) = lua
        .load("local ok, _, member_ok, text = ...; return ok, member_ok, text")
        .call(envelope)
        .expect("the delivery reads back through Lua");
    assert!(ok);
    assert!(member_ok);
    assert_eq!(text, "done");
}

#[test]
fn a_status_answer_derives_ok_from_the_phase() {
    // `ok` is absent while the task runs, the outcome once it is done,
    // and false for a task that was canceled or abandoned.
    let lua = Lua::new();
    for (state, expected) in [
        (
            TaskPhase::Running {
                section: None,
                blocked: None,
            },
            "nil",
        ),
        (TaskPhase::Done { ok: true }, "true"),
        (TaskPhase::Done { ok: false }, "false"),
        (TaskPhase::Canceled, "false"),
        (TaskPhase::Abandoned, "false"),
    ] {
        let status = TaskStatus {
            target: "Child".to_owned(),
            state: state.clone(),
            turns: 0,
            tasks: Vec::new(),
            depth: 0,
            note: None,
        };
        let (envelope, retained) = answer_envelope(&lua, Ok(Answer::Status(Box::new(status))))
            .expect("the envelope renders");
        assert!(retained.is_none());
        let (ok, phase, status_ok): (bool, String, String) = lua
            .load("local ok, status = ...; return ok, status.state, tostring(status.ok)")
            .call(envelope)
            .expect("the status table reads back through Lua");
        assert!(ok);
        assert_eq!(phase, state.tag(), "{state:?}");
        assert_eq!(status_ok, expected, "{state:?}");
    }
}

/// A fresh VM with the `tools` namespace installed and one adhoc tool,
/// `grab`, defined through `tools.adhoc`.
fn lua_with_adhoc_grab() -> Lua {
    let lua = Lua::new();
    crate::tools::install_tools(
        &lua,
        &lua.globals(),
        &std::sync::Arc::new(crate::ToolSet::default()),
        &std::sync::Arc::new(std::sync::Mutex::new(crate::Offers::default())),
        &crate::bindings::AdhocTools::default(),
        &crate::MessageList::default(),
    )
    .expect("the tools install cannot fail on a fresh VM");
    lua.load(
        "tools.adhoc({ name = 'grab', description = 'Grab a value', \
           parameters = { value = 'string' } }, function(args) return 'got ' .. args.value end)",
    )
    .exec()
    .expect("the adhoc tool registers");
    lua
}

#[test]
fn an_adhoc_tool_call_answer_resumes_with_its_handler_args_and_stop_flag() {
    let lua = lua_with_adhoc_grab();
    for expected_stop in [false, true] {
        let (envelope, retained) = answer_envelope(
            &lua,
            Ok(Answer::ToolCallResult(ToolCallOutcome::Adhoc {
                alias: "grab".to_owned(),
                args: json!({ "value": "hi" }),
                stop: expected_stop,
            })),
        )
        .expect("the envelope renders");
        assert!(retained.is_none());
        let (ok, result_is_nil, handler_is_fn, called, stop): (bool, bool, bool, String, bool) =
            lua.load(
                "local ok, result, handler, args, stop = ...\n\
                 return ok, result == nil, type(handler) == 'function', handler(args), stop",
            )
            .call(envelope)
            .expect("the envelope reads back through Lua");
        assert!(ok);
        assert!(
            result_is_nil,
            "the result slot stays nil for an adhoc answer"
        );
        assert!(handler_is_fn, "the handler resumes as a function");
        assert_eq!(called, "got hi", "the registered handler runs on the args");
        assert_eq!(stop, expected_stop);
    }
}

#[test]
fn an_adhoc_tool_call_answer_for_an_unregistered_alias_is_an_error() {
    let lua = lua_with_adhoc_grab();
    let error = answer_envelope(
        &lua,
        Ok(Answer::ToolCallResult(ToolCallOutcome::Adhoc {
            alias: "missing".to_owned(),
            args: json!({}),
            stop: false,
        })),
    )
    .expect_err("an alias with no registered handler cannot render");
    assert!(
        error
            .to_string()
            .contains("an adhoc tool answer names a registered handler"),
        "the error names the broken invariant: {error}"
    );
}

#[test]
fn a_canceled_answer_round_trips_as_the_canceled_kind_and_retains_the_typed_error() {
    let lua = Lua::new();
    let (envelope, retained) =
        answer_envelope(&lua, Err(Error::canceled())).expect("the envelope renders");
    assert_eq!(
        retained,
        Some(Error::canceled()),
        "the typed error is retained"
    );
    let (ok, result) = echo_through_lua(&lua, envelope);
    assert!(!ok);
    let (kind, message) = failure_parts(&lua, result);
    assert_eq!(kind, "canceled");
    assert_eq!(
        message,
        ErrorCode::Canceled.prose(),
        "a cancel keeps its default prose"
    );
}

#[test]
fn from_dispatch_classifies_by_the_declared_output_kind() {
    use crate::ToolOutputKind;

    // Plain output passes through untouched.
    match ToolCallOutcome::from_dispatch(ToolOutputKind::Plain, "echo", "raw".to_owned()) {
        Ok(ToolCallOutcome::Plain(text)) => assert_eq!(text, "raw"),
        other => panic!("expected the plain passthrough, got {other:?}"),
    }
    // Structured output parses as JSON.
    match ToolCallOutcome::from_dispatch(
        ToolOutputKind::Structured,
        "form",
        "{\"text\":\"hi\"}".to_owned(),
    ) {
        Ok(ToolCallOutcome::Structured(json)) => assert_eq!(json, json!({ "text": "hi" })),
        other => panic!("expected the structured parse, got {other:?}"),
    }
    // A key that `serde_json` keeps for itself is a name.
    let reserved = r#"{"$serde_json::private::RawValue":"[1,2]"}"#;
    match ToolCallOutcome::from_dispatch(ToolOutputKind::Structured, "form", reserved.to_owned()) {
        Ok(ToolCallOutcome::Structured(json)) => {
            assert_eq!(json, json!({ "$serde_json::private::RawValue": "[1,2]" }));
        }
        other => panic!("expected the structured parse, got {other:?}"),
    }
    // Invalid JSON from a structured binding is the tool's error.
    match ToolCallOutcome::from_dispatch(ToolOutputKind::Structured, "form", "not json".to_owned())
    {
        Err(error) => {
            let detail = serde_json::from_str::<serde_json::Value>("not json")
                .expect_err("the output is not JSON");
            let text = format!("structured tool \"form\" returned invalid JSON: {detail}");
            assert_eq!(
                (error.code, &error.message, &error.prose),
                (
                    ErrorCode::ToolOther,
                    &format!("tool call failure: {text}"),
                    &text
                ),
                "the prose names the parse failure, under a message that names the call"
            );
        }
        other => panic!("expected the typed tool error, got {other:?}"),
    }
}

#[test]
fn empty_engine_built_lists_encode_as_json_arrays() {
    use crate::test_vm::{TestVm, block};
    use crate::{CoroStep, LuaBlockResult, Request, YieldParse};
    use runvil_engine_types::ids::{ChainId, TaskId};
    use runvil_vfs::VfsOutcome;

    let vm = TestVm::new().shims().build();
    let program = block(
        "local globbed = store.glob('*.none')\n\
         local pending = tasks.pending()\n\
         local status = tasks.status('0.0')\n\
         assert(json.encode(globbed) == '[]', 'empty store.glob encoded as ' .. json.encode(globbed))\n\
         assert(json.encode(pending) == '[]', 'empty tasks.pending encoded as ' .. json.encode(pending))\n\
         assert(json.encode(status.tasks) == '[]', 'empty status.tasks encoded as ' .. json.encode(status.tasks))\n\
         return 'ok'",
    );
    let mut step = vm.start_block_coro(&program).expect("block starts");
    loop {
        let (thread, values) = match step {
            CoroStep::Done(LuaBlockResult::Returned(Some(text))) => {
                assert_eq!(text, "ok");
                break;
            }
            CoroStep::Done(other) => panic!("unexpected block result: {other:?}"),
            CoroStep::Yielded(thread, values) => (thread, values),
        };
        let answer = match vm.request_from_yield(&values) {
            YieldParse::Request(Request::Store { .. }) => {
                Ok(Answer::Store(VfsOutcome::Paths(vec![])))
            }
            YieldParse::Request(Request::Pending) => Ok(Answer::Pending(vec![])),
            YieldParse::Request(Request::Status { .. }) => {
                Ok(Answer::Status(Box::new(TaskStatus {
                    target: "Worker".to_owned(),
                    state: TaskPhase::Done { ok: true },
                    turns: 0,
                    tasks: vec![],
                    depth: 1,
                    note: None,
                })))
            }
            other => panic!("unexpected yield: {other:?}"),
        };
        step = vm
            .resume_block_coro_answer(&program, &thread, answer)
            .expect("block resumes");
    }

    // Also verify empty Arrivals and ToolCallsResult carry the array metatable.
    let lua = vm.lua();
    let marker = lua.array_metatable();
    for answer in [
        Answer::Arrivals(vec![]),
        Answer::ToolCallsResult(vec![]),
        Answer::Pending(vec![]),
        Answer::Store(VfsOutcome::Paths(vec![])),
    ] {
        let (envelope, _) = answer_envelope(lua, Ok(answer)).expect("envelope renders");
        let (ok, result) = echo_through_lua(lua, envelope);
        assert!(ok);
        let Value::Table(table) = result else {
            panic!("expected table");
        };
        assert_eq!(table.metatable(), Some(marker.clone()));
    }

    // Also verify timed-out tasks.join returning an empty result encodes as [].
    let join_program = block(
        "local results, timed_out = tasks.join({ '0.0' }, { timeout = 1 })\n\
         assert(timed_out == true)\n\
         assert(json.encode(results) == '[]', 'empty tasks.join encoded as ' .. json.encode(results))\n\
         return 'ok'",
    );
    let timer_id = TaskId::from(ChainId::root().child(99));
    let mut step = vm
        .start_block_coro(&join_program)
        .expect("join block starts");
    loop {
        let (thread, values) = match step {
            CoroStep::Done(LuaBlockResult::Returned(Some(text))) => {
                assert_eq!(text, "ok");
                break;
            }
            CoroStep::Done(other) => panic!("unexpected join result: {other:?}"),
            CoroStep::Yielded(thread, values) => (thread, values),
        };
        let answer = match vm.request_from_yield(&values) {
            YieldParse::Request(Request::Timer { .. }) => Ok(Answer::Timer(timer_id.clone())),
            YieldParse::Request(Request::JoinAny { .. }) => Ok(Answer::JoinAny(TaskDelivery {
                task: timer_id.clone(),
                outcome: Ok(String::new()),
            })),
            other => panic!("unexpected join yield: {other:?}"),
        };
        step = vm
            .resume_block_coro_answer(&join_program, &thread, answer)
            .expect("join block resumes");
    }
    vm.teardown();
}
