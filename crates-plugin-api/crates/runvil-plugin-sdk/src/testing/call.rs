//! The function a fake Host's `RvToolCallArgs` carries to end a call,
//! `finish`, and how the Harness judges what a step did.

use std::ffi::c_void;

use runvil_plugin_sys::{
    RV_MAX_RESULT, RV_MAX_TOOL_JSON, RV_MAX_TOOL_TEXT, RV_OK, RV_PENDING, RV_RESULT_BACKEND,
    RV_RESULT_INVALID_ARGUMENTS, RV_RESULT_OTHER, RV_RESULT_TRANSPORT, RV_RESULT_TRUSTED,
    RV_RESULT_UNTRUSTED, RvStatus, RvStr, RvToolResult,
};

use super::file::FINISH_AFTER_REQUEST;
use super::session::{Field, Session, Shape, TOOL_CALL, answer, field, shape};
use super::{Failure, ToolResult};
use crate::{PermissionRequest, ToolError, ToolErrorKind, ToolOutput};

const RESULT: Shape = shape!("finish", "result", "RvToolResult");
const TEXT: Field = field!("the result's text", 16_777_216, RV_MAX_RESULT);
const OUTPUT: Field = field!("the emitted text", 65536, RV_MAX_TOOL_TEXT);
const QUESTION: Field = field!("the permission request", 262_144, RV_MAX_TOOL_JSON);

/// # Safety
/// The Plugin lends readable text for the duration of this callback.
pub(super) unsafe extern "C" fn emit(ctx: *mut c_void, text: RvStr) -> RvStatus {
    answer(ctx, &TOOL_CALL, |session| {
        if session.result.is_some() {
            return Err("a step called emit after it called finish");
        }
        // SAFETY: the Plugin lends the string for this call.
        let text = unsafe { OUTPUT.read(text) }?;
        if session.output.len() + text.len() > RV_MAX_TOOL_TEXT {
            return Err("a step emitted more than 65536 bytes");
        }
        session.output.push_str(&text);
        Ok(RV_OK)
    })
}

/// # Safety
/// The Plugin lends readable JSON for the duration of this callback.
pub(super) unsafe extern "C" fn request_permission(ctx: *mut c_void, json: RvStr) -> RvStatus {
    answer(ctx, &TOOL_CALL, |session| {
        if session.result.is_some() {
            return Err("a step made a permission request after it called finish");
        }
        if session.request.is_some() || session.permission.is_some() {
            return Err("a step made a permission request after another request");
        }
        // SAFETY: the Plugin lends the string for this call.
        let json = unsafe { QUESTION.read(json) }?;
        // Serde also accepts a sequence for a struct. Require an object.
        let request = serde_json::from_str::<PermissionRequest>(&json)
            .ok()
            .filter(|r| json.trim_start().starts_with('{') && r.valid())
            .ok_or("invalid permission request")?;
        session.permission = Some(request);
        Ok(RV_OK)
    })
}

/// Records the result a step ends its call with, validated; returns
/// `RV_OK` or `RV_ERR_MISUSE`.
pub(super) unsafe extern "C" fn finish(ctx: *mut c_void, result: *const RvToolResult) -> RvStatus {
    answer(ctx, &TOOL_CALL, |session| {
        if session.result.is_some() {
            return Err("finish was called twice");
        }
        if session.request.is_some() {
            return Err(FINISH_AFTER_REQUEST);
        }
        if session.permission.is_some() {
            return Err("a step called finish after it made a permission request");
        }
        // SAFETY: the contract makes `result` point at a readable
        // `RvToolResult` during this call.
        let result = unsafe { RESULT.read(result) }?;
        let failure = match result.kind {
            RV_RESULT_UNTRUSTED | RV_RESULT_TRUSTED => None,
            RV_RESULT_INVALID_ARGUMENTS => Some(ToolErrorKind::InvalidArguments),
            RV_RESULT_BACKEND => Some(ToolErrorKind::Backend),
            RV_RESULT_TRANSPORT => Some(ToolErrorKind::Transport),
            RV_RESULT_OTHER => Some(ToolErrorKind::Other),
            _ => return Err("the result's kind is not one of the RV_RESULT constants"),
        };
        // SAFETY: the contract makes the text valid for its length.
        let text = unsafe { TEXT.read(result.text) }?;
        session.result = Some(match failure {
            Some(kind) => Err(ToolError::new(kind, text)),
            None if result.kind == RV_RESULT_TRUSTED => Ok(ToolOutput::trusted(text)),
            None => Ok(ToolOutput::untrusted(text)),
        });
        Ok(RV_OK)
    })
}

/// What the Harness makes of a step that returned `status`: `None` for a
/// call that the step parked, its result once it ended, or why the
/// call failed, checked in the Harness's order: a misuse, then a result
/// beside `RV_PENDING`, then a status other than `RV_OK`, then no result.
pub(super) fn judge(
    status: RvStatus,
    session: &mut Session,
) -> Result<Option<ToolResult>, Failure> {
    if let Some(misuse) = session.misuse.take() {
        return Err(Failure::Misused(misuse));
    }
    match (status, session.result.take()) {
        (RV_PENDING, None) => Ok(None),
        (RV_PENDING, Some(_)) => Err(Failure::Misused(
            "a step called finish and then returned RV_PENDING",
        )),
        (RV_OK, Some(result)) => Ok(Some(result)),
        (RV_OK, None) => Err(Failure::Unfinished),
        (status, _) => Err(Failure::Status(status)),
    }
}

#[cfg(test)]
mod tests {
    //! The rules of a tool call's steps, through a raw entry point that
    //! breaks one of them at a time, and when a call is due its next
    //! step.

    use std::time::Duration;

    use runvil_plugin_sys::{RV_CALLER_MODEL, RV_CALLER_SCRIPT, RV_ERR_UNSUPPORTED};

    use crate::testing::fixture::{self, ANSWERS, Breach, CANCELS, LENT, ORIGIN, WAKER};
    use crate::testing::{Failure, Files};
    use crate::{Caller, ToolError, ToolErrorKind, ToolOutput};

    use crate::entry::rv_str;
    use crate::testing::{
        file,
        session::{self, Verb},
    };
    use runvil_plugin_sys::{RV_ERR_MISUSE, RV_MAX_TOOL_JSON, RV_MAX_TOOL_TEXT, RV_OK};

    const VALID: &str = r#"{"action":"files.read","target":"a","details":[]}"#;

    #[test]
    fn review_requires_one_complete_bounded_object() {
        for invalid in [
            "",
            r#"["read","a",[]]"#,
            r#"{"action":"read","target":"a"}"#,
            r#"{"action":"read","target":"a","details":[],"extra":true}"#,
            r#"{"action":"read","target":"a","target":"b","details":[]}"#,
            r#"{"action":"Read","target":"a","details":[]}"#,
            r#"{"action":"read","target":" ","details":[]}"#,
            r#"{"action":"read","target":"a","details":[[" ","x"]]}"#,
            r#"{"action":"read","target":"a","details":[["label",1]]}"#,
            &format!("{VALID}{}", " ".repeat(RV_MAX_TOOL_JSON)),
        ] {
            let (status, step) = session::open(Verb::ToolCall, |ctx| {
                // SAFETY: the text is live throughout this step.
                unsafe { super::request_permission(ctx, rv_str(invalid)) }
            });
            assert_eq!(status, RV_ERR_MISUSE);
            assert!(step.permission.is_none());
        }
    }

    #[test]
    fn permission_and_file_requests_share_one_slot() {
        for first in 0..3 {
            let (status, step) = session::open(Verb::ToolCall, |ctx| {
                // SAFETY: these literals remain live throughout the callbacks.
                unsafe {
                    if first == 0 {
                        assert_eq!(file::file_stat(ctx, rv_str("a")), RV_OK);
                    } else {
                        assert_eq!(super::request_permission(ctx, rv_str(VALID)), RV_OK);
                    }
                    if first == 1 {
                        file::file_stat(ctx, rv_str("a"))
                    } else {
                        super::request_permission(ctx, rv_str(VALID))
                    }
                }
            });
            assert_eq!(status, RV_ERR_MISUSE);
            assert!(step.misuse.is_some());
        }
    }

    #[test]
    fn previews_share_a_step_budget() {
        let full = "a".repeat(RV_MAX_TOOL_TEXT);
        let (status, step) = session::open(Verb::ToolCall, |ctx| {
            // SAFETY: both strings remain live during the callbacks.
            unsafe {
                assert_eq!(super::emit(ctx, rv_str(&full)), RV_OK);
                super::emit(ctx, rv_str("x"))
            }
        });
        assert_eq!(status, RV_ERR_MISUSE);
        assert_eq!(step.output, full);
    }

    #[test]
    fn a_call_that_follows_the_contract_ends_with_its_result_and_no_cancel() {
        let loaded = fixture::load(Breach::None).unwrap();
        let pack = loaded.new_pack("acme/fixture").unwrap();
        assert_eq!(
            pack.call("tool", "{}"),
            Ok(Ok(ToolOutput::untrusted("tool {}")))
        );
        assert_eq!(CANCELS.get(), 0);
    }

    #[test]
    fn each_result_kind_reads_back_as_its_output_or_failure() {
        let loaded = fixture::load(Breach::None).unwrap();
        let pack = loaded.new_pack("acme/fixture").unwrap();
        assert_eq!(
            pack.call("tool", "1"),
            Ok(Ok(ToolOutput::trusted("tool 1")))
        );
        for (arguments, kind) in [
            ("2", ToolErrorKind::InvalidArguments),
            ("3", ToolErrorKind::Backend),
            ("4", ToolErrorKind::Transport),
            ("5", ToolErrorKind::Other),
        ] {
            assert_eq!(
                pack.call("tool", arguments),
                Ok(Err(ToolError::new(kind, format!("tool {arguments}")))),
                "{arguments}"
            );
        }
    }

    #[test]
    fn a_pending_call_gets_more_steps_with_the_state_its_last_step_left() {
        let loaded = fixture::load(Breach::None).unwrap();
        let pack = loaded.new_pack("acme/fixture").unwrap();
        let mut call = pack.start("other", "{}");
        assert_eq!(call.step(), Ok(None));
        assert_eq!(call.step(), Ok(None));
        assert_eq!(
            call.step(),
            Ok(Some(Ok(ToolOutput::untrusted("other after 2 steps"))))
        );
        drop(call);
        assert_eq!(CANCELS.get(), 0, "a call that ended gets no cancel");
    }

    #[test]
    fn a_file_request_is_answered_in_the_step_after_it() {
        let loaded = fixture::load(Breach::None).unwrap();
        let files = Files::new().file("/notes/a.md", "hello");
        let pack = loaded.new_pack("acme/fixture").unwrap().with_files(files);
        let mut call = pack.start("asks", "/notes/a.md");
        assert_eq!(call.step(), Ok(None));
        assert_eq!(ANSWERS.get(), 0, "the first step follows no request");
        assert_eq!(call.step(), Ok(Some(Ok(ToolOutput::untrusted("hello")))));
        assert_eq!(ANSWERS.get(), 1);
        assert_eq!(CANCELS.get(), 0);
    }

    #[test]
    fn a_failed_operation_is_answered_with_its_error_and_the_call_goes_on() {
        let loaded = fixture::load(Breach::None).unwrap();
        let pack = loaded.new_pack("acme/fixture").unwrap();
        assert_eq!(
            pack.call("asks", "/absent"),
            Ok(Ok(ToolOutput::untrusted("1: not found: /absent")))
        );
    }

    #[test]
    fn a_step_that_follows_no_request_is_lent_no_answer() {
        let loaded = fixture::load(Breach::None).unwrap();
        let pack = loaded.new_pack("acme/fixture").unwrap();
        assert_eq!(
            pack.call("other", "{}"),
            Ok(Ok(ToolOutput::untrusted("other after 2 steps")))
        );
        assert_eq!(ANSWERS.get(), 0);
    }

    #[test]
    fn an_abandoned_pending_call_is_canceled_once_and_an_unsent_one_never() {
        let loaded = fixture::load(Breach::None).unwrap();
        let pack = loaded.new_pack("acme/fixture").unwrap();
        drop(pack.start("other", "{}"));
        assert_eq!(CANCELS.get(), 0, "no step was sent, so nothing is canceled");

        let mut call = pack.start("other", "{}");
        assert_eq!(call.step(), Ok(None));
        drop(call);
        assert_eq!(CANCELS.get(), 1);
    }

    #[test]
    fn each_breach_of_a_step_fails_the_call() {
        for (breach, failure, cancels) in [
            (
                Breach::FinishCtx,
                Failure::Misused(
                    "a tool call function was handed a ctx other than the open RV_TOOL_CALL step's",
                ),
                0,
            ),
            (
                Breach::FinishTwice,
                Failure::Misused("finish was called twice"),
                0,
            ),
            (
                Breach::Kind,
                Failure::Misused("the result's kind is not one of the RV_RESULT constants"),
                0,
            ),
            (Breach::NoFinish, Failure::Unfinished, 0),
            (Breach::CallStatus, Failure::Status(RV_ERR_UNSUPPORTED), 0),
            (
                Breach::FinishThenPending,
                Failure::Misused("a step called finish and then returned RV_PENDING"),
                1,
            ),
            (
                Breach::MisuseThenPending,
                Failure::Misused("finish was handed a NULL result"),
                1,
            ),
            (
                Breach::RequestTwice,
                Failure::Misused("a step made a second file request"),
                1,
            ),
            (
                Breach::RequestThenFinish,
                Failure::Misused("a step called finish after it made a file request"),
                0,
            ),
            (
                Breach::FinishThenRequest,
                Failure::Misused("a step made a file request after it called finish"),
                0,
            ),
        ] {
            let loaded = fixture::load(breach).unwrap();
            let pack = loaded.new_pack("acme/fixture").unwrap();
            assert_eq!(pack.call("tool", "{}"), Err(failure), "{breach:?}");
            assert_eq!(
                CANCELS.get(),
                cancels,
                "{breach:?}: a failed call whose last step returned RV_PENDING is canceled"
            );
            CANCELS.set(0);
        }
    }

    #[test]
    fn a_step_that_wakes_its_call_makes_the_next_step_due_at_once() {
        let loaded = fixture::load(Breach::None).unwrap();
        let pack = loaded.new_pack("acme/fixture").unwrap();
        let mut call = pack.start("other", "{}");
        assert_eq!(call.step(), Ok(None));
        assert!(call.is_woken(), "the step woke its call on this thread");
        call.wait();
    }

    #[test]
    fn a_parked_call_is_due_one_step_for_the_wakes_since_its_last_step_began() {
        let loaded = fixture::load(Breach::None).unwrap();
        let pack = loaded.new_pack("acme/fixture").unwrap();
        let mut call = pack.start("parks", "{}");
        assert_eq!(call.step(), Ok(None));
        assert!(!call.is_woken(), "the step woke nothing");
        fixture::wake_kept();
        fixture::wake_kept();
        call.wait();
        // The step the wakes asked for answers both, and wakes nothing.
        assert_eq!(call.step(), Ok(None));
        assert!(!call.is_woken(), "wakes do not add up");
        fixture::wake_kept();
        call.wait();
        assert_eq!(
            call.step(),
            Ok(Some(Ok(ToolOutput::untrusted("parks after 2 steps"))))
        );
    }

    #[test]
    fn a_call_is_due_a_step_without_a_wake_at_its_start_and_after_a_file_request() {
        let loaded = fixture::load(Breach::None).unwrap();
        let files = Files::new().file("/notes/a.md", "hello");
        let pack = loaded.new_pack("acme/fixture").unwrap().with_files(files);
        let mut call = pack.start("asks", "/notes/a.md");
        call.wait();
        assert_eq!(call.step(), Ok(None));
        assert!(!call.is_woken(), "the step made a request and woke nothing");
        call.wait();
        assert_eq!(call.step(), Ok(Some(Ok(ToolOutput::untrusted("hello")))));
    }

    #[test]
    #[should_panic(
        expected = "the call of the tool parks was not woken within 10ms: its last step returned RV_PENDING with no file request, so its next step is due only after the Plugin wakes the call"
    )]
    fn a_parked_call_that_nothing_wakes_fails_its_wait_with_a_sentence() {
        let loaded = fixture::load(Breach::None).unwrap();
        let pack = loaded.new_pack("acme/fixture").unwrap();
        let mut call = pack.start("parks", "{}");
        assert_eq!(call.step(), Ok(None));
        call.wait_for(Duration::from_millis(10));
    }

    #[test]
    #[should_panic(expected = "the call has ended and waits for no step")]
    fn waiting_for_a_call_that_ended_is_the_tests_own_fault() {
        let loaded = fixture::load(Breach::None).unwrap();
        let pack = loaded.new_pack("acme/fixture").unwrap();
        let mut call = pack.start("tool", "{}");
        let _result = call.step();
        call.wait();
    }

    #[test]
    fn a_wake_inside_a_cancel_is_noted_and_blocks_nothing() {
        let loaded = fixture::load(Breach::None).unwrap();
        let pack = loaded.new_pack("acme/fixture").unwrap();
        let mut call = pack.start("parks", "{}");
        assert_eq!(call.step(), Ok(None));
        assert!(!call.is_woken());
        // The fixture wakes the call inside `RV_TOOL_CANCEL`, on this
        // thread, as a destructor of a Plugin does.
        drop(call);
        assert_eq!(CANCELS.get(), 1);
        let wakers = loaded.wakers.borrow();
        assert!(wakers[0].wait(Duration::ZERO), "the wake was noted");
    }

    #[test]
    fn a_wake_after_its_call_ended_reaches_live_memory_and_no_other_call() {
        let loaded = fixture::load(Breach::None).unwrap();
        let pack = loaded.new_pack("acme/fixture").unwrap();
        assert_eq!(
            pack.call("other", "{}"),
            Ok(Ok(ToolOutput::untrusted("other after 2 steps")))
        );
        let late = WAKER.get().expect("the fixture kept the call's waker");
        let mut parked = pack.start("parks", "{}");
        assert_eq!(parked.step(), Ok(None));
        // SAFETY: the fake Host keeps the waker of a call that ended
        // valid until the Plugin is unloaded.
        unsafe { (late.wake)(late.ctx) };
        assert!(!parked.is_woken(), "the late wake is not this call's");
        drop(parked);
        drop(pack);
        // SAFETY: as above; the Pack instance is deleted, and the Plugin
        // is still loaded.
        unsafe { (late.wake)(late.ctx) };
        let wakers = loaded.wakers.borrow();
        assert_eq!(wakers.len(), 2, "each call's waker is kept");
        assert!(
            wakers[0].wait(Duration::ZERO),
            "the late wake reached what its own call's waker points at"
        );
    }

    #[test]
    fn every_step_of_a_call_is_lent_the_same_resources_and_the_same_waker() {
        let loaded = fixture::load(Breach::None).unwrap();
        let pack = loaded.new_pack("acme/fixture").unwrap();
        assert!(pack.call("tool", "{}").is_ok());
        let by_default = LENT.take();
        assert_eq!(by_default.len(), 1);
        assert_eq!(by_default[0].0, "{}");

        let pack = pack.with_resources(r#"{"acme/key":1}"#);
        assert!(pack.call("other", "{}").is_ok());
        let lent = LENT.take();
        assert_eq!(lent.len(), 3, "one for each step");
        for (resources, waker) in &lent {
            assert_eq!(resources, r#"{"acme/key":1}"#);
            assert_eq!(*waker, lent[0].1);
        }
        assert_ne!(lent[0].1, by_default[0].1, "each call has its own waker");
    }

    #[test]
    #[should_panic(expected = "the Pack instance has no tool named absent")]
    fn calling_a_tool_the_instance_never_added_is_the_tests_own_fault() {
        let loaded = fixture::load(Breach::None).unwrap();
        let pack = loaded.new_pack("acme/fixture").unwrap();
        let _call = pack.start("absent", "{}");
    }

    #[test]
    #[should_panic(expected = "the call has ended and takes no more steps")]
    fn stepping_a_call_that_ended_is_the_tests_own_fault() {
        let loaded = fixture::load(Breach::None).unwrap();
        let pack = loaded.new_pack("acme/fixture").unwrap();
        let mut call = pack.start("tool", "{}");
        let _result = call.step();
        let _again = call.step();
    }

    #[test]
    fn every_step_of_a_call_is_lent_its_caller_section_entry_and_model() {
        let loaded = fixture::load(Breach::None).unwrap();
        let pack = loaded.new_pack("acme/fixture").unwrap();
        let _ = ORIGIN.take();
        assert!(pack.call("tool", "{}").is_ok());
        assert_eq!(
            ORIGIN.take(),
            vec![(
                RV_CALLER_MODEL,
                "Test".to_owned(),
                "0.0".to_owned(),
                String::new()
            )]
        );

        let result = pack
            .start("other", "{}")
            .with_caller(Caller::Model)
            .with_section("Ask")
            .with_entry("0.2")
            .with_model(r#"{"name":"m"}"#)
            .run();
        assert_eq!(result, Ok(Ok(ToolOutput::untrusted("other after 2 steps"))));
        let origin = ORIGIN.take();
        assert_eq!(origin.len(), 3, "one for each step");
        for step_origin in origin {
            assert_eq!(
                step_origin,
                (
                    RV_CALLER_MODEL,
                    "Ask".to_owned(),
                    "0.2".to_owned(),
                    r#"{"name":"m"}"#.to_owned(),
                )
            );
        }

        let script_result = pack
            .start("tool", "{}")
            .with_caller(Caller::Script)
            .with_section("Only")
            .with_entry("0.1")
            .run();
        assert_eq!(script_result, Ok(Ok(ToolOutput::untrusted("tool {}"))));
        assert_eq!(
            ORIGIN.take(),
            vec![(
                RV_CALLER_SCRIPT,
                "Only".to_owned(),
                "0.1".to_owned(),
                String::new()
            )]
        );
    }

    #[test]
    fn run_waits_for_a_pending_call_before_sending_its_next_step() {
        let loaded = fixture::load(Breach::None).unwrap();
        let pack = loaded.new_pack("acme/fixture").unwrap();
        let mut call = pack.start("other", "{}");
        assert_eq!(call.step(), Ok(None));
        assert_eq!(
            call.run(),
            Ok(Ok(ToolOutput::untrusted("other after 2 steps")))
        );
    }

    #[test]
    #[should_panic(expected = "a script call has no model: {\"name\":\"m\"}")]
    fn a_script_call_with_a_model_is_the_tests_own_fault() {
        let loaded = fixture::load(Breach::None).unwrap();
        let pack = loaded.new_pack("acme/fixture").unwrap();
        let _result = pack
            .start("tool", "{}")
            .with_caller(Caller::Script)
            .with_model(r#"{"name":"m"}"#)
            .step();
    }

    #[test]
    #[should_panic(expected = "the model must be a JSON object or empty: [1]")]
    fn a_model_that_is_not_an_object_is_the_tests_own_fault() {
        let loaded = fixture::load(Breach::None).unwrap();
        let pack = loaded.new_pack("acme/fixture").unwrap();
        let _call = pack.start("tool", "{}").with_model("[1]");
    }

    #[test]
    #[should_panic(expected = "the call's origin and model are fixed before its first step")]
    fn setting_a_calls_origin_after_a_step_is_the_tests_own_fault() {
        let loaded = fixture::load(Breach::None).unwrap();
        let pack = loaded.new_pack("acme/fixture").unwrap();
        let mut call = pack.start("other", "{}");
        assert_eq!(call.step(), Ok(None));
        let _call = call.with_caller(Caller::Script);
    }
}
