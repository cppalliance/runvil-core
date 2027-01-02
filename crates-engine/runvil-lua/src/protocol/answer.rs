//! Answer types for resuming a suspended section coroutine after the driver
//! finishes a dispatched [`super::Request`].
//!
//! Reach for [`Answer`] and its payload types when returning a successful
//! request outcome to [`SectionVm::resume_block_coro_answer`](crate::SectionVm::resume_block_coro_answer).
//! To parse a coroutine's yield into a request, use [`super::Request`] and
//! [`super::YieldParse`] instead. To report a request failure, return
//! `Err(Error)` rather than constructing an [`Answer`] - except inside
//! [`TaskDelivery::outcome`], where a `join_any` member's failure is part of a
//! successful wait.
//!
//! The caller supplies the answer value matching the request; envelope
//! rendering, Lua table/sequence marking, and typed error retention happen
//! automatically when the coroutine resumes.

use runvil_context::InferenceResponse;
use runvil_engine_types::ids::TaskId;
use runvil_types::{Error, ErrorCode, ModelBinding, ToolReply};
use runvil_vfs::VfsOutcome;

use crate::compactors::OverflowReason;
use crate::error::Result;
use crate::json::json_of_text;

/// A successful `tools.call` outcome, classified so envelope rendering resumes
/// the Lua shape expected by the calling shim.
///
/// Choose [`Self::Plain`] or [`Self::Structured`] for script-initiated bound
/// tool calls according to the binding's [`crate::ToolOutputKind`],
/// [`Self::Model`] for model-issued tool calls that must retain provider
/// metadata, and [`Self::Adhoc`] to hand control to a handler registered with
/// `tools.adhoc`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolCallOutcome {
    /// A plain bound tool's output text, resumed verbatim as `(true, text)`.
    Plain(String),
    /// A model-issued tool call's reply, preserving its provider id and failure
    /// status through an opaque Lua userdata value.
    ///
    /// Resumes as `(true, text, nil, userdata)`, placing the userdata after the
    /// absent adhoc handler slot. The reply's `content` must hold exactly one
    /// `ToolReplyPart::Text` part; any other shape causes envelope rendering to
    /// fail with an internal error.
    Model(ToolReply),
    /// A structured bound tool's parsed JSON output, resumed as `(true, value)`
    /// via `lua.to_value` (including JSON objects, arrays, and scalars).
    Structured(serde_json::Value),
    /// A call targeting a tool registered with `tools.adhoc`.
    ///
    /// Resumes as `(true, nil, handler, args, stop)` so the shim runs `handler`
    /// inside the calling coroutine and reports how it ended with an
    /// `adhoc_tool_done` yield (parsed as [`super::Request::AdhocToolDone`]).
    /// If the handler raises while canceled, the shim re-raises immediately
    /// without yielding `adhoc_tool_done`. Rendering fails if no handler is
    /// registered under `alias`. Because the handler runs in the calling
    /// coroutine, any suspending call it makes yields normally.
    Adhoc {
        /// The wire name used to look up the handler registered via
        /// `tools.adhoc`.
        alias: String,
        /// The call's JSON arguments, converted to a Lua value via
        /// `lua.to_value` when resumed.
        args: serde_json::Value,
        /// Whether `tools.adhoc` configured `stop = true` on this tool, telling
        /// the shim to treat bare `false` (no second return value),
        /// `(false, reason)`, or `(nil, reason)` returns as rejections (whereas
        /// bare `return` or `return nil` is accepted).
        stop: bool,
    },
}

impl ToolCallOutcome {
    /// Parses a structured tool's output text as JSON without taking ownership
    /// of the text buffer.
    ///
    /// # Errors
    /// Returns a `ToolOther` tool failure naming the parse failure when `text`
    /// is not valid JSON.
    pub(crate) fn parse_structured(alias: &str, text: &str) -> Result<serde_json::Value> {
        json_of_text(text.as_bytes()).map_err(|error| {
            let detail = format!("structured tool {alias:?} returned invalid JSON: {error}");
            Error::new(
                ErrorCode::ToolOther,
                format!("tool call failure: {detail}"),
                detail,
            )
        })
    }
}

/// What one `chat` round produced, or that the request exceeded the context
/// limit (at precheck or at the provider).
///
/// Branch on this enum rather than on [`ChatResult::finish_reason`] alone,
/// because backends routinely finish tool-call rounds with `stop`.
#[derive(Debug, Clone, PartialEq)]
pub enum ChatOutcome {
    /// The request exceeded the context limit (at precheck or at the provider).
    ///
    /// The [`OverflowReason`](runvil_context::OverflowReason) identifies
    /// whether the pre-dispatch precheck or the provider reported the overflow.
    /// On the first overflow, `models_loop` plans compaction and retries once;
    /// if compaction makes no change, fails `plan.finish`, fails its check, or
    /// overflows a second time, `models_loop` restores the saved conversation
    /// snapshot and raises a context-exhausted error. If a summary `Infer`
    /// request fails, `models_loop` restores the snapshot and raises that
    /// failure; if `list.apply` fails, it raises the error without restoring.
    Overflow(OverflowReason),
    /// The model's complete ordered output, including any pending client calls.
    Reply(Box<InferenceResponse>),
    /// The round finished with neither visible text nor tool calls.
    ///
    /// Holds the error's fixed prose describing the empty reply when supplied.
    /// `models_loop` accepts the round as finished only when `finish_reason` is
    /// `stop` and at least one tool result has already been answered; when any
    /// `stop = true` tool is offered in the Static Set, it nudges the model to
    /// call one and continues to the next round (or raises
    /// `tool_loop_exhausted` at `max_rounds`) instead of finishing. Otherwise
    /// it raises an `empty_model_reply` error with this prose (or the default
    /// empty-reply text) and attaches `finish_reason` when present.
    Empty(Option<String>),
}

/// One `chat` round's result, passed through the `models.loop` Lua shim as an
/// opaque userdata value.
///
/// `ChatResult` implements `mlua::UserData` with no methods, so Lua code cannot
/// inspect or mutate its fields; the shim hands it back untouched for Rust to
/// extract.
#[derive(Debug, Clone, PartialEq)]
pub struct ChatResult {
    /// What the round produced, or that the request overflowed.
    pub outcome: ChatOutcome,
    /// The provider's finish reason when one was sent; `None` on overflow or
    /// when the provider omitted it.
    pub finish_reason: Option<String>,
    /// The turn counter the round is reported under: advanced for a served or
    /// empty round, unchanged on overflow.
    ///
    /// `models_loop` stores this value when dispatching pending client calls so
    /// each tool call reports under the round that requested it.
    pub turn: u32,
    /// The resolved binding used for this round, carried back so `models.loop`
    /// compaction budgets deterministically from the exact deployment.
    pub binding: Option<ModelBinding>,
}

impl mlua::UserData for ChatResult {}

/// One member task's delivery for a `join_any` waiter, naming the task and its
/// result.
///
/// Envelope rendering resumes this as `(true, task_id, ok, result)`, where
/// `task_id` is the string form of [`Self::task`], `ok` is `true` for
/// `Ok(text)` or `false` for `Err(error)`, and `result` is the text or rendered
/// error table. A wait that fails outright (such as waiting on an unowned task
/// or an already-delivered result) returns `Err(Error)` instead of
/// [`Answer::JoinAny`].
///
/// When [`Self::outcome`] is `Err(error)`, envelope rendering automatically
/// retains the authored [`Error`] alongside its rendered table. If the Lua shim
/// re-raises that table unchanged and the mapped error is not fatal,
/// [`SectionVm::resume_block_coro_answer`](crate::SectionVm::resume_block_coro_answer)
/// restores the original typed error rather than reconstructing it from text.
#[derive(Debug)]
pub struct TaskDelivery {
    /// The member task whose result or failure is being delivered.
    pub task: TaskId,
    /// The task's latest reply or final text on success, or its failure on
    /// error (the task chain's own error, or the cancellation error if the
    /// owner canceled it; abandoned tasks are never delivered because their
    /// owner has already ended).
    pub outcome: std::result::Result<String, runvil_types::Error>,
}

/// A task's lifecycle phase, rendered as the `state` field (and matching
/// optional fields) of the `tasks.status` Lua table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskPhase {
    /// The task's backing chain or request is still live; renders `state = "running"`.
    Running {
        /// The section the backing chain is currently executing, omitted from
        /// the Lua table when `None`.
        section: Option<String>,
        /// What the backing chain is waiting on, rendered as its tag string and
        /// omitted from the Lua table when `None`.
        blocked: Option<Blocked>,
    },
    /// The task ended with a result, whether or not a wait has delivered it;
    /// renders `state = "done"` and sets `ok`.
    Done {
        /// `true` if the task returned normally, `false` if it failed.
        ok: bool,
    },
    /// The task's owner canceled it; renders `state = "canceled"` and
    /// `ok = false`.
    Canceled,
    /// The task's owner ended while it was still live; renders
    /// `state = "abandoned"` and `ok = false`.
    Abandoned,
}

impl TaskPhase {
    /// The tag `tasks.status` reports: `running`, `done`, `canceled`, or
    /// `abandoned`.
    #[must_use]
    pub(crate) fn tag(&self) -> &'static str {
        match self {
            TaskPhase::Running { .. } => "running",
            TaskPhase::Done { .. } => "done",
            TaskPhase::Canceled => "canceled",
            TaskPhase::Abandoned => "abandoned",
        }
    }
}

/// What a live task's backing chain is waiting on, rendered as the `blocked`
/// field of the `tasks.status` Lua table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Blocked {
    /// Waiting on a `chat` round; renders as `"chat"`.
    Chat,
    /// Waiting on a tool call; renders as `"tool_call"`.
    ToolCall,
    /// Waiting on a store operation; renders as `"store"`.
    Store,
    /// Waiting on a task wait; renders as `"tasks"`.
    Tasks,
    /// Waiting on a `call` or `execute` child chain; renders as `"call"`.
    Call,
    /// Waiting for a concurrency slot before admission; renders as `"queued"`.
    Queued,
    /// Waiting on its own inbox; renders as `"inbox"`.
    Inbox,
}

impl Blocked {
    /// The tag `tasks.status` reports: `chat`, `tool_call`, `store`,
    /// `tasks`, `call`, `queued`, or `inbox`.
    #[must_use]
    pub(crate) fn tag(self) -> &'static str {
        match self {
            Blocked::Chat => "chat",
            Blocked::ToolCall => "tool_call",
            Blocked::Store => "store",
            Blocked::Tasks => "tasks",
            Blocked::Call => "call",
            Blocked::Queued => "queued",
            Blocked::Inbox => "inbox",
        }
    }
}

/// Snapshot of one task's status, rendered as the plain Lua table returned by
/// `tasks.status`.
///
/// Optional fields (`section`, `blocked`, and `note`) are omitted when `None`,
/// so Lua callers read them as `nil`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskStatus {
    /// The name of the section where the task's chain started.
    pub target: String,
    /// The task's lifecycle phase; a delivered task reports [`TaskPhase::Done`].
    pub state: TaskPhase,
    /// The number of model turns recorded for this task so far.
    pub turns: u32,
    /// The live tasks owned by this task's chain in spawn order (excluding
    /// internal timer tasks), rendered as a 1-based JSON-array-marked Lua
    /// sequence of task id strings.
    pub tasks: Vec<TaskId>,
    /// The task chain's call depth.
    pub depth: u32,
    /// The latest note published through `tasks.note`, omitted when `None`.
    pub note: Option<String>,
}

/// Successful outcome of one dispatched [`super::Request`], passed to
/// [`SectionVm::resume_block_coro_answer`](crate::SectionVm::resume_block_coro_answer).
///
/// Each request kind maps to its own variant with these shared or alternate
/// mappings: [`Request::Execute`](super::Request::Execute) shares
/// [`Answer::Call`], [`Request::TryReceive`](super::Request::TryReceive)
/// shares [`Answer::Receive`] or returns [`Answer::EmptyInbox`],
/// [`Request::CancelTimer`](super::Request::CancelTimer) shares
/// [`Answer::Cancel`],
/// [`Request::AdhocToolDone`](super::Request::AdhocToolDone) is answered with
/// [`Answer::ToolCallResult`] for the `tools.call` it finishes, and
/// [`Request::Chat`](super::Request::Chat) may be answered with
/// [`Answer::Arrivals`] when inbox messages arrive before the round is sent or
/// answered.
///
/// Envelope rendering converts `Ok(Answer)` into `(true, ...)` and `Err(Error)`
/// into `(false, error_table)`. Use `Err(Error)` for any request failure;
/// [`TaskDelivery::outcome`] is the only field inside `Answer` that holds an
/// [`Error`], so a `join_any` member's failure can travel as part of a
/// successful wait while retaining its typed error.
#[derive(Debug)]
pub enum Answer {
    /// Completion text for an `infer` request, resumed as `(true, text)`.
    Infer(String),
    /// Final text returned by a `call` or `execute` chain, or `None` when the
    /// chain ended without text (falling off its last section or returning
    /// `nil`/no value).
    ///
    /// Resumes as `(true, text)` or `(true, nil)`.
    Call(Option<String>),
    /// Id of the started task for a `spawn` request, resumed as
    /// `(true, task_id_string)` so the shim can wrap it in a `Task` table.
    Spawn(TaskId),
    /// Id of the started internal timer task for a `timer` request, resumed as
    /// `(true, task_id_string)` for the wait shim to track and cancel.
    Timer(TaskId),
    /// One member task's delivery for a `join_any` request, resumed as
    /// `(true, task_id_string, ok, result)`.
    JoinAny(TaskDelivery),
    /// Whether the inspected task has ended or holds an undelivered reply for a
    /// `ready` request, resumed as `(true, ready)`.
    Ready(bool),
    /// Status snapshot for a `status` request, resumed as `(true, table)`.
    ///
    /// Boxed so [`TaskStatus`] does not enlarge every [`Answer`] variant.
    Status(Box<TaskStatus>),
    /// The caller's live tasks in spawn order for a `pending` request, resumed
    /// as `(true, array)` of task id strings for the shim to wrap in `Task`
    /// handles.
    Pending(Vec<TaskId>),
    /// Effective admission limit for a `concurrency` request (either the
    /// setter's clamped value or the current limit on a read-only call).
    ///
    /// Resumed as `(true, integer)`, clamping values above `i64::MAX` to
    /// `i64::MAX`.
    Concurrency(usize),
    /// Confirms that a `note` request recorded its text, resumed as
    /// `(true, nil)`.
    Note,
    /// Oldest message taken verbatim from the calling chain's inbox for a
    /// `receive` or `try_receive` request, resumed as `(true, text)`.
    Receive(String),
    /// Signals that `try_receive` found the inbox empty, resumed as
    /// `(true, nil)`.
    EmptyInbox,
    /// Whether a `send` request queued its text (`false` once the target task
    /// has ended), resumed as `(true, queued)`.
    Send(bool),
    /// Owner's next message for a `reply` request, resumed verbatim as
    /// `(true, text)`.
    Reply(String),
    /// Inbox messages drained oldest-first, resumed as `(true, array)` of
    /// strings (possibly empty).
    ///
    /// Used both for `arrivals` requests and for `chat` requests intercepted by
    /// messages that arrived before the round was sent or answered.
    Arrivals(Vec<String>),
    /// Confirms that a `cancel` or `cancel_timer`
    /// ([`super::Request::CancelTimer`]) request ended its task or found it
    /// already ended, resumed as `(true, nil)`.
    Cancel,
    /// Classified result for a `chat` request, resumed as `(true, userdata)`.
    ///
    /// Boxed so [`ChatResult`] does not enlarge every [`Answer`] variant.
    Chat(Box<ChatResult>),
    /// Classified result for a `tools.call` (or closing `adhoc_tool_done`)
    /// request. See [`ToolCallOutcome`] for the resumed Lua tuple shape of each
    /// variant.
    ToolCallResult(ToolCallOutcome),
    /// Results of a `tool_calls` request's issued calls in call order, resumed
    /// as `(true, array)` of opaque `ModelResult` userdata values.
    ///
    /// The first failure in call order fails the request with `Err(Error)`
    /// instead; invalid `stop = true` batches return a full-length
    /// `Ok(Vec<ToolReply>)` of per-call error texts rather than `Err(Error)`.
    /// Fewer entries than calls means the scheduler stopped before the call at
    /// index `results.len()`.
    ToolCallsResult(Vec<ToolReply>),
    /// Outcome of a `store` request, resumed as `(true, value)`.
    ///
    /// `VfsOutcome::Text` resumes as a Lua string, `VfsOutcome::Paths` as a
    /// 1-based array-marked Lua sequence, `VfsOutcome::Bool` as a boolean, and
    /// `VfsOutcome::Unit`, `Stat`, `Entries`, and `Bytes` as `nil`.
    Store(VfsOutcome),
    /// Bindings answering `models.available([kind])` or `models.get_all(name)`, resumed as
    /// `(true, table)` of immutable model handles.
    ModelHandleList(Vec<ModelBinding>),
    /// Resolved binding answering `models.get`, `models.use`, or
    /// `models.current`, resumed as `(true, userdata)`.
    ModelHandle(Box<ModelBinding>),
}
