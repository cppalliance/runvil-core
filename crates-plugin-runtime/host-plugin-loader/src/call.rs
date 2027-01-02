//! One tool call of a Pack instance that a Plugin's entry point made: the
//! future that sends its RV_TOOL_CALL steps, asks the call's files for
//! each request a step makes, and parks the call when a step waits on
//! something else, the [`Parked`] slot and [`Slots`] pool that back each
//! call's `RvWaker`, [`wake`], the function in an `RvToolCallArgs` that
//! ends the call, and the sender of RV_TOOL_CANCEL.

use std::ffi::c_void;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, Waker};
use std::{mem, panic, ptr};

use runvil_plugin::{PermissionRequest, ToolContext, VfsError, VfsOutcome};
use runvil_plugin_sys::{
    RV_CALLER_MODEL, RV_CALLER_SCRIPT, RV_MAX_RESULT, RV_MAX_TOOL_JSON, RV_MAX_TOOL_TEXT, RV_OK,
    RV_PENDING, RV_PERMISSION_ALLOW_ONCE, RV_PERMISSION_DENY, RV_PERMISSION_NONE,
    RV_RESULT_BACKEND, RV_RESULT_INVALID_ARGUMENTS, RV_RESULT_OTHER, RV_RESULT_TRANSPORT,
    RV_RESULT_TRUSTED, RV_RESULT_UNTRUSTED, RV_TOOL_CALL, RV_TOOL_CANCEL, RvCall, RvCaller,
    RvStatus, RvStr, RvToolCallArgs, RvToolResult, RvWaker,
};
use runvil_types::{BoxFuture, Error, ErrorCode, ToolCaller, ToolOutput};
use serde_json::Value;

use crate::file::{
    Answer, FINISH_AFTER_REQUEST, Wanted, file_bytes, file_flag, file_pair, file_path, file_read,
};
use crate::pack::{PackHandle, model_text};
use crate::session::{self, Field, Shape, answer, field, rv_str, shape, size_field};

#[cfg(test)]
#[path = "call-tests.rs"]
mod tests;

#[cfg(test)]
#[path = "call-tests-park.rs"]
mod park_tests;

const RESULT: Shape = shape!("finish", "result", "RvToolResult");
const TEXT: Field = field!("the result's text", 16_777_216, RV_MAX_RESULT);

/// Locks `mutex`, opening a poisoned lock because neither `Parked` nor
/// `Slots` holds data that a panic can leave half-written.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What the `ctx` of one tool call's waker points at: whether the Plugin
/// woke the call since its last step began, and otherwise the task to
/// wake when it does.
///
/// A Plugin may call `wake` on any thread and at any time until it is
/// unloaded: on the loader's own thread inside a step or inside
/// RV_TOOL_CANCEL, on a thread of its own, and after the call has ended.
/// So no method here holds the slot's lock across a call out of this
/// module. To clone, wake, or drop a `Waker` runs the Host's code, so a
/// method clones one before it takes the lock, moves plain data under
/// the lock, and lets go of the lock before it wakes or drops one.
#[derive(Default)]
pub(crate) struct Parked {
    state: Mutex<State>,
}

/// What one slot holds.
#[derive(Default)]
enum State {
    /// No wake has come since the call's last step began, and no task
    /// waits for one.
    #[default]
    Quiet,
    /// No wake has come since the call's last step began, and the call is
    /// parked: this wakes its task.
    Waiting(Waker),
    /// The Plugin woke the call since its last step began.
    Woken,
}

impl Parked {
    /// The contract's waker over this slot, the same one each time. Its
    /// `ctx` points at the slot, so it is valid for as long as the
    /// [`Slots`] that made the slot live.
    pub(crate) fn waker(self: &Arc<Self>) -> RvWaker {
        RvWaker {
            ctx: Arc::as_ptr(self).cast_mut().cast(),
            wake,
        }
    }

    /// Forgets every wake so far, and the task that waited for one. A
    /// step that begins calls it before the entry point is called: that
    /// step is the one the wakes so far asked for, and a wake from here
    /// on asks for the step after it.
    pub(crate) fn clear(&self) {
        let before = {
            let mut state = lock(&self.state);
            mem::take(&mut *state)
        };
        // The lock is let go by now.
        drop(before);
    }

    /// Parks the call for `task`: keeps `task` to wake at the next wake,
    /// unless a wake came since the call's last step began. Returns
    /// whether one came, and the caller then wakes `task` itself.
    ///
    /// The check and the keeping are one act under the slot's lock. So a
    /// wake that lands between a step's return and this call is not
    /// lost: it came first and is reported here, or it comes after and
    /// wakes `task`.
    pub(crate) fn park(&self, task: &Waker) -> bool {
        let fresh = State::Waiting(task.clone());
        let (woken, spare) = {
            let mut state = lock(&self.state);
            if matches!(*state, State::Woken) {
                (true, fresh)
            } else {
                (false, mem::replace(&mut *state, fresh))
            }
        };
        // The lock is let go by now.
        drop(spare);
        woken
    }

    /// Notes a wake, and wakes the task of a call that is parked here.
    fn note(&self) {
        let before = {
            let mut state = lock(&self.state);
            mem::replace(&mut *state, State::Woken)
        };
        // The lock is let go by now.
        if let State::Waiting(task) = before {
            task.wake();
        }
    }
}

/// The `wake` of every `RvWaker` the loader hands a Plugin. The Plugin
/// may call it on any thread, any number of times, from the first step
/// of the waker's call until its RV_PLUGIN_UNLOAD returns.
///
/// It notes the wake in the slot behind `ctx` and wakes the task of a
/// call that is parked there. It calls nothing of the Plugin's, and it
/// holds no lock while it wakes that task, so it does not block. It
/// never unwinds into the Plugin: the slot's lock is opened even when it
/// is poisoned, and a panic in the task's waker ends here. A NULL `ctx`
/// names no slot and wakes nothing.
///
/// # Safety
/// `ctx` is NULL, or the `ctx` of an `RvWaker` that [`Parked::waker`]
/// made for a Plugin whose RV_PLUGIN_UNLOAD has not returned.
unsafe extern "C" fn wake(ctx: *mut c_void) {
    // SAFETY: the caller passes NULL or the `ctx` of a waker that
    // `Parked::waker` made, which points at a slot inside an `Arc` that
    // the `Slots` of the waker's Plugin hold. The `Plugin` frees its
    // `Slots` only after its RV_PLUGIN_UNLOAD has returned, and the
    // caller makes no wake after that, so the slot is alive. Every use
    // of a slot is through a shared reference, so this one may be made
    // on any thread.
    let Some(slot) = (unsafe { ctx.cast::<Parked>().as_ref() }) else {
        return;
    };
    // The task's waker is the Host's own code. A panic in it ends here,
    // because an unwind must not cross into the Plugin.
    let _panicked = panic::catch_unwind(|| slot.note());
}

/// The slots of one Plugin's tool calls. It keeps every slot it ever
/// made for as long as it lives, and the `Plugin` that owns it drops it
/// only after RV_PLUGIN_UNLOAD has returned. So the `ctx` of every waker
/// the Plugin was handed points at live memory until then, however long
/// ago the waker's call ended.
///
/// A call takes a slot when it starts and gives it back when it ends, so
/// there are as many slots as calls were ever in flight at once. A wake
/// meant for a call that ended reaches the slot that call held, which is
/// free or held by a later call. It costs that later call one step it
/// did not need, and no more.
#[derive(Default)]
pub(crate) struct Slots {
    pool: Mutex<Pool>,
}

/// The slots of one [`Slots`].
#[derive(Default)]
struct Pool {
    /// Every slot made so far. No slot ever leaves it.
    made: Vec<Arc<Parked>>,
    /// The slots that no call holds now.
    free: Vec<Arc<Parked>>,
}

impl Slots {
    /// A slot for a call that starts: one that no call holds, or a new
    /// one when every slot is held. It starts clean, whatever wake came
    /// for the call that held it last.
    pub(crate) fn take(&self) -> Arc<Parked> {
        let slot = {
            let mut pool = lock(&self.pool);
            if let Some(free) = pool.free.pop() {
                free
            } else {
                let made = Arc::new(Parked::default());
                pool.made.push(Arc::clone(&made));
                made
            }
        };
        // The pool's lock is let go by now.
        slot.clear();
        slot
    }

    /// Takes `slot` back from the call that held it, once for each
    /// [`take`](Slots::take), when that call has ended. The task of that
    /// call is forgotten, so a late wake wakes no task of a call that
    /// ended.
    pub(crate) fn give_back(&self, slot: &Arc<Parked>) {
        slot.clear();
        let free = Arc::clone(slot);
        lock(&self.pool).free.push(free);
    }

    /// How many slots were made so far, held or free.
    #[cfg(test)]
    fn made(&self) -> usize {
        lock(&self.pool).made.len()
    }
}

/// Lifecycle phase of a tool call in [`Steps`].
enum Phase<'a> {
    /// Ready to send the next `RV_TOOL_CALL` step (`pending` records whether
    /// the last step returned `RV_PENDING`; `answer` is lent if the last step
    /// made a file request whose outcome has arrived).
    Next {
        pending: bool,
        answer: Option<Answer>,
    },
    /// Waiting on a file operation requested by a step that returned
    /// `RV_PENDING`.
    Asking {
        wanted: Wanted,
        outcome: BoxFuture<'a, Result<VfsOutcome, VfsError>>,
    },
    /// The sole reply channel for this question. Dropping it cancels review.
    Reviewing(BoxFuture<'a, Result<(), Error>>),
    /// The call has finished or been canceled.
    Ended,
}

/// One tool call in flight. A poll sends at most one RV_TOOL_CALL step.
///
/// When a step made a file request, the future asks the call's files for
/// it and then waits for the outcome without waking itself: the files
/// wake its task when the outcome is there, and the poll after that
/// sends the step that is lent the answer. No step is sent before then,
/// whatever wakes the task.
///
/// A step that returns RV_PENDING with no request parks the call. The
/// future stays pending and wakes nothing, and the Plugin wakes its task
/// through the waker that every step is lent. A wake that came since
/// the step began is seen as the call parks, and the task is then woken
/// at once. A poll that no wake asked for still sends a step.
///
/// Dropping the future while its last step returned RV_PENDING sends
/// RV_TOOL_CANCEL, so the Plugin frees the call's state.
///
/// It borrows the Pack instance, so the instance is deleted only after
/// every one of its calls has ended.
pub(crate) struct Steps<'a> {
    pack: &'a PackHandle,
    context: ToolContext<'a>,
    /// Who asked for the call: `RV_CALLER_MODEL` or `RV_CALLER_SCRIPT`.
    caller: RvCaller,
    /// The tool's name within its Pack.
    tool: &'a str,
    /// The JSON text of the call's arguments.
    arguments: String,
    /// The name of the section that made the call.
    section: &'a str,
    /// The section entry (`sys.id`) that made the call, or `""` when
    /// none is named.
    entry: &'a str,
    /// The JSON text describing the model of the round that asked for
    /// the call, or `""` when no model is named or `caller` is
    /// `RV_CALLER_SCRIPT`.
    model: String,
    /// The JSON text of the Host's resources as they were when the call
    /// started, which every step is lent.
    resources: String,
    /// The slot that the `ctx` of the call's waker points at, one of the
    /// slots of the call's Plugin. The call holds it from its start
    /// until it ends, and every step is lent the waker over it.
    parked: Arc<Parked>,
    /// What the last step left in `call->tool_call`, which the loader
    /// passes back and never reads through.
    state: *mut c_void,
    phase: Phase<'a>,
}

// SAFETY: the `# Threads and lifetime` section of `runvil-plugin-sys` lets
// the steps of one tool call, and its RV_TOOL_CANCEL, come on different
// threads, and the loader never reads through `state`. Every other field
// is `Send`, which the assertion below checks for the borrows, the
// slot of the call's waker, and the phase.
unsafe impl Send for Steps<'_> {}

const _: () = {
    const fn is_send<T: Send>() {}
    is_send::<(&PackHandle, ToolContext<'_>, &str, Arc<Parked>, Phase<'_>)>();
};

impl<'a> Steps<'a> {
    /// A call on `pack` with `cx` and `arguments`. The call starts here:
    /// the Host's resources are read once, as they are now, and the call
    /// takes a slot for its waker. Nothing is sent until the first poll.
    pub(crate) fn new(
        pack: &'a PackHandle,
        cx: ToolContext<'a>,
        arguments: &Value,
    ) -> Result<Steps<'a>, Error> {
        // The text is built before the slot is taken. Reading a resource
        // runs the Host's code, which may panic, and a call that never
        // comes to be gives no slot back.
        let resources = match cx.resources() {
            Some(text) => text.to_owned(),
            None => crate::plugin::read_resources(&pack.run.resources)?,
        };
        let origin = cx.origin();
        let (caller, model) = match origin.caller() {
            ToolCaller::Script => (RV_CALLER_SCRIPT, String::new()),
            _ => (
                RV_CALLER_MODEL,
                cx.model().map(model_text).unwrap_or_default(),
            ),
        };
        Ok(Steps {
            pack,
            caller,
            tool: cx.tool().name(),
            context: cx,
            arguments: arguments.to_string(),
            section: &origin.section,
            entry: origin.entry.as_deref().unwrap_or(""),
            model,
            resources,
            parked: pack.run.plugin().slots.take(),
            state: ptr::null_mut(),
            phase: Phase::Next {
                pending: false,
                answer: None,
            },
        })
    }

    /// Ends the call, the first time it is called: sends RV_TOOL_CANCEL
    /// when `cancel` is true (the call's last step returned RV_PENDING),
    /// so the Plugin frees the state it still holds, and then gives the
    /// slot of the call's waker back to the call's Plugin. The slot goes
    /// back last, after the last step or the cancel has returned, so no
    /// later call holds it while this call still runs in the Plugin.
    fn end(&mut self, cancel: bool) {
        if matches!(self.phase, Phase::Ended) {
            return;
        }
        self.phase = Phase::Ended;
        if cancel {
            // The task that parked the call is forgotten first, so a
            // wake the Plugin makes as it frees the call's state wakes
            // no task. No lock is held during the cancel, because a
            // Plugin wakes from destructors on this thread.
            self.parked.clear();
            let mut call = RvCall {
                tool_call: self.state,
                ..self.pack.new_call(RV_TOOL_CANCEL)
            };
            // SAFETY: the call's last step returned RV_PENDING and no
            // step runs, so this is the one cancel the contract allows
            // it.
            let _status = session::closed(|| unsafe { self.pack.send(&mut call) });
        }
        self.pack.run.plugin().slots.give_back(&self.parked);
    }
}

impl Future for Steps<'_> {
    type Output = Result<ToolOutput, Error>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        let mut permission_answer = RV_PERMISSION_NONE;
        let answer = match &mut this.phase {
            Phase::Reviewing(review) => {
                let Poll::Ready(decision) = review.as_mut().poll(cx) else {
                    return Poll::Pending;
                };
                permission_answer = match decision {
                    Ok(()) => RV_PERMISSION_ALLOW_ONCE,
                    Err(_) => RV_PERMISSION_DENY,
                };
                None
            }
            Phase::Ended => {
                return Poll::Ready(Err(Error::from_text(
                    ErrorCode::ToolOther,
                    "the tool call was polled after it ended",
                )));
            }
            Phase::Asking { wanted, outcome } => {
                // The contract sends a call no step while its request waits
                // for an answer, even when the Plugin wakes the call. The
                // call's files wake this task when the outcome is there, so
                // the future wakes nothing itself.
                let Poll::Ready(outcome) = outcome.as_mut().poll(cx) else {
                    return Poll::Pending;
                };
                Some(Answer::to(*wanted, outcome))
            }
            Phase::Next { answer, .. } => answer.take(),
        };

        let mut call = RvCall {
            tool_call: this.state,
            resources: rv_str(&this.resources),
            ..this.pack.new_call(RV_TOOL_CALL)
        };
        let lent = answer.as_ref().map(Answer::raw);
        // This step answers every wake so far, so the slot forgets them
        // before the entry point is called, and a wake from here on asks
        // for the step after this one. The slot's lock is let go before
        // the Plugin runs, because a Plugin may wake the call on this
        // thread during the step.
        this.parked.clear();
        let mut session = session::Session::new(RV_TOOL_CALL);
        session.review_enabled = this.context.has_approval();
        session.output_enabled = this.context.has_output();
        let status = session::open_in(&mut session, |ctx| {
            let args = RvToolCallArgs {
                size: size_field::<RvToolCallArgs>(),
                caller: this.caller,
                ctx,
                tool: rv_str(this.tool),
                arguments: rv_str(&this.arguments),
                finish,
                file_stat: file_path::<false>,
                file_list: file_path::<true>,
                file_read,
                answer: lent.as_ref().map_or(ptr::null(), ptr::from_ref),
                file_write: file_bytes::<false>,
                file_append: file_bytes::<true>,
                file_mkdir: file_flag::<false>,
                file_remove: file_flag::<true>,
                file_rename: file_pair::<false>,
                file_copy: file_pair::<true>,
                reserved_resources: crate::plugin::zero_str(),
                waker: this.parked.waker(),
                section: rv_str(this.section),
                entry: rv_str(this.entry),
                model: rv_str(&this.model),
                emit: this.context.has_output().then_some(emit),
                request_permission: this.context.has_approval().then_some(request_permission),
                permission_answer,
            };
            call.args = (&raw const args).cast();
            // SAFETY: `call` carries this call's own pointers and a live
            // `RvToolCallArgs`, whose `answer` is NULL or a live
            // `RvFileAnswer`, whose `resources` is this call's own text,
            // and whose `waker` is over a slot that the call's Plugin
            // keeps until it is unloaded. No other step of the call
            // runs, because a step needs `&mut self`.
            unsafe { this.pack.send(&mut call) }
        });
        this.state = call.tool_call;
        let pending = status == RV_PENDING;
        // Deliver the bounded copy after closing the foreign step, before
        // publishing even its final result. The sink can borrow call data.
        this.context.emit(&session.output);
        let request = session.request.take();
        let ended = if let Some(misuse) = session.misuse.take() {
            Some(Err(Error::from_text(
                ErrorCode::ToolOther,
                format!("the tool's Plugin misused the tool call: {misuse}"),
            )))
        } else {
            match (status, session.result.take()) {
                (RV_PENDING, None) => None,
                (RV_PENDING, Some(_)) => Some(Err(Error::from_text(
                    ErrorCode::ToolOther,
                    "the tool's Plugin misused the tool call: a step called finish and then \
                     returned RV_PENDING",
                ))),
                (RV_OK, Some(result)) => Some(result),
                (RV_OK, None) => Some(Err(Error::from_text(
                    ErrorCode::ToolOther,
                    "the tool's Plugin answered RV_TOOL_CALL with RV_OK without finishing the call",
                ))),
                (status, _) => Some(Err(Error::from_text(
                    ErrorCode::ToolOther,
                    format!("the tool's Plugin answered RV_TOOL_CALL with status {status}"),
                ))),
            }
        };
        if let Some(result) = ended {
            this.end(pending);
            return Poll::Ready(result);
        }
        this.phase = Phase::Next {
            pending: true,
            answer: None,
        };
        if let Some(question) = session.permission {
            this.phase = Phase::Reviewing(this.context.request_permission(move || question));
            cx.waker().wake_by_ref();
            return Poll::Pending;
        }
        if let Some(op) = request {
            let wanted = Wanted::by(&op);
            let mut outcome = this.context.files().request(op);
            match outcome.as_mut().poll(cx) {
                Poll::Ready(outcome) => {
                    this.phase = Phase::Next {
                        pending: true,
                        answer: Some(Answer::to(wanted, outcome)),
                    };
                    cx.waker().wake_by_ref();
                }
                Poll::Pending => {
                    this.phase = Phase::Asking { wanted, outcome };
                }
            }
            return Poll::Pending;
        }
        // The call is parked until the Plugin wakes it. A wake that came
        // since the step began is seen here, so it is not lost, and the
        // next poll sends the step it asked for.
        if this.parked.park(cx.waker()) {
            cx.waker().wake_by_ref();
        }
        Poll::Pending
    }
}

impl Drop for Steps<'_> {
    fn drop(&mut self) {
        let cancel = matches!(
            self.phase,
            Phase::Next { pending: true, .. } | Phase::Asking { .. } | Phase::Reviewing(_)
        );
        self.end(cancel);
    }
}

const OUTPUT: Field = field!("the emitted text", 65536, RV_MAX_TOOL_TEXT);
const QUESTION: Field = field!("the permission request", 262_144, RV_MAX_TOOL_JSON);

unsafe extern "C" fn emit(ctx: *mut c_void, text: RvStr) -> RvStatus {
    answer(ctx, RV_TOOL_CALL, |session| {
        if !session.output_enabled {
            return Err("the step did not offer emit");
        }
        if session.result.is_some() {
            return Err("a step called emit after it called finish");
        }
        // SAFETY: the Plugin lends readable bytes during this callback.
        let text = unsafe { OUTPUT.read(text) }?;
        if session.output.len() + text.len() > RV_MAX_TOOL_TEXT {
            return Err("a step exceeded the output limit");
        }
        session.output.push_str(&text);
        Ok(RV_OK)
    })
}

unsafe extern "C" fn request_permission(ctx: *mut c_void, json: RvStr) -> RvStatus {
    answer(ctx, RV_TOOL_CALL, |session| {
        if !session.review_enabled {
            return Err("the step did not offer request_permission");
        }
        if session.result.is_some() || session.request.is_some() || session.permission.is_some() {
            return Err("a step requested permission after finish or another request");
        }
        // SAFETY: the Plugin lends readable bytes during this callback.
        let json = unsafe { QUESTION.read(json) }?;
        // Serde also accepts positional arrays for structs.
        let question = serde_json::from_str::<PermissionRequest>(&json)
            .ok()
            .filter(|q| json.trim_start().starts_with('{') && q.valid())
            .ok_or("invalid permission request")?;
        session.permission = Some(question);
        Ok(RV_OK)
    })
}

/// Records the result a step ends its call with, validated; returns RV_OK
/// or RV_ERR_MISUSE.
pub(crate) unsafe extern "C" fn finish(ctx: *mut c_void, result: *const RvToolResult) -> RvStatus {
    answer(ctx, RV_TOOL_CALL, |session| {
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
        let code = match result.kind {
            RV_RESULT_UNTRUSTED | RV_RESULT_TRUSTED => None,
            RV_RESULT_INVALID_ARGUMENTS => Some(ErrorCode::ToolInvalidArguments),
            RV_RESULT_BACKEND => Some(ErrorCode::ToolBackend),
            RV_RESULT_TRANSPORT => Some(ErrorCode::ToolTransport),
            RV_RESULT_OTHER => Some(ErrorCode::ToolOther),
            _ => return Err("the result's kind is not one of the RV_RESULT constants"),
        };
        // SAFETY: the contract makes the text valid for its length.
        let text = unsafe { TEXT.read(result.text) }?;
        session.result = Some(match code {
            Some(code) => Err(Error::from_text(code, text)),
            None if result.kind == RV_RESULT_TRUSTED => Ok(ToolOutput::trusted(text)),
            None => Ok(ToolOutput::untrusted(text)),
        });
        Ok(RV_OK)
    })
}
