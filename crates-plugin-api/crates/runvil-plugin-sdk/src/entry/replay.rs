//! Restore a recorded tool answer through the Pack's synchronous observer.

use std::mem::size_of;
use std::panic::{self, AssertUnwindSafe};

use runvil_plugin_sys::{
    RV_CALLER_MODEL, RV_CALLER_SCRIPT, RV_ERR_MISUSE, RV_ERR_UNSUPPORTED, RV_MAX_NAME,
    RV_MAX_RESULT, RV_OK, RV_RESULT_BACKEND, RV_RESULT_INVALID_ARGUMENTS, RV_RESULT_OTHER,
    RV_RESULT_TRANSPORT, RV_RESULT_TRUSTED, RV_RESULT_UNTRUSTED, RvCall, RvPackObserveReplayArgs,
    RvStatus, RvStr, RvToolResult,
};

use super::{args, contain, read_str, refuse};
use crate::names::is_valid_name;
use crate::pack::PackRun;
use crate::{Caller, Refusal, ReplayCall, ReplayOutcome, ToolErrorKind};

/// # Safety
/// The Host lends `call`, the arguments, all text and the optional result
/// for this verb only. Any non-null Pack pointer is a live SDK instance.
pub(super) unsafe fn observe(call: *mut RvCall) -> RvStatus {
    // SAFETY: the Host holds this instance live and preparation is exclusive.
    let Some(instance) = (unsafe { (*call).pack_run.cast::<PackRun>().as_ref() }) else {
        return RV_ERR_MISUSE;
    };
    if instance.pending.is_some() {
        return RV_ERR_MISUSE;
    }
    // SAFETY: the contract lends the verb's argument block for this call.
    let args = match unsafe { args::<RvPackObserveReplayArgs>(call) } {
        Ok(args) => args,
        Err(status) => return status,
    };
    // SAFETY: the record borrows its text and result until the call returns.
    let record = match unsafe { decode(args) } {
        Ok(record) => record,
        Err(status) => return status,
    };
    let refusal =
        match panic::catch_unwind(AssertUnwindSafe(|| instance.pack.observe_replay(record))) {
            Ok(Ok(())) => return RV_OK,
            Ok(Err(reason)) => reason,
            Err(payload) => {
                contain(move || drop(payload));
                Refusal::new("the Pack panicked while observing replay")
            }
        };
    // SAFETY: callback and context belong to this call on this thread.
    unsafe { refuse(args.refuse, args.ctx, &refusal) }
}

/// # Safety
/// All non-null pointers in `args`, including those inside the result,
/// remain readable for their stated sizes for the lifetime of `args`.
unsafe fn decode(args: &RvPackObserveReplayArgs) -> Result<ReplayCall<'_>, RvStatus> {
    let caller = match args.caller {
        RV_CALLER_MODEL => Caller::Model,
        RV_CALLER_SCRIPT => Caller::Script,
        _ => return Err(RV_ERR_MISUSE),
    };
    let text = |s: RvStr| {
        if s.len > RV_MAX_RESULT {
            return Err(RV_ERR_MISUSE);
        }
        // SAFETY: only strings borrowed from the record are passed here.
        unsafe { read_str(s) }.ok_or(RV_ERR_MISUSE)
    };
    if args.tool.len > RV_MAX_NAME {
        return Err(RV_ERR_MISUSE);
    }
    let tool = text(args.tool)?;
    if !is_valid_name(tool) {
        return Err(RV_ERR_MISUSE);
    }
    let outcome = if args.result.is_null() {
        ReplayOutcome::Dropped
    } else {
        // SAFETY: a non-null result starts with its readable size field.
        let size = unsafe { args.result.cast::<u32>().read() };
        if (size as usize) < size_of::<RvToolResult>() {
            return Err(RV_ERR_UNSUPPORTED);
        }
        // SAFETY: the size includes all result fields for this contract.
        let result = unsafe { &*args.result };
        let message = text(result.text)?;
        match result.kind {
            RV_RESULT_TRUSTED | RV_RESULT_UNTRUSTED => ReplayOutcome::Success {
                text: message,
                trusted: result.kind == RV_RESULT_TRUSTED,
            },
            kind => ReplayOutcome::Error {
                kind: match kind {
                    RV_RESULT_INVALID_ARGUMENTS => ToolErrorKind::InvalidArguments,
                    RV_RESULT_BACKEND => ToolErrorKind::Backend,
                    RV_RESULT_TRANSPORT => ToolErrorKind::Transport,
                    RV_RESULT_OTHER => ToolErrorKind::Other,
                    _ => return Err(RV_ERR_MISUSE),
                },
                message,
            },
        }
    };
    Ok(ReplayCall {
        tool,
        arguments: text(args.arguments)?,
        caller,
        section: text(args.section)?,
        entry: text(args.entry)?,
        model: text(args.model)?,
        outcome,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entry::{rv_str, size_field};
    use std::{ffi::c_void, ptr};

    unsafe extern "C" fn unused(_: *mut c_void, _: RvStr) -> RvStatus {
        RV_ERR_MISUSE
    }

    #[test]
    fn malformed_records_are_rejected_before_the_pack_is_called() {
        let result = RvToolResult {
            size: size_field::<RvToolResult>(),
            kind: 99,
            text: rv_str("answer"),
        };
        let mut args = RvPackObserveReplayArgs {
            size: size_field::<RvPackObserveReplayArgs>(),
            caller: RV_CALLER_MODEL,
            ctx: ptr::null_mut(),
            tool: rv_str("add"),
            arguments: rv_str("{}"),
            section: rv_str("Test"),
            entry: rv_str(""),
            model: rv_str("{}"),
            result: &raw const result,
            refuse: unused,
        };
        // SAFETY: the test owns the record and result, and borrows only static strings.
        unsafe {
            assert_eq!(decode(&args), Err(RV_ERR_MISUSE));
            let short = RvToolResult {
                kind: RV_RESULT_TRUSTED,
                size: 4,
                ..result
            };
            args.result = &raw const short;
            assert_eq!(decode(&args), Err(RV_ERR_UNSUPPORTED));
            args.result = ptr::null();
            args.caller = 99;
            assert_eq!(decode(&args), Err(RV_ERR_MISUSE));
            args.caller = RV_CALLER_SCRIPT;
            args.arguments = RvStr {
                ptr: ptr::null(),
                len: RV_MAX_RESULT + 1,
            };
            assert_eq!(decode(&args), Err(RV_ERR_MISUSE));
            args.arguments = rv_str("{}");
            args.tool = rv_str("not/a/local/tool");
            assert_eq!(decode(&args), Err(RV_ERR_MISUSE));
        }
    }
}
