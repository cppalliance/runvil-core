//! The answer vocabulary: one dispatched request's successful outcome and
//! the payload types its variants hold.

use runvil_engine_types::error::ErrorCode;
use runvil_engine_types::ids::TaskId;
use runvil_vfs::VfsOutcome;

use super::record::ToolCallRecord;

use crate::bindings::ToolOutputKind;
use crate::compactors::OverflowReason;
use crate::error::{Error, Result};
use crate::json::json_of_text;

/// One dispatched `tools.call`'s successful answer: a bound tool's output,
/// classified by the binding's declared [`ToolOutputKind`] so the envelope
/// resumes the right Lua shape (plain text as a Lua string, structured
/// JSON as a Lua table, the Engine performing the one conversion), or an
/// adhoc tool's handler for the shim to run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolCallOutcome {
    /// A plain binding's output text, resumed as a Lua string -
    /// byte-identical to the tool loop's echo.
    Plain(String),
    /// A structured binding's parsed JSON output, resumed as a Lua table.
    Structured(serde_json::Value),
    /// An adhoc tool's call, resumed as `(true, nil, handler, args, stop)`:
    /// the handler `tools.adhoc` registered under the wire name `alias`,
    /// a fresh table converted from `args`, and whether `tools.adhoc` set
    /// `stop = true`, so the shim runs the handler inside the calling
    /// coroutine and reports how it ended with an `adhoc_tool_done` yield.
    Adhoc {
        /// The adhoc tool's wire name, naming its handler.
        alias: String,
        /// The call's JSON arguments.
        args: serde_json::Value,
        /// Whether `tools.adhoc` set `stop = true` on this tool.
        stop: bool,
    },
}

impl ToolCallOutcome {
    /// Classifies one dispatched tool's output text by the binding's
    /// declared output kind.
    ///
    /// Plain output passes through untouched. Structured output must parse
    /// as JSON - the untrusted nonce wrap is a string mechanism, so a
    /// structured binding whose output was wrapped fails here too, keeping
    /// structured output effectively restricted to trusted tools.
    ///
    /// # Errors
    /// Returns a `ToolOther` tool failure when a structured binding's
    /// output is not valid JSON, whose prose names the parse failure.
    pub fn from_dispatch(kind: ToolOutputKind, alias: &str, text: String) -> Result<Self> {
        match kind {
            ToolOutputKind::Plain => Ok(ToolCallOutcome::Plain(text)),
            ToolOutputKind::Structured => {
                Self::parse_structured(alias, &text).map(ToolCallOutcome::Structured)
            }
        }
    }

    /// Parses a structured tool's output text as JSON without taking ownership
    /// of the text buffer.
    ///
    /// # Errors
    /// Returns a `ToolOther` tool failure naming the parse failure when `text`
    /// is not valid JSON.
    pub(crate) fn parse_structured(alias: &str, text: &str) -> Result<serde_json::Value> {
        // lint-allow(flattened-error): Error::new takes a structured tool failure detail string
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

/// What one `chat` round produced, or that no round ran.
///
/// Callers branch on the variant, never on the round's finish reason
/// alone - backends routinely finish tool-call rounds with `stop`.
#[derive(Debug, Clone, PartialEq)]
pub enum ChatOutcome {
    /// The request was refused as too large before or by the provider:
    /// no round ran. The reason says which gate refused it, the
    /// pre-dispatch precheck or the provider; the loop's state machine
    /// (`models_loop`) compacts the conversation and retries once.
    Overflow(OverflowReason),
    /// The round completed with reply text. A completion the caller builds
    /// can deliver an empty string, which the loop reads as no reply.
    Reply(String),
    /// The round completed requesting these tool calls, unexecuted.
    ToolCalls(Vec<ToolCallRecord>),
    /// The round completed with neither text nor tool calls, holding the
    /// client's fixed phrase naming the empty product when it named one.
    /// The loop's state machine (`models_loop`) applies its exit rules
    /// against the finish reason, and raises the phrase as the
    /// `empty_model_reply` message when they reject the round, so the
    /// author sees the text the client would have produced.
    Empty(Option<String>),
}

/// One `chat` round's result, resumed into the loop shim as an opaque
/// value: a userdata with no methods, which the loop's step takes back out
/// whole, so no Lua code reads its fields.
#[derive(Debug, Clone, PartialEq)]
pub struct ChatResult {
    /// What the round produced, or that no round ran.
    pub outcome: ChatOutcome,
    /// The provider's finish reason, when it sent one; absent when no
    /// round ran.
    pub finish_reason: Option<String>,
    /// The turn the round was reported under: the advanced counter for a
    /// served or empty round, the unchanged counter when no round ran.
    /// The loop shim passes it back with each requested tool call, so the
    /// call reports the round that requested it.
    pub turn: u32,
}

impl mlua::UserData for ChatResult {}

/// One task's delivery to a `join_any` waiter: which member has a result
/// and what it is.
///
/// `outcome` is the task's latest reply or final text, or its failure as
/// the error value the shim hands back (`ok = false`): the task chain's
/// own error, or the `canceled` value for a task its owner canceled (an
/// abandoned task is never delivered, since its owner has ended). The
/// delivery itself succeeded; a wait that fails outright (a task the
/// caller does not own, a result already delivered) fails the request
/// instead, with no [`Answer::JoinAny`]. A delivered failure is also the
/// envelope's retained typed error, so a shim that re-raises the member's
/// failure at once (the `fanout` shim's fatal-arm path) hands the driver
/// the member's own typed error rather than its rendering.
#[derive(Debug)]
pub struct TaskDelivery {
    /// The member delivered.
    pub task: TaskId,
    /// The member's latest reply, final text, or failure.
    pub outcome: std::result::Result<String, runvil_engine_types::error::Error>,
}

/// A task's lifecycle phase, as `tasks.status` reports it in `state`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskPhase {
    /// The task's backing chain or request is still running.
    Running {
        /// The section the backing chain is currently in, while it is live
        /// and inside one.
        section: Option<String>,
        /// What the backing chain is waiting on, while it waits.
        blocked: Option<Blocked>,
    },
    /// The task ended with a result, whether or not a wait delivered it.
    Done {
        /// Whether the task returned rather than failed.
        ok: bool,
    },
    /// The owner canceled the task.
    Canceled,
    /// The task's owner ended while the task was live.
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

/// What a task's live backing chain is waiting on, as `tasks.status`
/// reports it in `blocked`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Blocked {
    /// A `chat` round.
    Chat,
    /// A tool call.
    ToolCall,
    /// A store operation.
    Store,
    /// A task wait.
    Tasks,
    /// A chain it waits for: a `call` chain, or the chain of an `execute`.
    Call,
    /// A concurrency slot, before admission.
    Queued,
    /// Its own inbox, reported as `inbox`.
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

/// One task's status, as `tasks.status` reports it: the slot's facts plus
/// a live backing chain's position. Every optional field resumes as nil
/// when absent, so an author tests presence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskStatus {
    /// The name of the section the task's chain started at.
    pub target: String,
    /// The lifecycle phase; a delivered task reports [`TaskPhase::Done`].
    pub state: TaskPhase,
    /// The task's model-turn count so far.
    pub turns: u32,
    /// The live tasks the task's chain owns, in spawn order.
    pub tasks: Vec<TaskId>,
    /// The task chain's call depth.
    pub depth: u32,
    /// The latest note the task published through `tasks.note`.
    pub note: Option<String>,
}

/// One dispatched request's successful outcome. Each request kind has its
/// own variant except
/// [`Request::AdhocToolDone`](super::Request::AdhocToolDone), which the
/// driver answers with [`Answer::ToolCallResult`] for the `tools.call` it
/// closes, and a `chat` request, which [`Answer::Arrivals`] also answers
/// when messages reach its chain's inbox first.
///
/// The driver answers a request with a `Result` over it, rendered to the
/// `(ok, result)` envelope at resume time, and a failure is the `Err` side
/// whatever the request;
/// [`SectionVm::resume_block_coro_answer`](crate::SectionVm::resume_block_coro_answer)
/// states how its typed error survives the envelope.
///
/// The error is the universal [`Error`], and
/// only a [`TaskDelivery`] holds one: a `join_any` member's failure is part
/// of a successful wait, so a member's dispatch failure (a gateway
/// completion error, a binding failure) round-trips typed.
#[derive(Debug)]
pub enum Answer {
    /// The completion text for an `infer` request.
    Infer(String),
    /// The contained chain's final text for a `call` or an `execute`
    /// request, or `None` for a chain that ended with no text, by running
    /// past its last section or at a `return` that gave nil or no value.
    /// `None` resumes the call with nil.
    Call(Option<String>),
    /// The started task's id for a `spawn` request, resumed as its path
    /// text; the shim wraps it in the methodless `Task` table.
    Spawn(TaskId),
    /// The started timer's task id for a `timer` request, resumed as its
    /// path text; the wait shim keeps it to wait on and cancel.
    Timer(TaskId),
    /// The member delivered for a `join_any` request.
    JoinAny(TaskDelivery),
    /// Whether the task has ended, or holds a reply no wait has taken, for
    /// a `ready` request.
    Ready(bool),
    /// The task's status table for a `status` request. Boxed so the
    /// field-heavy [`TaskStatus`] does not size every answer.
    Status(Box<TaskStatus>),
    /// The caller's live tasks in spawn order, for a `pending` request;
    /// the shim wraps each id in a `Task` handle.
    Pending(Vec<TaskId>),
    /// The chain's effective admission limit, for a `concurrency`
    /// request: the setter's clamped value, or the current one when the
    /// call gave no argument.
    Concurrency(usize),
    /// A `note` request recorded its text.
    Note,
    /// The message a `receive` request took from the chain's inbox, as
    /// sent.
    Receive(String),
    /// Whether a `send` request queued its text: false
    /// once the task has ended.
    Send(bool),
    /// The owner's next message, which resumes a
    /// `reply` request, as sent.
    Reply(String),
    /// The messages taken from the chain's inbox, oldest first, as sent:
    /// every one queued, possibly none, for an `arrivals` request; and, for
    /// a `chat` request, the ones that reached the inbox before its round
    /// was sent or answered, which the loop appends before it sends again.
    Arrivals(Vec<String>),
    /// A `cancel` request ended its task, or found it already ended.
    Cancel,
    /// The classified output for a `chat` request. Boxed so the field-heavy
    /// [`ChatResult`] does not size every answer the non-chat paths move.
    Chat(Box<ChatResult>),
    /// The classified output for a `tools.call` request.
    ToolCallResult(ToolCallOutcome),
    /// The texts of a `tool_calls` request's issued calls in call order;
    /// the first failure in call order fails the request instead. Fewer
    /// texts than calls means the scheduler stopped at the call after the
    /// last one answered.
    ToolCallsResult(Vec<String>),
    /// The outcome of a `store` request, which the call returns: nil for
    /// an operation that changes the store, the text of a read, the paths
    /// of a glob, or the answer of an existence check.
    Store(VfsOutcome),
}
