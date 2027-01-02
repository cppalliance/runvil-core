//! Typed vocabulary of validated suspending Engine calls that a section's Lua
//! shims can yield across the coroutine boundary.
//!
//! Each variant of [`Request`] represents one parsed operation that paused a
//! block coroutine so the scheduler driver can inspect, dispatch, and answer
//! it. Use these types when executing a dispatched request, matching on
//! [`super::YieldParse::Request`], or auditing what Lua scripts can ask the
//! Engine to do.
//!
//! ## When to Use Something Else
//!
//! - Reach for [`super::YieldParse`] and [`Request::from_yield`] (or
//!   [`crate::SectionVm::request_from_yield`]) to turn a raw yielded Lua value
//!   into a [`Request`].
//! - Reach for [`super::Answer`] (and [`super::ToolCallOutcome`]) to build the
//!   outcome handed back to [`crate::SectionVm::resume_block_coro_answer`].
//! - Reach for [`ToolCallRecord`] in the sibling `record` module for the
//!   model-issued call entries carried inside [`Request::ToolCalls`].
//!
//! ## Automatic Behavior vs Caller Duties
//!
//! - **Automatic:** Yield parsing reads table fields raw, converts or clones
//!   every retained value while the VM handle is live, and wraps `join_any`
//!   task lists in [`NonEmpty`], so nothing lifetime-bound enters [`Request`].
//! - **Caller duties:** Yield parsing checks request shapes and argument
//!   types, not runtime preconditions. During dispatch, the caller still
//!   enforces task ownership, call depth, store line bounds, non-empty chat
//!   message lists, and prompt listings, and returns either the matching
//!   [`super::Answer`] or an [`Error`] to resume.
//!
//! ## Multi-Yield Adhoc Tool Calls
//!
//! An adhoc tool call spans two requests. First the shim yields
//! [`Request::ToolCall`], which the scheduler answers with
//! [`ToolCallOutcome::Adhoc`](super::ToolCallOutcome::Adhoc) carrying the
//! handler. The shim runs that handler inside the calling coroutine (so any
//! suspending call the handler makes yields its own [`Request`]), and then
//! yields [`Request::AdhocToolDone`] with how the handler ended so the
//! scheduler can report the call and finish answering it.

use std::num::NonZeroU64;
use std::sync::Arc;
use std::time::Duration;

use runvil_engine_types::ids::TaskId;
use runvil_types::{Error, ModelBinding, ModelBindingOptions, ModelWorkload};
use runvil_vfs::VfsOp;

use super::NonEmpty;
use super::record::ToolCallRecord;
use crate::messages::MessageList;
use crate::section::LibraryKey;

/// One validated suspending Engine call parsed from a coroutine's yielded Lua
/// table.
///
/// Instances are produced by [`Request::from_yield`] (typically via
/// [`crate::SectionVm::request_from_yield`]) while the VM handle is live.
/// Parsing copies, moves, or converts every kept value - `args` tables become
/// JSON, `spawn` items pass through the serde data bridge, `var` snapshots
/// clone by [`Arc`], model-handle userdata clones its frozen [`ModelBinding`],
/// and for model-issued [`Self::ToolCall`] and [`Self::ToolCalls`] requests,
/// `parse.rs` moves `ModelToolArgs` userdata out via `take` rather than copying
/// it - so nothing borrowed from the Lua VM enters the enum.
///
/// Dispatch each variant according to its contract and resume the coroutine
/// through [`crate::SectionVm::resume_block_coro_answer`] with the matching
/// [`super::Answer`] or an [`Error`]. Two variants deviate from one-to-one
/// answering: [`Self::AdhocToolDone`] closes the preceding [`Self::ToolCall`]
/// with [`super::Answer::ToolCallResult`], and [`Self::Chat`] may be answered
/// with [`super::Answer::Arrivals`] when inbox messages intercept the round.
#[derive(Debug)]
pub enum Request {
    /// A `models.infer(prompt)` or `models.infer(model, prompt)` completion
    /// request.
    ///
    /// Expects [`super::Answer::Infer`] with the generated text, or an
    /// [`Error`] on failure.
    Infer {
        /// The author-supplied prompt text to send to the model.
        prompt: String,
        /// The frozen binding cloned from a leading model handle, or `None` to
        /// resolve the running section's current model.
        binding: Option<ModelBinding>,
    },
    /// A `call(target, args?)` request that runs a child section slice and
    /// waits for its result.
    ///
    /// Expects [`super::Answer::Call`] holding the child chain's final text,
    /// or `None` when the child chain ended without text.
    Call {
        /// The target section path exactly as the author wrote it.
        target: String,
        /// The child chain's arguments: a JSON object from a table of named
        /// fields, or a JSON string. When `None`, the child chain runs under
        /// the caller's own `args`.
        args: Option<serde_json::Value>,
        /// Snapshot of the caller's `var` state, seeded into the child chain
        /// and discarded when that chain ends.
        var: Arc<serde_json::Value>,
        /// Identity of the library whose code made the call, or `None` for a
        /// section's own code. When `Some`, `target` resolves relative to that
        /// library's section rather than the running section.
        from: Option<LibraryKey>,
    },
    /// An `execute(name, args?)` request that runs another listed prompt as a
    /// contained child chain and waits for its result.
    ///
    /// Expects [`super::Answer::Call`] holding the prompt chain's final text,
    /// or `None` when it ended without text.
    Execute {
        /// The name of the prompt to run, as written by the author. During
        /// dispatch, the caller checks that this name appears in the calling
        /// prompt's `prompts:` list and is held by the run.
        name: String,
        /// The executed prompt's arguments: a JSON object from a table of named
        /// fields, or a JSON string. When `None`, the prompt receives an empty
        /// JSON object (`{}`).
        args: Option<serde_json::Value>,
    },
    /// A `tasks.spawn(target, opts?)` or `fanout` arm request that starts a
    /// child task chain over `target` and returns immediately without waiting.
    ///
    /// Shares `call`'s target resolution and depth cap. Expects
    /// [`super::Answer::Spawn`] with the new task's id.
    Spawn {
        /// The target section path exactly as the author wrote it.
        target: String,
        /// From `opts.args`: a JSON object from a table of named fields, or a
        /// JSON string. When `None`, the spawned chain runs under the caller's
        /// own `args`.
        args: Option<serde_json::Value>,
        /// From `opts.item`: the spawned chain's `item` global and `{{ item }}`
        /// seed, or `None` to leave `item` unset.
        item: Option<serde_json::Value>,
        /// From `opts.index`: the spawned chain's `sys.index` value, or `None`
        /// to leave that field absent (as outside a fanout).
        index: Option<u64>,
        /// Snapshot of the caller's `var` state, seeded into the spawned chain
        /// and discarded when that chain ends.
        var: Arc<serde_json::Value>,
        /// Identity of the library whose code spawned the task, or `None` for
        /// a section's own code. When `Some`, `target` resolves relative to
        /// that library's section rather than the running section.
        from: Option<LibraryKey>,
    },
    /// An internal timeout-timer request yielded by the wait shims for
    /// `opts.timeout`.
    ///
    /// Never exposed to authors. Registers an effect-backed sleep slot owned
    /// by the calling chain and expects [`super::Answer::Timer`] immediately
    /// with the slot's [`TaskId`], so the wait shim can wait on it alongside
    /// task members and cancel it with [`Self::CancelTimer`] when another
    /// member wins.
    Timer {
        /// How long the timer runs before firing. Yield parsing rejects any
        /// seconds value that no [`Duration`] can represent.
        duration: Duration,
    },
    /// A `tasks.join_any(set)` request that parks the calling chain until a
    /// task in `set` ends or replies, or resumes immediately if one already
    /// has.
    ///
    /// This is the single scheduler wait primitive (`tasks.join` is Lua built
    /// on top of it). Expects [`super::Answer::JoinAny`] carrying the
    /// delivered task and its outcome, or an [`Error`] if the wait fails
    /// (for example on an unowned task or canceled timer).
    JoinAny {
        /// The tasks to wait on, in the author's order. Guaranteed non-empty;
        /// all members are checked first (so an already-delivered or unowned
        /// member later in `tasks` fails the whole wait even when an earlier
        /// member is ready), and when multiple members are already deliverable
        /// or canceled, the first one in this order wins.
        tasks: NonEmpty<TaskId>,
        /// The wait shim's internal timeout timer, kept separate from `tasks`
        /// so author-supplied task ids can never wait on a timer.
        timer: Option<TaskId>,
    },
    /// A non-blocking `tasks.ready(task)` check asking whether `task` has
    /// ended (in any terminal state, delivered or not) or holds an undelivered
    /// reply.
    ///
    /// Expects [`super::Answer::Ready`].
    Ready {
        /// The owned task to inspect.
        task: TaskId,
    },
    /// A `tasks.status(task)` snapshot request for a task the caller owns or
    /// the task it is running inside.
    ///
    /// Expects [`super::Answer::Status`].
    Status {
        /// The task to inspect.
        task: TaskId,
    },
    /// A `tasks.pending()` request listing the caller's live author tasks in
    /// spawn order.
    ///
    /// Expects [`super::Answer::Pending`].
    Pending,
    /// A `tasks.concurrency(limit?)` request to update or query the calling
    /// chain's admission limit for tasks it spawns afterward.
    ///
    /// When `limit` is `Some`, dispatch clamps it to the enclosing chain's
    /// limit (or the run's `max_concurrency` on the main chain). Expects
    /// [`super::Answer::Concurrency`] with the effective limit.
    Concurrency {
        /// The requested positive admission limit, or `None` to read the
        /// current effective limit without changing it.
        limit: Option<NonZeroU64>,
    },
    /// A `tasks.note(text)` request publishing the calling task's latest
    /// progress note, readable via `tasks.status`.
    ///
    /// Expects [`super::Answer::Note`].
    Note {
        /// The author-supplied progress note text.
        text: String,
    },
    /// A blocking `tasks.receive()` request taking the oldest message from the
    /// calling chain's inbox, or parking until one arrives.
    ///
    /// A `call` chain runs inside its caller's task and therefore reads its
    /// caller's inbox. Expects [`super::Answer::Receive`].
    Receive,
    /// A non-blocking `tasks.try_receive()` request taking the oldest queued
    /// message immediately or reporting an empty inbox.
    ///
    /// Expects [`super::Answer::Receive`] when a message was queued, or
    /// [`super::Answer::EmptyInbox`] when empty.
    TryReceive,
    /// A `tasks.send(task, text)` request queuing a message in the inbox of a
    /// chain-backed task the caller owns, waking it if it is waiting there.
    ///
    /// Expects [`super::Answer::Send`] (`true` when queued, `false` when the
    /// target task has already ended), or an [`Error`] if the task is not
    /// owned or is an internal timer.
    Send {
        /// The owned task whose inbox receives the message.
        task: TaskId,
        /// The author-supplied message text to queue.
        text: String,
    },
    /// A `tasks.reply(value)` request publishing a reply for the calling task,
    /// waking a waiting owner, and waiting on the task's inbox for the owner's
    /// next message.
    ///
    /// If a message is already queued, dispatch resumes immediately without
    /// idling the task; otherwise the task idles and parks on its inbox. A
    /// `call` chain replies for its caller's task. Expects
    /// [`super::Answer::Reply`], or an [`Error`] when called on the main chain
    /// (which has no owner).
    Reply {
        /// The reply text, converted under the scalar-return rule (empty
        /// string for `nil`).
        text: String,
    },
    /// The `models.loop` shim's non-blocking inbox drain before the loop
    /// returns.
    ///
    /// Shim-produced with no fields, so yield parsing always accepts it.
    /// Takes every queued message oldest-first and expects
    /// [`super::Answer::Arrivals`].
    Arrivals,
    /// A `tasks.cancel(task)` request ending a task the caller owns.
    ///
    /// Idempotent: a task already in a terminal state is left unchanged.
    /// Expects [`super::Answer::Cancel`], or an [`Error`] if the caller does
    /// not own `task`.
    Cancel {
        /// The owned task to cancel.
        task: TaskId,
    },
    /// An internal timeout-timer cancellation yielded by the wait shims.
    ///
    /// Aborts the sleep effect owned by the caller (idempotent if already
    /// fired) and expects [`super::Answer::Cancel`], or an [`Error`] if the
    /// caller does not own the timer.
    CancelTimer {
        /// The timer id originally returned by [`Self::Timer`].
        task: TaskId,
    },
    /// A suspending `tools.call(id_or_tool, args)` dispatch, or a single
    /// model-issued tool call forwarded by `models.loop`.
    ///
    /// Expects [`super::Answer::ToolCallResult`] (for an adhoc tool, the shim
    /// runs the returned handler and finishes with [`Self::AdhocToolDone`]).
    ToolCall {
        /// The tool id named by script code (decoded from a string id or tool
        /// object during yield parsing), or the wire name emitted by a
        /// model-issued call.
        alias: String,
        /// The tool's JSON arguments. Absent or `nil` arguments parse as the
        /// empty JSON object (`{}`).
        args: serde_json::Value,
        /// Present only for model-issued calls set by the `models.loop` shim.
        /// When `Some`, dispatch resumes with tool-reply content (turning
        /// tool failures into untrusted failure text, except `Canceled` and
        /// `Internal`, which still fail with `Err`) and reports the call
        /// under [`ModelCall::turn`]. When `None`, the call is a script call
        /// that raises failures at the call site and reports the live turn
        /// counter.
        model: Option<ModelCall>,
    },
    /// A batch of unanswered model-issued tool calls from one round, yielded
    /// by the `models.loop` shim.
    ///
    /// Unexpected structural or header shapes (`turn`, `calls`, entry tables,
    /// and `call_id`) yield [`super::YieldParse::Malformed`], while `alias`
    /// and `args` validation errors yield [`super::YieldParse::Refused`].
    /// Dispatch first validates `stop = true` exclusivity and ordering (at
    /// most one stop tool per turn, placed last); an invalid `stop = true`
    /// batch answers with [`super::Answer::ToolCallsResult`] containing one
    /// `is_error = true` reply per call in the batch (returning `Err` only if
    /// routing fails or repeated invalid-argument tracking exhausts).
    /// Otherwise it issues each catalog call in order up to the first call
    /// that cannot be batched (an adhoc tool, a discovery tool, or a
    /// file-changing catalog tool) and expects
    /// [`super::Answer::ToolCallsResult`] with one reply per issued call in
    /// call order (an empty `Vec` when the first call cannot be batched), or
    /// an [`Error`] on the first failure. The loop shim sends the call it
    /// stopped at as an ordinary [`Self::ToolCall`].
    ToolCalls {
        /// The calls in the model's order, each carrying its call id, wire
        /// name, and JSON arguments.
        calls: Vec<ToolCallRecord>,
        /// The turn number of the chat round that requested these calls.
        turn: u32,
    },
    /// The closing yield of an adhoc tool call, reporting how the handler
    /// finished inside the calling coroutine.
    ///
    /// Bad shapes for `ok`, `rejected`, or a missing or unreadable `value`
    /// yield [`super::YieldParse::Malformed`], while a bad handler return
    /// value (or a non-string rejection reason when `rejected` is `true`)
    /// yields [`super::YieldParse::Request`] carrying
    /// [`AdhocToolOutcome::BadReturn`]. Closes the innermost open adhoc call
    /// and expects [`super::Answer::ToolCallResult`] (or an [`Error`] for
    /// [`AdhocToolOutcome::BadReturn`]).
    AdhocToolDone {
        /// How the adhoc tool handler ended.
        outcome: AdhocToolOutcome,
    },
    /// One stateless, tool-capable model round yielded by `models.loop`.
    ///
    /// If `list` has no rendered tools attached yet, dispatch freezes the
    /// Static Set and Dynamic Set from the section's offers (issuing a render
    /// effect first when Packs are offered) and attaches them to `list`.
    /// Expects [`super::Answer::Chat`], except that inbox messages already
    /// queued when the round would be sent - or arriving before it answers -
    /// withdraw or skip the round and answer with [`super::Answer::Arrivals`]
    /// instead.
    Chat {
        /// The conversation message list to send. Yield parsing allows an
        /// empty list; dispatch refuses an empty list with a runtime error.
        /// Each record was already validated when added to the list.
        list: MessageList,
        /// The frozen binding cloned from a leading model handle, or `None` to
        /// resolve the running section's current model.
        binding: Option<ModelBinding>,
    },
    /// A `store.*(...)` leaf operation on the calling chain's store.
    ///
    /// Every store call yields through this variant with no inline fast path.
    /// Expects [`super::Answer::Store`].
    Store {
        /// The validated operation and arguments: one of the eight `store`
        /// operations accepted by yield parsing (`write`, `append`, `read`,
        /// `read_numbered`, `str_replace`, `delete`, `glob`, or `exists`).
        /// Parsing validates argument shapes, while line-range checks run
        /// during execution.
        op: VfsOp,
    },
    /// A `models.available([kind])` catalog query. Expects
    /// [`super::Answer::ModelHandleList`].
    ModelAvailable {
        /// Optional workload filter supplied by the prompt.
        kind: Option<ModelWorkload>,
    },
    /// Queries the active role in assignment order. Expects [`super::Answer::ModelHandleList`].
    ModelGetAll {
        /// Role name supplied by the prompt.
        name: String,
    },
    /// A `models.get(...)` or `models.use(...)` role/handle resolution and
    /// configuration request. Expects [`super::Answer::ModelHandle`].
    ModelSelect {
        /// Role name or existing handle to resolve.
        target: ModelSelectTarget,
        /// Option overrides validated against the resolved deployment.
        changes: ModelBindingOptions,
        /// Whether `thinking = "default"` resets the reasoning group.
        reset_thinking: bool,
        /// `true` for `models.use`, `false` for `models.get`.
        set_current: bool,
    },
    /// A `models.current()` query for the chain's active model handle.
    /// Expects [`super::Answer::ModelHandle`].
    ModelCurrent,
}

/// Target of a Lua `models.get` or `models.use` request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelSelectTarget {
    /// A role name string validated at runtime against the prompt graph's
    /// declared model roles (plus `"default"`).
    Name(String),
    /// An existing model handle's binding.
    Handle(Box<ModelBinding>),
}

/// Correlation metadata attached by the `models.loop` shim to a model-issued
/// [`Request::ToolCall`].
///
/// Both fields are shim-produced together, never author-supplied: yielding
/// `call_id` without `turn`, or `turn` without `call_id`, fails parsing as
/// [`super::YieldParse::Malformed`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelCall {
    /// The call id the model attached to its tool call; emitted on tool-result
    /// events and carried on the provider reply.
    pub call_id: String,
    /// The turn number of the chat round that requested the call, carried on
    /// every report emitted for that call.
    pub turn: u32,
}

/// How an adhoc tool handler ended, reported by [`Request::AdhocToolDone`].
#[derive(Debug)]
pub enum AdhocToolOutcome {
    /// The handler returned normally (its first return value converted via the
    /// scalar-return rule, or an empty string for `nil`), or a `stop = true`
    /// handler returned a rejection with a string reason. Both arrive as
    /// `Returned` and emit `TOOL_CALL_SUCCEEDED`.
    Returned(String),
    /// The handler returned a value with no text form (such as a table or
    /// function) under the scalar-return rule, or a `stop = true` rejection
    /// supplied a non-string reason.
    ///
    /// Dispatch reports the tool call as failed and resumes this [`Error`] to
    /// the calling shim.
    BadReturn(Error),
    /// The handler raised an error in Lua (outside cancellation, which raises
    /// directly without yielding).
    ///
    /// No error crosses the boundary here: dispatch reports the call as failed
    /// and resumes empty plain text so the shim can re-raise the handler's own
    /// Lua value at the call site.
    Raised,
}
