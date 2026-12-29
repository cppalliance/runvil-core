//! The request vocabulary: the validated suspending Engine calls a shim can
//! yield. A store call holds its operation as a `VfsOp` of `runvil-vfs`.
//! The message-record types the chat request is built from are in
//! `record`.
//!
//! An adhoc tool call spans two requests. The first is the ordinary
//! [`Request::ToolCall`], which the scheduler answers with the handler.
//! The shim runs the handler inside the calling coroutine, so any
//! suspending call the handler makes is a request of its own, and then
//! yields [`Request::AdhocToolDone`] with how the handler ended, so the
//! scheduler can report the call and answer it.

use std::num::NonZeroU64;
use std::sync::Arc;
use std::time::Duration;

use runvil_engine_types::ids::TaskId;
use runvil_types::{Error, ModelBinding};
use runvil_vfs::VfsOp;

use super::NonEmpty;
use super::record::ToolCallRecord;
use crate::messages::MessageList;
use crate::section::LibraryKey;

/// A validated suspending Engine call, parsed from the yielded table.
///
/// The parse happens at the resume boundary while the VM handle is live:
/// the `args` table of a `call`, an `execute`, or a spawn converts to
/// JSON, a spawn's `item` seed converts through the serde bridge, and the
/// handle userdata's [`ModelBinding`] is cloned out of its borrow, so
/// nothing lifetime-bound enters the enum.
#[derive(Debug)]
pub enum Request {
    /// `models.infer(prompt)` (`binding: None`: resolve the section's
    /// current model) or `models.infer(model, prompt)` (`binding: Some`:
    /// the handle's frozen binding).
    Infer {
        /// The author-supplied prompt text.
        prompt: String,
        /// The leading handle's frozen binding, else `None`.
        binding: Option<ModelBinding>,
    },
    /// `call(target, args?)`: run a contained chain over the target's
    /// slice. The call returns the chain's final text, or nil for a chain
    /// that ended with none.
    Call {
        /// The target's section path, as the author wrote it.
        target: String,
        /// The chain's own arguments: a JSON object for a table of named
        /// fields, or a JSON string for a string. `None` runs the chain
        /// under the caller's own `args`.
        args: Option<serde_json::Value>,
        /// The caller's `var` snapshot, seeded into the chain and discarded
        /// when it ends.
        var: Arc<serde_json::Value>,
        /// The library whose code made the call, when a library's did.
        /// The target's path then starts at that library's section, and
        /// otherwise at the section that is running.
        from: Option<LibraryKey>,
    },
    /// `execute(name, args?)`: run another prompt as a contained chain the
    /// caller waits for. The call returns the chain's final text, or nil
    /// for a chain that ended with none.
    Execute {
        /// The name of the prompt to run, as the author wrote it: one of
        /// the names the calling prompt lists under `prompts:`.
        name: String,
        /// The executed prompt's arguments: a JSON object for a table of
        /// named fields, or a JSON string for a string. `None` gives it
        /// the empty object.
        args: Option<serde_json::Value>,
    },
    /// `tasks.spawn(target, opts?)`, and each arm of the `fanout` shim:
    /// start a task chain over the target's slice and return at once. The
    /// chain shares `call`'s target resolution and depth cap.
    Spawn {
        /// The target's section path, as the author wrote it.
        target: String,
        /// `opts.args`: the chain's own arguments, a JSON object for a table
        /// of named fields, or a JSON string for a string. `None` runs the
        /// chain under the caller's own `args`.
        args: Option<serde_json::Value>,
        /// `opts.item`: the chain's `item` global and `{{ item }}` seed;
        /// `None` installs no `item`.
        item: Option<serde_json::Value>,
        /// `opts.index`: the chain's `sys.index`; `None` leaves the field
        /// absent, as outside a fanout.
        index: Option<u64>,
        /// The caller's `var` snapshot, seeded into the chain and discarded
        /// when it ends.
        var: Arc<serde_json::Value>,
        /// The library whose code spawned, when a library's did. The
        /// target's path then starts at that library's section, and
        /// otherwise at the section that is running.
        from: Option<LibraryKey>,
    },
    /// The wait shims' internal timeout timer: a leaf request whose work
    /// is one sleep, registered as an effect-backed task slot the caller
    /// owns and resumed at once with the slot's id, so the shim can wait
    /// on it beside the members and cancel it when a member wins. Never
    /// author-visible: the shim yields it for `opts.timeout` and keeps
    /// the id.
    Timer {
        /// `opts.timeout`: how long the timer runs before it fires. The
        /// parse refuses a seconds value no `Duration` can hold.
        duration: Duration,
    },
    /// `tasks.join_any(set)`: park the chain until the first task in `set`
    /// ends or replies, or resume at once when one already has. The one
    /// scheduler wait primitive: `tasks.join` is Lua over it.
    JoinAny {
        /// The tasks to wait on, in the author's order: the first member
        /// in this order with a result waiting, or canceled, is the one
        /// delivered when several are.
        tasks: NonEmpty<TaskId>,
        /// The wait shim's internal timeout timer, kept apart from `tasks`
        /// so author-supplied ids can never wait on a timer.
        timer: Option<TaskId>,
    },
    /// `tasks.ready(task)`: the non-blocking check whether `task` has
    /// ended (in any terminal state, delivered or not), or holds a reply no
    /// wait has taken.
    Ready {
        /// The task to inspect.
        task: TaskId,
    },
    /// `tasks.status(task)`: the task's status table. Owner-or-self: the
    /// caller may inspect a task it owns or the task it runs inside.
    Status {
        /// The task to inspect.
        task: TaskId,
    },
    /// `tasks.pending()`: the caller's live tasks in spawn order.
    Pending,
    /// `tasks.concurrency(limit?)`: set the chain's admission limit for
    /// the tasks it spawns from here on, or read the effective limit back
    /// with no argument.
    Concurrency {
        /// The author-supplied limit, absent for the read-only form.
        limit: Option<NonZeroU64>,
    },
    /// `tasks.note(text)`: publish the caller's own task's latest progress
    /// note, read back by `tasks.status`.
    Note {
        /// The author-supplied note text.
        text: String,
    },
    /// `tasks.receive()`: take the oldest message in the calling chain's
    /// inbox, or park the chain until one arrives. A `call` chain reads
    /// its caller's inbox, since it runs inside its caller's task.
    Receive,
    /// `tasks.try_receive()`: take the oldest message or return nil immediately.
    TryReceive,
    /// `tasks.send(task, text)`: queue `text` in the
    /// inbox of a task the caller owns, waking it when
    /// it waits there; a task that has ended drops it.
    Send {
        /// The task to send to.
        task: TaskId,
        /// The author-supplied message text.
        text: String,
    },
    /// `tasks.reply(value)`: publish `text` as the
    /// calling task's latest result, idle the task,
    /// and park it on its inbox until its owner's next
    /// message. A `call` chain replies for its
    /// caller's task.
    Reply {
        /// The reply, converted as a section's return
        /// value is, `""` for nil.
        text: String,
    },
    /// The `models.loop` step's last read of its chain's inbox before the
    /// loop returns: takes every queued message at once and never waits.
    /// Shim-produced, so it is never refused.
    Arrivals,
    /// `tasks.cancel(task)`: end a task the caller owns. Idempotent: a
    /// task already in a terminal state is left as it is.
    Cancel {
        /// The task to cancel.
        task: TaskId,
    },
    /// Internal timeout-timer cancellation yielded by the wait shims.
    CancelTimer {
        /// The timer id returned by [`Request::Timer`].
        task: TaskId,
    },
    /// `tools.call(id_or_tool, args)`: suspending dispatch of a tool
    /// through the shared dispatch function.
    ToolCall {
        /// The tool a script names by id, or the wire name a model-issued
        /// call names.
        alias: String,
        /// The author-supplied JSON arguments; an absent or nil `args`
        /// parses as the empty object.
        args: serde_json::Value,
        /// `Some`: a model-issued call, set by the loop shim from the
        /// model's tool call and its round. It always resumes with content
        /// (a tool's own failure becomes untrusted failure text). `None`:
        /// a script call, which keeps the raise-at-call-site behavior and
        /// reports the live turn counter.
        model: Option<ModelCall>,
    },
    /// The unanswered calls of one model round, yielded by the loop's
    /// step: the scheduler issues every catalog call up to the first call
    /// that must run alone (a call that the catalog does not route, such
    /// as an adhoc tool, or a call to a tool that changes files) and
    /// answers once each issued call has landed, with one text per issued
    /// call in call order. The loop sends the call it stopped at as an
    /// ordinary [`Request::ToolCall`]. Shim-produced in every field, so a
    /// wrong shape is a malformed yield.
    ToolCalls {
        /// The calls in the model's order, each with its call id.
        calls: Vec<ToolCallRecord>,
        /// The turn of the chat round that requested the calls.
        turn: u32,
    },
    /// The second yield of an adhoc tool call: the shim ran the handler the
    /// `tool_call` answer handed it and reports how the handler ended.
    /// Shim-produced in every field, so a wrong shape is a malformed
    /// yield, never an error at the author's call site.
    AdhocToolDone {
        /// How the handler ended.
        outcome: AdhocToolOutcome,
    },
    /// One stateless tool-capable model round over the section's list,
    /// yielded by the `models.loop` shim once per round. The round sends
    /// the section's Static Set, which the dispatch arm freezes with the
    /// Dynamic Set from the section's offers at the first round to reach
    /// the merge and attaches to the list. Messages already queued in the
    /// chain's inbox when the round would be sent, or arriving before it
    /// answers, answer the request with
    /// [`Answer::Arrivals`](super::Answer::Arrivals) instead: the round is
    /// not sent, or is withdrawn.
    Chat {
        /// The list the round sends, which may be empty, since the
        /// dispatch, not the parse, refuses an empty list. Its records
        /// were validated as the list added them.
        list: MessageList,
        /// The leading handle of a `models.loop` call, as its frozen
        /// binding; `None` when the round names no handle, and the driver
        /// resolves the section's current model.
        binding: Option<ModelBinding>,
    },
    /// `store.*(...)`: one operation on the calling chain's store, as a leaf
    /// yield.
    /// Every operation takes this path, with no inline fast path.
    Store {
        /// The validated operation and its author-supplied arguments: one
        /// of the eight operations a `store` function names. The parse
        /// checks each argument's shape, and the operation checks line
        /// ranges when it runs.
        op: VfsOp,
    },
}

/// The model's side of a model-issued tool call: the id the model attached
/// to the call and the turn of the round that requested it. In a
/// [`Request::ToolCall`] both fields are shim-produced, never
/// author-supplied, so a `call_id` without a `turn`, or a `turn` without a
/// `call_id`, is a malformed yield.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelCall {
    /// The id the model attached to its tool call; `ToolResult` fires
    /// under it.
    pub call_id: String,
    /// The turn of the chat round that requested the call, which every
    /// report of the call carries.
    pub turn: u32,
}

/// How an adhoc tool's handler ended, as its `adhoc_tool_done` yield
/// reports it.
#[derive(Debug)]
pub enum AdhocToolOutcome {
    /// The handler returned: its first return value as text under the
    /// scalar-return rule, `""` for nil.
    Returned(String),
    /// The handler returned a value with no text form (a table, a
    /// function): the scalar-return rule's error.
    BadReturn(Error),
    /// The handler raised. The shim raises the handler's own value again
    /// at the call site, so no error crosses the boundary here.
    Raised,
}
