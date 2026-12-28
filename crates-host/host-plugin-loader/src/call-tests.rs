//! Tests for a tool call through a Plugin's entry point: what each step
//! is sent and lent, how a result becomes an output or a failure, when
//! the future is pending, when a file request of a step is asked of the
//! call's files and which step is lent its answer, and that
//! RV_TOOL_CANCEL comes once for a call whose last step returned
//! RV_PENDING and for no other call. When a call parks, and what each
//! wake of its Plugin does, sit in the `wake` child module.

use std::ffi::c_void;
use std::num::NonZeroU32;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use runvil_plugin::{Approval, PermissionRequest, ToolContext, VfsError, VfsOp, VfsOutcome};
use runvil_plugin_sys::{RV_PERMISSION_ALLOW_ONCE, RV_PERMISSION_DENY, RV_PERMISSION_NONE};
use runvil_types::{
    ErrorCode, ModelDescriptor, ModelId, ThinkingSupport, ToolCallOrigin, ToolCaller,
    ToolOutputTrust,
};
use serde_json::json;

use crate::fakes::*;
use crate::plugin::HostResources;

#[path = "call-tests-wake.rs"]
mod wake;

const SEARCH: &str =
    r#"{"action":"files.search","target":"/src","details":[["Text","TODO"],["Files","*.rs"]]}"#;

fn question(call: *mut RvCall, json: &str) -> RvStatus {
    let args = step_args(call);
    // SAFETY: the open step lends this callback and the JSON lives through it.
    unsafe { args.request_permission.unwrap()(args.ctx, rv_str(json)) }
}

fn update(call: *mut RvCall, bytes: &[u8]) -> RvStatus {
    let args = step_args(call);
    // SAFETY: bytes remain readable throughout the open step's callback.
    unsafe { args.emit.unwrap()(args.ctx, rv_str_bytes(bytes)) }
}

#[test]
fn invalid_interactions_never_reach_review_and_cancel_pending_once() {
    for invalid in [
        "[]",
        r#"["read","a",[]]"#,
        "{}",
        "not JSON",
        r#"{"action":"read","target":"a","details":[],"extra":1}"#,
        r#"{"action":"read","action":"send","target":"a","details":[]}"#,
        r#"{"action":"read","target":" ","details":[]}"#,
        r#"{"action":"BAD","target":"a","details":[]}"#,
        r#"{"action":"read","target":"a","details":[[" ","x"]]}"#,
        r#"{"action":"read","target":"a","details":[["label",1]]}"#,
        &format!("{SEARCH}{}", " ".repeat(RV_MAX_TOOL_JSON)),
    ] {
        let invalid = invalid.to_owned();
        misuse(move |call| question(call, &invalid));
    }
    misuse(|call| update(call, &[0xff]));
    misuse(|call| {
        update(call, &vec![b'a'; RV_MAX_TOOL_TEXT]);
        update(call, b"x")
    });
    misuse(|call| {
        finish(call, RV_RESULT_TRUSTED, "done");
        update(call, b"late")
    });
    misuse(|call| {
        finish(call, RV_RESULT_TRUSTED, "done");
        question(call, SEARCH)
    });
    misuse(|call| {
        question(call, SEARCH);
        finish(call, RV_RESULT_TRUSTED, "done")
    });
    misuse(|call| {
        question(call, SEARCH);
        question(call, SEARCH)
    });
    misuse(|call| {
        question(call, SEARCH);
        ask_file(call, FileReq::Stat("/src"))
    });
    misuse(|call| {
        ask_file(call, FileReq::Stat("/src"));
        question(call, SEARCH)
    });
}

fn misuse(step: impl Fn(*mut RvCall) -> RvStatus + 'static) {
    let refused = Arc::new(AtomicBool::new(false));
    let observed = Arc::clone(&refused);
    let pack = made(script_step(move |call| {
        observed.store(step(call) == RV_ERR_MISUSE, Ordering::SeqCst);
        RV_PENDING
    }));
    let call = test_call("tool");
    let cx = call
        .context()
        .with_output(&|_| {})
        .with_approval(&|_| panic!("invalid step"));
    assert_eq!(
        block_on(pack.call(cx, json!({}))).unwrap_err().code,
        ErrorCode::ToolOther
    );
    assert!(refused.load(Ordering::SeqCst));
    assert_eq!(scripted_counts().2, 1);
}

#[test]
fn direct_review_matches_each_answer_and_delivers_the_last_update() {
    let mut step = 0;
    let pack = made(script_step(move |call| {
        let args = step_args(call);
        step += 1;
        match (step, args.permission_answer, args.answer.is_null()) {
            (1, RV_PERMISSION_NONE, true) => {
                update(call, b"before ");
                question(call, SEARCH);
                RV_PENDING
            }
            (2, RV_PERMISSION_ALLOW_ONCE, true) => {
                ask_file(call, FileReq::Read("/src/a.rs", 0, 4));
                RV_PENDING
            }
            (3, RV_PERMISSION_NONE, false) => {
                update(call, b"read ");
                question(call, SEARCH);
                RV_PENDING
            }
            (4, RV_PERMISSION_DENY, true) => {
                update(call, b"denied");
                finish(call, RV_RESULT_UNTRUSTED, r#"{"found":1}"#)
            }
            _ => RV_ERR_MISUSE,
        }
    }));
    let call = seeded_call("tool", &[("/src/a.rs", "TODO")]);
    let output = Mutex::new(String::new());
    let sink = |text: &str| output.lock().unwrap().push_str(text);
    let reviews = AtomicUsize::new(0);
    let review = |request: PermissionRequest| -> runvil_types::BoxFuture<'_, Approval> {
        assert_eq!(
            request,
            PermissionRequest::new("files.search", "/src")
                .detail("Text", "TODO")
                .detail("Files", "*.rs")
        );
        let nth = reviews.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            if nth == 0 {
                Approval::AllowOnce
            } else {
                Approval::Deny
            }
        })
    };
    let cx = call.context().with_output(&sink).with_approval(&review);
    let result = block_on(pack.call(cx, json!({}))).unwrap();
    assert_eq!(result.trust(), ToolOutputTrust::Untrusted);
    assert_eq!(result.text(), r#"{"found":1}"#);
    assert_eq!(*output.lock().unwrap(), "before read denied");
    assert_eq!(reviews.load(Ordering::SeqCst), 2);
    assert_eq!(scripted_counts().2, 0);
}

#[test]
fn concurrent_calls_wait_for_their_own_reply_and_cancel_once() {
    let pack = made(script_step(|call| {
        let args = step_args(call);
        match args.permission_answer {
            RV_PERMISSION_NONE => {
                question(call, SEARCH);
                wake_call(call);
                RV_PENDING
            }
            RV_PERMISSION_ALLOW_ONCE => finish(call, RV_RESULT_TRUSTED, "allowed"),
            _ => finish(call, RV_RESULT_OTHER, "denied"),
        }
    }));
    let call = test_call("tool");
    let pending = |_: PermissionRequest| -> runvil_types::BoxFuture<'_, Approval> {
        Box::pin(std::future::pending())
    };
    let mut first = pack.call(call.context().with_approval(&pending), json!({}));
    let mut task = std::task::Context::from_waker(std::task::Waker::noop());
    for _ in 0..3 {
        assert!(first.as_mut().poll(&mut task).is_pending());
    }
    let cx = call
        .context()
        .with_approval(&|_| Box::pin(async { Approval::AllowOnce }));
    assert_eq!(
        block_on(pack.call(cx, json!({}))).unwrap().text(),
        "allowed"
    );
    assert!(first.as_mut().poll(&mut task).is_pending());
    // lint-allow(drop-call-result): dropping the pending future must cancel exactly once
    drop(first);
    assert_eq!(scripted_counts().2, 1);
}

#[test]
fn disabled_review_skips_rust_builders_and_rejects_reused_callbacks() {
    let call = test_call("tool");
    let cx = call.context().with_output(&|_| {});
    block_on(cx.request_permission(|| panic!("review is disabled"))).unwrap();
    let pack = made(script_step(|call| {
        let args = step_args(call);
        if args.request_permission.is_some() || args.emit.is_none() {
            return RV_ERR_MISUSE;
        }
        // SAFETY: simulate a Plugin reusing a function from another call
        // with the current context and live text.
        unsafe { super::request_permission(args.ctx, rv_str(SEARCH)) };
        RV_PENDING
    }));
    let error = block_on(pack.call(cx, json!({}))).unwrap_err();
    assert!(error.message.contains("did not offer request_permission"));
    assert_eq!(scripted_counts().2, 1);
}

pack_fake!(
    echo,
    {
        pub(super) static WELL_FORMED: AtomicUsize = AtomicUsize::new(1);
    },
    new: |call| {
        set_pack_run(call, instance(PACK_TAG));
        add_tool(call, "echo");
        add_tool(call, "page");
        add_tool(call, "fails")
    },
    step: |call| {
        if !contract_holds(call, RV_TOOL_CALL) || pack_run(call) != instance(PACK_TAG) {
            WELL_FORMED.store(0, Ordering::SeqCst);
        }
        let args = step_args(call);
        let (tool, arguments) = (text(args.tool), text(args.arguments));
        match tool.as_str() {
            "echo" => finish(call, RV_RESULT_TRUSTED, &format!("{tool} {arguments}")),
            "page" => finish(call, RV_RESULT_UNTRUSTED, "text from outside"),
            _ => finish(
                call,
                arguments.parse().unwrap_or(RV_RESULT_OTHER),
                &format!("failed as {arguments}"),
            ),
        }
    }
);

#[test]
fn a_call_sends_the_tool_name_and_arguments_and_maps_trust_and_failure_kinds() {
    let pack = made(echo::entry);
    let output = call_tool(&*pack, "echo", json!({ "b": [1, 2], "a": "x" })).expect("the call");
    assert_eq!(output.text(), r#"echo {"a":"x","b":[1,2]}"#);
    assert_eq!(output.trust(), ToolOutputTrust::Trusted);
    assert_eq!(echo::WELL_FORMED.load(Ordering::SeqCst), 1);
    assert_eq!(echo::CANCELS.load(Ordering::SeqCst), 0);

    let untrusted = call_tool(&*pack, "page", json!({})).expect("the call");
    assert_eq!(untrusted.text(), "text from outside");
    assert_eq!(untrusted.trust(), ToolOutputTrust::Untrusted);

    for (kind, code) in [
        (RV_RESULT_INVALID_ARGUMENTS, ErrorCode::ToolInvalidArguments),
        (RV_RESULT_BACKEND, ErrorCode::ToolBackend),
        (RV_RESULT_TRANSPORT, ErrorCode::ToolTransport),
        (RV_RESULT_OTHER, ErrorCode::ToolOther),
    ] {
        let failure = call_tool(&*pack, "fails", json!(kind)).expect_err("the call fails");
        assert_eq!(failure.code, code, "kind {kind}");
        assert_eq!(failure.message, format!("failed as {kind}"));
        assert_eq!(failure.prose, failure.message);
    }
}

#[test]
fn each_step_gets_the_state_the_last_one_left_and_a_call_that_ended_gets_no_cancel() {
    let states = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&states);
    let pack = made(script_step(move |call| {
        let steps = tool_call(call).addr();
        seen.lock().expect("lock").push(steps);
        if steps < 2 {
            set_tool_call(call, ptr::without_provenance_mut(steps + 1));
            wake_call(call);
            return RV_PENDING;
        }
        finish(call, RV_RESULT_TRUSTED, "done")
    }));
    let output = call_tool(&*pack, "tool", json!({})).expect("the call succeeds");
    assert_eq!(output.text(), "done");
    assert_eq!(*states.lock().expect("lock"), [0, 1, 2]);
    let (_, _, cancels, well_formed) = scripted_counts();
    assert_eq!(cancels, 0);
    assert!(well_formed);
}

#[test]
fn every_step_of_a_call_is_lent_one_waker_and_the_resources_as_they_were_when_the_call_started() {
    let lent = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&lent);
    let entry = script_step(move |call| {
        let args = step_args(call);
        // SAFETY: `call` is a live `RvCall` for this step.
        seen.lock()
            .expect("lock")
            .push((text(unsafe { (*call).resources }), args.waker.ctx.addr()));
        let steps = tool_call(call).addr();
        if steps < 2 {
            set_tool_call(call, ptr::without_provenance_mut(steps + 1));
            wake_call(call);
            return RV_PENDING;
        }
        finish(call, RV_RESULT_TRUSTED, "done")
    });
    let reads = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&reads);
    let mut resources = HostResources::new();
    resources
        .provide("acme/count", move || {
            Some(json!(counted.fetch_add(1, Ordering::SeqCst) + 1))
        })
        .expect("the name is a vendor and a name");
    let (_plugin, pack) = made_with(entry, &resources);
    call_tool(&*pack, "tool", json!({})).expect("the first call succeeds");
    call_tool(&*pack, "tool", json!({})).expect("the second call succeeds");

    let lent = lent.lock().expect("lock").clone();
    let texts: Vec<&str> = lent.iter().map(|(text, _)| text.as_str()).collect();
    // Reads occur once for begin_run, once for new_pack, and once per call.
    let (first, second) = (r#"{"acme/count":3}"#, r#"{"acme/count":4}"#);
    assert_eq!(texts, [first, first, first, second, second, second]);
    assert_eq!(reads.load(Ordering::SeqCst), 4);
    for call in lent.chunks(3) {
        let waker_ctx = call[0].1;
        assert_ne!(waker_ctx, 0);
        assert!(call.iter().all(|(_, c)| *c == waker_ctx), "{call:?}");
    }
}

#[test]
fn a_call_of_a_host_that_offers_nothing_is_lent_an_empty_object() {
    let pack = made(script_step(|call| {
        // SAFETY: `call` is a live `RvCall` for this step.
        finish(call, RV_RESULT_TRUSTED, &text(unsafe { (*call).resources }))
    }));
    let output = call_tool(&*pack, "tool", json!({})).expect("the call succeeds");
    assert_eq!(output.text(), "{}");
}

#[test]
fn every_step_of_a_call_is_lent_its_caller_section_entry_and_model() {
    let lent = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&lent);
    let pack = made(script_step(move |call| {
        let args = step_args(call);
        seen.lock().expect("lock").push((
            args.caller,
            text(args.section),
            text(args.entry),
            text(args.model),
        ));
        let steps = tool_call(call).addr();
        if steps < 1 {
            set_tool_call(call, ptr::without_provenance_mut(steps + 1));
            wake_call(call);
            return RV_PENDING;
        }
        finish(call, RV_RESULT_TRUSTED, "done")
    }));

    let call = test_call("tool");
    let model = ModelDescriptor::new(
        ModelId::new("test", "m").expect("a valid model id"),
        "The round's model",
        NonZeroU32::new(4096).expect("a non-zero context window"),
        ThinkingSupport::Never,
    )
    .with_provider("acme");
    let model_origin = ToolCallOrigin::new("Ask", ToolCaller::Model)
        .with_entry("0.2")
        .with_model("m")
        .unwrap();
    let model_cx = ToolContext::new(call.context().tool(), &model_origin, call.context().files())
        .with_model(&model)
        .unwrap();
    block_on(pack.call(model_cx, json!({}))).expect("the model call succeeds");

    let script_origin = ToolCallOrigin::new("Only", ToolCaller::Script).with_entry("0.0");
    let script_cx = ToolContext::new(
        call.context().tool(),
        &script_origin,
        call.context().files(),
    );
    block_on(pack.call(script_cx, json!({}))).expect("the script call succeeds");

    let expected_model = (
        RV_CALLER_MODEL,
        "Ask".to_owned(),
        "0.2".to_owned(),
        r#"{"context":4096,"description":"The round's model","name":"m","provider":"acme","server":"test","thinking":"never"}"#.to_owned(),
    );
    let expected_script = (
        RV_CALLER_SCRIPT,
        "Only".to_owned(),
        "0.0".to_owned(),
        String::new(),
    );
    assert_eq!(
        *lent.lock().expect("lock"),
        [
            expected_model.clone(),
            expected_model,
            expected_script.clone(),
            expected_script
        ]
    );
}

#[test]
fn a_resource_that_panics_as_it_is_read_ends_that_call_alone_and_sends_it_nothing() {
    let steps = Arc::new(AtomicUsize::new(0));
    let seen_steps = Arc::clone(&steps);
    let entry = script_step(move |call| {
        seen_steps.fetch_add(1, Ordering::SeqCst);
        // SAFETY: `call` is a live `RvCall` for this step.
        finish(call, RV_RESULT_TRUSTED, &text(unsafe { (*call).resources }))
    });
    let broken = Arc::new(AtomicBool::new(true));
    let flag = Arc::clone(&broken);
    let mut resources = HostResources::new();
    resources
        .provide("acme/flaky", move || {
            assert!(!flag.load(Ordering::SeqCst), "the resource is broken");
            Some(json!(true))
        })
        .expect("the name is a vendor and a name");
    let (plugin, pack) = made_with(entry, &HostResources::new());
    let run = plugin
        .attach()
        .expect("attaches")
        .begin_run(HostResources::new())
        .expect("begins");
    let _ = run;
    let call_res = call_tool(&*pack, "tool", json!({}));
    assert!(call_res.is_ok());

    let broken_host = plugin.attach().expect("attaches");
    assert!(broken_host.begin_run(resources.clone()).is_err());
    assert_eq!(steps.load(Ordering::SeqCst), 1);

    let healthy_pack = {
        let ok_flag = Arc::new(AtomicBool::new(false));
        let ok_read = Arc::clone(&ok_flag);
        let mut r = HostResources::new();
        r.provide("acme/flaky", move || {
            assert!(!ok_read.load(Ordering::SeqCst), "the resource is broken");
            Some(json!(true))
        })
        .expect("valid name");
        let run = broken_host.begin_run(r).expect("begins healthy");
        let pack = run.new_pack(FAKE_PACK).expect("new pack");
        ok_flag.store(true, Ordering::SeqCst);
        pack
    };
    let call = test_call("tool");
    let error = block_on(healthy_pack.call(call.context(), json!({})))
        .expect_err("panicking reader fails before invoking the Plugin");
    assert_eq!(error.code, ErrorCode::ToolOther);
    assert_eq!(steps.load(Ordering::SeqCst), 1);
    assert_eq!(scripted_counts().2, 0);
    assert_eq!(plugin.slots.made(), 1);
    drop(healthy_pack);
    drop(broken_host);

    broken.store(false, Ordering::SeqCst);
    let (_p2, pack2) = made_with(
        script_step(|call| {
            // SAFETY: `call` is a live `RvCall` for this step.
            finish(call, RV_RESULT_TRUSTED, &text(unsafe { (*call).resources }))
        }),
        &resources,
    );
    let output = call_tool(&*pack2, "tool", json!({})).expect("the next call succeeds");
    assert_eq!(output.text(), r#"{"acme/flaky":true}"#);
}

pack_fake!(
    abandoned,
    {},
    new: |call| {
        set_pack_run(call, instance(PACK_TAG));
        add_tool(call, "slow")
    },
    step: |call| {
        set_tool_call(call, instance(0x300));
        RV_PENDING
    }
);

#[test]
fn dropping_a_pending_unpolled_or_stateless_call_follows_cancel_contract() {
    let pack = made(abandoned::entry);
    let call = test_call("slow");
    let mut poller = CallPoller::new(&*pack, &call);
    poller.poll_pending();
    assert_eq!(abandoned::CANCELS.load(Ordering::SeqCst), 0);
    drop(poller);
    assert_eq!(abandoned::CANCELS.load(Ordering::SeqCst), 1);
    assert_eq!(abandoned::CANCELED.load(Ordering::SeqCst), instance(0x300));
    drop(pack);
    assert_eq!(
        *abandoned::ORDER.lock().expect("the lock holds"),
        [RV_TOOL_CANCEL, RV_PACK_DELETE, RV_PLUGIN_UNLOAD]
    );

    // Never-polled call sends nothing.
    let pack = made(script_step(|_call| RV_PENDING));
    let call = test_call("tool");
    // lint-allow(drop-call-result): test drops a never-polled call future to verify no cancel is sent
    drop(pack.call(call.context(), json!({})));
    assert_eq!(scripted_counts().2, 0);

    // Stateless pending call is canceled with NULL.
    pack_fake!(
        stateless,
        {},
        new: |call| {
            set_pack_run(call, instance(PACK_TAG));
            add_tool(call, "slow")
        },
        step: |_call| RV_PENDING
    );
    let pack = made(stateless::entry);
    let call = test_call("slow");
    let mut poller = CallPoller::new(&*pack, &call);
    poller.poll_pending();
    drop(poller);
    assert_eq!(stateless::CANCELS.load(Ordering::SeqCst), 1);
    assert!(stateless::CANCELED.load(Ordering::SeqCst).is_null());
}

fn three_bytes() -> VfsOp {
    VfsOp::ReadRange {
        path: "/notes/a.md".to_owned(),
        offset: 2,
        len: 3,
    }
}

#[test]
fn a_request_goes_to_the_calls_files_at_once_and_the_call_gets_no_step_until_its_outcome_is_there()
{
    let steps = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&steps);
    let pack = made(script_step(move |call| {
        seen.fetch_add(1, Ordering::SeqCst);
        if tool_call(call).is_null() {
            set_tool_call(call, instance(0x300));
            ask_file(call, FileReq::Read("/notes/a.md", 2, 3));
            return RV_PENDING;
        }
        let ans = file_answer(call, FileReq::Read("/notes/a.md", 2, 3));
        finish(call, RV_RESULT_UNTRUSTED, &format!("{ans:?}"))
    }));
    let call = test_call("tool");
    let files = HeldFiles::default();
    let mut poller = CallPoller::over_files(&*pack, &call, &files);

    poller.poll_pending();
    assert_eq!(files.asked(), [three_bytes()]);
    poller.poll_pending();
    assert_eq!(steps.load(Ordering::SeqCst), 1);
    assert_eq!(poller.wakes(), 0);

    files.answer(0, Ok(VfsOutcome::Bytes(b"llo".to_vec())));
    assert_eq!(poller.wakes(), 1);
    let result = poller.poll_ready();
    assert_eq!(
        result.expect("the call succeeds").text(),
        format!("Some(Ok(Bytes({:?})))", b"llo")
    );
    assert_eq!(steps.load(Ordering::SeqCst), 2);
    assert_eq!(files.asked().len(), 1);
    assert_eq!(scripted_counts().2, 0);
}

#[test]
fn a_request_whose_outcome_is_there_at_once_is_answered_in_the_step_of_the_next_poll() {
    let steps = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&steps);
    let pack = made(script_step(move |call| {
        seen.fetch_add(1, Ordering::SeqCst);
        if tool_call(call).is_null() {
            set_tool_call(call, instance(0x300));
            ask_file(call, FileReq::Read("/notes/a.md", 2, 3));
            return RV_PENDING;
        }
        let ans = file_answer(call, FileReq::Read("/notes/a.md", 2, 3));
        finish(call, RV_RESULT_UNTRUSTED, &format!("{ans:?}"))
    }));
    let call = seeded_call("tool", &[("/notes/a.md", "hello")]);
    let mut poller = CallPoller::new(&*pack, &call);

    poller.poll_pending();
    assert_eq!(steps.load(Ordering::SeqCst), 1);
    assert_eq!(poller.wakes(), 1);
    let result = poller.poll_ready();
    assert_eq!(
        result.expect("the call succeeds").text(),
        format!("Some(Ok(Bytes({:?})))", b"llo")
    );
}

#[test]
fn only_the_step_after_a_request_is_lent_an_answer() {
    let lent_flags = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&lent_flags);
    let pack = made(script_step(move |call| {
        let steps = tool_call(call).addr();
        set_tool_call(call, ptr::without_provenance_mut(steps + 1));
        seen.lock().expect("lock").push(lent(call).is_some());
        match steps {
            1 => {
                ask_file(call, FileReq::Stat("/notes/a.md"));
                RV_PENDING
            }
            0 | 2 => {
                wake_call(call);
                RV_PENDING
            }
            _ => finish(call, RV_RESULT_TRUSTED, "done"),
        }
    }));
    let call = seeded_call("tool", &[("/notes/a.md", "hello")]);
    block_on(pack.call(call.context(), json!({}))).expect("the call succeeds");
    assert_eq!(
        *lent_flags.lock().expect("lock"),
        [false, false, true, false]
    );
}

#[test]
fn a_failed_operation_is_lent_as_its_error_and_dropping_while_waiting_cancels_once() {
    let pack = made(script_step(|call| {
        if tool_call(call).is_null() {
            set_tool_call(call, instance(0x300));
            ask_file(call, FileReq::Read("/notes/a.md", 2, 3));
            return RV_PENDING;
        }
        let ans = file_answer(call, FileReq::Read("/notes/a.md", 2, 3));
        finish(call, RV_RESULT_UNTRUSTED, &format!("{ans:?}"))
    }));
    let call = test_call("tool");
    let files = HeldFiles::default();
    let mut poller = CallPoller::over_files(&*pack, &call, &files);
    poller.poll_pending();
    files.answer(
        0,
        Err(VfsError::PermissionDenied {
            path: "/notes/a.md".to_owned(),
            reason: "this run reads nothing under /notes".to_owned(),
        }),
    );
    let result = poller.poll_ready();
    assert_eq!(
        result.expect("the call succeeds").text(),
        "Some(Err((4, \"this run reads nothing under /notes\")))"
    );

    // Dropping a call waiting on HeldFiles cancels once and ignores late outcome.
    let steps = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&steps);
    let pack = made(script_step(move |call| {
        seen.fetch_add(1, Ordering::SeqCst);
        set_tool_call(call, instance(0x300));
        ask_file(call, FileReq::Read("/notes/a.md", 2, 3));
        RV_PENDING
    }));
    let files = HeldFiles::default();
    let mut poller = CallPoller::over_files(&*pack, &call, &files);
    poller.poll_pending();
    assert_eq!(files.asked(), [three_bytes()]);
    drop(poller);
    assert_eq!(scripted_counts().2, 1);
    files.answer(0, Ok(VfsOutcome::Bytes(b"llo".to_vec())));
    assert_eq!(steps.load(Ordering::SeqCst), 1);
}

#[test]
fn the_request_of_a_step_that_ends_its_call_is_not_asked_of_the_files() {
    for (status, message) in [
        (
            RV_OK,
            "the tool's Plugin answered RV_TOOL_CALL with RV_OK without finishing the call",
        ),
        (
            ODD_STATUS,
            "the tool's Plugin answered RV_TOOL_CALL with status 77",
        ),
    ] {
        let pack = made(script_step(move |call| {
            ask_file(call, FileReq::Read("/notes/a.md", 2, 3));
            status
        }));
        let call = test_call("tool");
        let files = HeldFiles::default();
        let failure = block_on(pack.call(context_over(&call, &files), json!({})))
            .expect_err("the call fails");
        assert_eq!(failure.message, message);
        assert_eq!(files.asked(), [], "status {status}");
    }
}

#[test]
fn step_status_and_finish_misuses_fail_with_expected_cancel_count() {
    type StepCase = (
        &'static str,
        &'static str,
        usize,
        fn(*mut RvCall) -> RvStatus,
    );
    let cases: &[StepCase] = &[
        (
            "ok without finish",
            "the tool's Plugin answered RV_TOOL_CALL with RV_OK without finishing the call",
            0,
            |_call| RV_OK,
        ),
        (
            "odd status",
            "the tool's Plugin answered RV_TOOL_CALL with status 77",
            0,
            |_call| ODD_STATUS,
        ),
        (
            "odd status after finish",
            "the tool's Plugin answered RV_TOOL_CALL with status 77",
            0,
            |call| {
                finish(call, RV_RESULT_TRUSTED, "done");
                ODD_STATUS
            },
        ),
        (
            "finish then pending",
            "the tool's Plugin misused the tool call: a step called finish and then returned RV_PENDING",
            1,
            |call| {
                finish(call, RV_RESULT_TRUSTED, "done");
                RV_PENDING
            },
        ),
        (
            "second request then pending",
            "the tool's Plugin misused the tool call: a step made a second file request",
            1,
            |call| {
                ask_file(call, FileReq::Stat("/a"));
                ask_file(call, FileReq::Stat("/a"));
                RV_PENDING
            },
        ),
        (
            "finish after request",
            "the tool's Plugin misused the tool call: a step called finish after it made a file request",
            0,
            |call| {
                ask_file(call, FileReq::Stat("/a"));
                finish(call, RV_RESULT_TRUSTED, "done");
                RV_OK
            },
        ),
        (
            "request after finish",
            "the tool's Plugin misused the tool call: a step made a file request after it called finish",
            0,
            |call| {
                finish(call, RV_RESULT_TRUSTED, "done");
                ask_file(call, FileReq::Stat("/a"));
                RV_OK
            },
        ),
        (
            "bad result kind before valid finish",
            "the tool's Plugin misused the tool call: the result's kind is not one of the RV_RESULT constants",
            0,
            |call| {
                finish(call, 6, "what kind is this");
                finish(call, RV_RESULT_TRUSTED, "done")
            },
        ),
        (
            "null result then pending",
            "the tool's Plugin misused the tool call: finish was handed a NULL result",
            1,
            |call| {
                finish_as(call, ctx(call), ptr::null());
                RV_PENDING
            },
        ),
        (
            "second finish",
            "the tool's Plugin misused the tool call: finish was called twice",
            0,
            |call| {
                finish(call, RV_RESULT_TRUSTED, "first");
                finish(call, RV_RESULT_TRUSTED, "second")
            },
        ),
        (
            "finish with wrong ctx",
            "the tool's Plugin misused the tool call: a tool call function was handed a ctx other than the open RV_TOOL_CALL step's",
            0,
            |call| {
                let done = result(RV_RESULT_TRUSTED, rv_str("done"));
                finish_as(call, ptr::null_mut(), &raw const done);
                RV_OK
            },
        ),
        (
            "misaligned result",
            "the tool's Plugin misused the tool call: finish was handed a misaligned result",
            0,
            |call| {
                finish_as(call, ctx(call), ptr::without_provenance(1));
                RV_OK
            },
        ),
        (
            "short result size",
            "the tool's Plugin misused the tool call: the result's size is shorter than RvToolResult",
            0,
            |call| {
                finish_result(
                    call,
                    &RvToolResult {
                        size: 23,
                        ..result(RV_RESULT_TRUSTED, rv_str("done"))
                    },
                );
                RV_OK
            },
        ),
        (
            "result text not utf8",
            "the tool's Plugin misused the tool call: the result's text is not UTF-8",
            0,
            |call| {
                finish_result(
                    call,
                    &result(RV_RESULT_TRUSTED, rv_str_bytes(&[0xff, 0xfe])),
                );
                RV_OK
            },
        ),
        (
            "result text null with nonzero len",
            "the tool's Plugin misused the tool call: the result's text has a NULL pointer and a nonzero length",
            0,
            |call| {
                finish_result(
                    call,
                    &result(
                        RV_RESULT_TRUSTED,
                        RvStr {
                            ptr: ptr::null(),
                            len: 4,
                        },
                    ),
                );
                RV_OK
            },
        ),
        (
            "result text over 16 MiB",
            "the tool's Plugin misused the tool call: the result's text is longer than 16777216 bytes",
            0,
            |call| {
                finish_result(
                    call,
                    &result(
                        RV_RESULT_TRUSTED,
                        RvStr {
                            ptr: "x".as_ptr().cast(),
                            len: 16_777_217,
                        },
                    ),
                );
                RV_OK
            },
        ),
        (
            "load function called during step",
            "the tool's Plugin misused the tool call: a load function was called outside RV_PLUGIN_LOAD",
            0,
            |call| {
                describe_with(ctx(call), "acme-url", "1.0.0");
                RV_OK
            },
        ),
    ];

    for &(label, expected_msg, expected_cancels, step_fn) in cases {
        let pack = made(script_step(step_fn));
        let failure = call_tool(&*pack, "tool", json!({})).expect_err(label);
        assert_eq!(failure.code, ErrorCode::ToolOther, "{label}");
        assert_eq!(failure.message, expected_msg, "{label}");
        let (_, _, cancels, well_formed) = scripted_counts();
        assert_eq!(cancels, expected_cancels, "{label}");
        assert!(well_formed, "{label}");
    }
}

#[test]
fn empty_result_text_post_end_poll_and_late_stashed_ctx_behave_as_specified() {
    let pack = made(script_step(|call| {
        finish_result(
            call,
            &result(
                RV_RESULT_TRUSTED,
                RvStr {
                    ptr: ptr::null(),
                    len: 0,
                },
            ),
        )
    }));
    let output = call_tool(&*pack, "tool", json!({})).expect("the call succeeds");
    assert_eq!(output.text(), "");

    let steps = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&steps);
    let stashed_addr = Arc::new(AtomicUsize::new(0));
    let seen_ctx = Arc::clone(&stashed_addr);
    let pack = made(script_step(move |call| {
        seen.fetch_add(1, Ordering::SeqCst);
        seen_ctx.store(ctx(call).addr(), Ordering::SeqCst);
        finish(call, RV_RESULT_TRUSTED, "done")
    }));
    let call = test_call("tool");
    let mut poller = CallPoller::new(&*pack, &call);
    assert!(poller.poll_ready().is_ok());
    let failure = poller
        .poll_ready()
        .expect_err("second poll after end fails");
    assert_eq!(failure.message, "the tool call was polled after it ended");
    assert_eq!(steps.load(Ordering::SeqCst), 1);

    let stashed = ptr::without_provenance_mut::<c_void>(stashed_addr.load(Ordering::SeqCst));
    let late = result(RV_RESULT_TRUSTED, rv_str("late"));
    // SAFETY: `finish` checks the open session before reading `stashed`.
    let status = unsafe { crate::call::finish(stashed, &raw const late) };
    assert_eq!(status, RV_ERR_MISUSE);
}
