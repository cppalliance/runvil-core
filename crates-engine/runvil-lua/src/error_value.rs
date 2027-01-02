//! Classifies universal [`Error`] values and [`VfsError`] store failures into
//! the structured `{ kind, code, message, ... }` table shape exposed to Lua.
//!
//! Reach for the re-exported items here when you need to inspect how a
//! universal [`Error`] appears in Lua ([`error_kind`] and [`error_fields`]),
//! convert a [`VfsError`] leaving the VFS into a universal [`Error`]
//! ([`make_store_error`] or [`make_store_failure_error`]), or format
//! operation-specific diagnostic text for a failed store operation
//! ([`store_error_message`] or [`store_error_message_for_glob`]). Pick
//! `error.rs` instead when constructing
//! non-store universal errors (Lua runtime, context exhaustion, quota, task,
//! tool-loop, or internal failures), placing errors on prompt lines, or
//! cleaning `mlua` error text.
//!
//! ## Table Shape
//!
//! Every failure that crosses into prompt Lua code - a shim argument error, a
//! Rust-raised error returned through the `(ok, result)` envelope, a caught
//! Engine callback failure, or a raised error such as `tool_loop_exhausted` -
//! is a Lua table with:
//!
//! - `kind`: the closed [`ErrorKind`] tag string to branch on.
//! - `code`: the stable [`ErrorCode`] tag string for finer matching.
//! - `message`: rendered by `error_table` from `error.prose` (prefixed with
//!   `file:line: ` when the error carries a location and is not
//!   [`ErrorCode::Internal`]). Because store errors set `error.prose` to
//!   `code.prose()`, store tables always show `code.prose()` unless
//!   `error.prose` is replaced.
//! - Optional kind-specific fields from [`error_fields`], such as `reason`,
//!   `finish_reason`, `name`, `task`, `tasks`, or the store fields listed on
//!   [`make_store_error`].
//!
//! ```text
//! { kind = "store", code = "not_found", message = "...", reason = "not_found", path = "notes.md" }
//! ```
//!
//! ## Automatic Behavior vs Caller Duties
//!
//! Inside a VM, `runvil-lua` handles the table plumbing automatically:
//!
//! - Installs one shared metatable per VM whose `__tostring` returns `message`
//!   and whose `__concat` joins both operands through `tostring`.
//! - Writes `kind` and `code` after extra fields so extra fields cannot shadow
//!   them.
//! - Normalizes caught values in the shim's `pcall` and `xpcall` wrappers so
//!   opaque `mlua` callback errors take the same table shape (and strips any
//!   internal Engine chunk-position prefix from plain raised strings).
//! - Retains an [`Error`] alongside every VM-built error table in a
//!   weak-keyed registry table so uncaught errors are recovered whole:
//!   `error_table` retains a clone of the source [`Error`], whereas
//!   `lua_error_table` retains a synthesized `LuaRuntime` [`Error`] rather
//!   than a cloned source error.
//!
//! Callers outside the VM are responsible for:
//!
//! - Branching on `kind`, `code`, and [`error_fields`] rather than parsing
//!   `message`.
//! - Choosing [`make_store_failure_error`] paired with [`store_error_message`]
//!   or [`store_error_message_for_glob`] when a store failure needs
//!   operation-specific diagnostic text; that replaces `Error::message` while
//!   leaving `Error::prose` unchanged. [`make_store_error`] alone sets
//!   `Error::message` to `error.to_string()`.

use std::borrow::Cow;
use std::num::NonZeroU32;

use mlua::{AnyUserData, Function, Lua, Table, Value};
use runvil_types::{Error, ErrorCode, ErrorFact, coordinates};
use runvil_vfs::{VfsError, VfsOp};
use serde_json::Value as Json;

use crate::error::{
    author_line, authored_at, call_line, failure_text, lua_text, make_internal_error,
    make_lua_runtime_error, prompt_file, root_cause, root_text,
};
use crate::program::{engine_position_len, first_prompt_line};

/// The registry key of the shared error metatable, which
/// [`install_metatable`] builds once per VM, so every error table on that
/// VM - Lua-built or Rust-built - shares the same identity and the
/// read-back can recognize it.
const METATABLE_REGISTRY: &str = "runvil.error_value.metatable";

/// The registry key of the VM's weak-keyed table from each error table
/// rendered from a universal error to that error, created on first use.
const RETAINED_REGISTRY: &str = "runvil.error_value.retained";

/// The name of the chunk that builds the `__concat` of the error
/// metatable. A chunk loaded with no name takes the Rust line that loads
/// it for one, which the rule on the position of an Engine chunk does not
/// read.
const CONCAT_CHUNK_NAME: &str = "@crates-engine/runvil-lua/src/error_value.rs";

/// The source of that `__concat`, which joins both sides as `tostring`
/// gives them.
const CONCAT_SOURCE: &str =
    "local tostring = tostring; return function(a, b) return tostring(a) .. tostring(b) end";

/// Closed vocabulary of failure kinds exposed in a Lua error table's `kind`
/// field.
///
/// Branch on `ErrorKind` (or its snake_case tag string via `Display`) rather
/// than parsing `message` prose. The set is fixed by the protocol: new
/// [`ErrorCode`] values classify into an existing variant instead of adding a
/// new tag.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ErrorKind {
    /// The model tool-call loop hit its iteration cap without a final reply
    /// (`"tool_loop_exhausted"`). Carries no extra fields.
    ToolLoopExhausted,
    /// A request overflowed the model's context window and compaction did not
    /// make it fit (`"context_exhausted"`). Includes `reason` when the error
    /// carries a string `ErrorFact::Reason`.
    ContextExhausted,
    /// The model returned a turn with no text and no tool calls
    /// (`"empty_model_reply"`). Includes `finish_reason` when the backend
    /// supplied a string `ErrorFact::FinishReason`.
    EmptyModelReply,
    /// A model round or catalog fetch failed for any reason other than an
    /// empty reply, missing model, or context exhaustion (`"model_failure"`):
    /// context overflow, rate limit, quota exhaustion, overload, refusal,
    /// timeout, transport, server error, rejection, malformed response,
    /// unavailability, or invalid parts. For [`ErrorCode::MalformedResponse`],
    /// includes `finish_reason` when the error carries a string
    /// `ErrorFact::FinishReason`; the other codes carry no extra fields.
    ModelFailure,
    /// A model round found no selected model and no prompt-wide default
    /// (`"model_required"`). Carries no extra fields.
    ModelRequired,
    /// The model requested a tool outside the section's advertised scope
    /// (`"out_of_scope_tool"`). Includes `name` when the error carries a string
    /// `ErrorFact::Name`.
    OutOfScopeTool,
    /// A script `tools.call` named an id that matches neither an adhoc tool nor
    /// a catalog tool in the run (`"unbound_tool"`). Includes `name` when the
    /// error carries a string `ErrorFact::Name`.
    UnboundTool,
    /// A script `tools.call` named a catalog tool reserved for model calls
    /// (`"model_only_tool"`). Includes `name` when the error carries a string
    /// `ErrorFact::Name`.
    ModelOnlyTool,
    /// A dispatched tool failed with a tool-level code (`"tool"`):
    /// `ToolInvalidArguments`, `ToolBackend`, `ToolTransport`, or `ToolOther`.
    /// Carries no extra fields.
    Tool,
    /// A task operation named a task the caller does not own or that does not
    /// exist (`"task_not_owned"`). Includes `task` when the error carries a
    /// string `ErrorFact::Task`.
    TaskNotOwned,
    /// A wait targeted a task whose result was already delivered once
    /// (`"task_consumed"`). Includes `task` when the error carries a string
    /// `ErrorFact::Task`.
    TaskConsumed,
    /// A chain ended while tasks it owns were still live (`"tasks_live"`).
    /// Includes `tasks`, the string task ids joined by `", "`, when
    /// `ErrorFact::Tasks` holds at least one non-empty string entry (when the
    /// joined string is non-empty).
    TasksLive,
    /// The run was canceled, the caller dropped a call the run was waiting on,
    /// or a wait delivered a task canceled by its owner (`"canceled"`). A
    /// canceled task (`ErrorCode::TaskCanceled`) includes `task` when the
    /// error carries a string `ErrorFact::Task`; a run cancel
    /// (`ErrorCode::Canceled`) carries no extra fields.
    Canceled,
    /// A store operation or store-access check failed (`"store"`). Includes
    /// `reason` (derived from `error.code.tag()`) plus any remaining keys
    /// present in `error.facts` (`path`, `valid_up_to`, `rule`, `anchor`, and
    /// `count`).
    Store,
    /// A Lua authoring, runtime, or prompt-argument (`args:` declaration)
    /// failure (`"lua"`): `LuaRuntime`, `InvalidValue`, `LuaCompile`,
    /// `LuaQuota`, `CallDepthExceeded`, `ArgsInvalid`, or `Substitution`. For
    /// `ErrorCode::InvalidValue`, includes `reason` when present as a string
    /// fact, and also `name` when `Error::is_unsupported_effort` is true; the
    /// other six codes carry no extra fields.
    Lua,
    /// An internal invariant violation or a failure outside the prompt that
    /// prompt code cannot act on (`"internal"`): frontmatter, structure,
    /// fence, version, tool schema, or tool set invalidity, determinism
    /// violations, unmet requirements, internal faults, stalled runs,
    /// stamp-limit exhaustion, recorder failures, or Plugin load failures.
    /// Unmet requirements include `reason` when supplied.
    Internal,
}

impl ErrorKind {
    /// Returns the `kind` string the Lua table holds.
    #[must_use]
    pub(crate) fn tag(self) -> &'static str {
        match self {
            ErrorKind::ToolLoopExhausted => "tool_loop_exhausted",
            ErrorKind::ContextExhausted => "context_exhausted",
            ErrorKind::EmptyModelReply => "empty_model_reply",
            ErrorKind::ModelFailure => "model_failure",
            ErrorKind::ModelRequired => "model_required",
            ErrorKind::OutOfScopeTool => "out_of_scope_tool",
            ErrorKind::UnboundTool => "unbound_tool",
            ErrorKind::ModelOnlyTool => "model_only_tool",
            ErrorKind::Tool => "tool",
            ErrorKind::TaskNotOwned => "task_not_owned",
            ErrorKind::TaskConsumed => "task_consumed",
            ErrorKind::TasksLive => "tasks_live",
            ErrorKind::Canceled => "canceled",
            ErrorKind::Store => "store",
            ErrorKind::Lua => "lua",
            ErrorKind::Internal => "internal",
        }
    }
}

impl std::fmt::Display for ErrorKind {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.tag())
    }
}

/// One extra field value placed on a Lua error table alongside `kind`, `code`,
/// and `message`.
///
/// Keeps integers numeric in Lua so fields such as a store anchor's `count` or
/// a UTF-8 error's `valid_up_to` do not get stringified.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ErrorField {
    /// A string-valued field (such as `reason`, `path`, `rule`, `anchor`,
    /// `name`, `finish_reason`, `task`, or `tasks`).
    String(String),
    /// A signed 64-bit integer field (such as a store anchor's `count` or a
    /// UTF-8 failure's `valid_up_to`).
    Integer(i64),
}

impl ErrorField {
    /// Returns the inner text for [`ErrorField::String`], or `None` for
    /// [`ErrorField::Integer`].
    ///
    /// Use this when inspecting string-valued fields such as `reason` or
    /// `path` without writing a `match`.
    #[must_use]
    pub fn as_str(&self) -> Option<&str> {
        match self {
            ErrorField::String(value) => Some(value),
            ErrorField::Integer(_) => None,
        }
    }
}

/// The kind a failure with `code` renders as. A model round's failure is
/// `model_failure`, or `empty_model_reply` for an empty reply, and a round
/// with no model is `make_model_required_error`; every Lua-phase failure, an exhausted
/// quota, the call-depth cap, and the arguments of an `execute` that the
/// executed prompt's declaration refuses included, is `lua`; a store
/// operation's own failure is `store`; a canceled task's delivery is
/// `canceled`, as any other cancel is; and a failure outside the prompt
/// the author cannot act on (a parse failure, a failed tool freeze, a
/// refused requirement, a make_determinism_error violation, a stalled run,
/// which ends the run before any Lua could catch it, an internal fault)
/// is `internal`.
fn kind_of(code: ErrorCode) -> ErrorKind {
    match code {
        ErrorCode::LuaRuntime
        | ErrorCode::InvalidValue
        | ErrorCode::LuaCompile
        | ErrorCode::LuaQuota
        | ErrorCode::CallDepthExceeded
        | ErrorCode::ArgsInvalid
        | ErrorCode::Substitution => ErrorKind::Lua,
        ErrorCode::ContextExhausted => ErrorKind::ContextExhausted,
        ErrorCode::EmptyReply => ErrorKind::EmptyModelReply,
        ErrorCode::ContextOverflow
        | ErrorCode::RateLimited
        | ErrorCode::QuotaExhausted
        | ErrorCode::Overloaded
        | ErrorCode::Refused
        | ErrorCode::Timeout
        | ErrorCode::Transport
        | ErrorCode::ServerError
        | ErrorCode::Rejected
        | ErrorCode::MalformedResponse
        | ErrorCode::Unavailable
        | ErrorCode::InvalidParts => ErrorKind::ModelFailure,
        ErrorCode::ModelRequired => ErrorKind::ModelRequired,
        ErrorCode::Canceled | ErrorCode::TaskCanceled => ErrorKind::Canceled,
        ErrorCode::ToolLoopExhausted => ErrorKind::ToolLoopExhausted,
        ErrorCode::TasksLive => ErrorKind::TasksLive,
        ErrorCode::TaskNotOwned => ErrorKind::TaskNotOwned,
        ErrorCode::TaskConsumed => ErrorKind::TaskConsumed,
        ErrorCode::OutOfScopeTool => ErrorKind::OutOfScopeTool,
        ErrorCode::UnboundTool => ErrorKind::UnboundTool,
        ErrorCode::ModelOnlyTool => ErrorKind::ModelOnlyTool,
        ErrorCode::ToolInvalidArguments
        | ErrorCode::ToolBackend
        | ErrorCode::ToolTransport
        | ErrorCode::ToolOther => ErrorKind::Tool,
        ErrorCode::NotFound
        | ErrorCode::AlreadyExists
        | ErrorCode::NotADirectory
        | ErrorCode::IsADirectory
        | ErrorCode::DirectoryNotEmpty
        | ErrorCode::NotUtf8
        | ErrorCode::InvalidPath
        | ErrorCode::InvalidRange
        | ErrorCode::Anchor
        | ErrorCode::PermissionDenied
        | ErrorCode::ApprovalRequired
        | ErrorCode::ScopeEnded
        | ErrorCode::ReadOnly
        | ErrorCode::OutsideRoot
        | ErrorCode::RootProtected
        | ErrorCode::CrossMount
        | ErrorCode::Io
        | ErrorCode::Unsupported
        | ErrorCode::Conflict
        | ErrorCode::Backend => ErrorKind::Store,
        ErrorCode::FrontmatterInvalid
        | ErrorCode::StructureInvalid
        | ErrorCode::FenceInvalid
        | ErrorCode::UnsupportedVersion
        | ErrorCode::ToolSchemaInvalid
        | ErrorCode::ToolSetsInvalid
        | ErrorCode::Determinism
        | ErrorCode::RequirementsUnmet
        | ErrorCode::Internal
        | ErrorCode::Stalled
        | ErrorCode::StampLimitExceeded
        | ErrorCode::RecorderFailed
        | ErrorCode::PluginLoadFailed => ErrorKind::Internal,
    }
}

/// The one string field a failure with `code` holds and the fact behind
/// it, which [`error_fields`] reads; `None` for a code whose table holds
/// no such field.
fn string_fact(code: ErrorCode) -> Option<(&'static str, ErrorFact)> {
    match code {
        ErrorCode::ContextExhausted | ErrorCode::RequirementsUnmet => {
            Some(("reason", ErrorFact::Reason))
        }
        ErrorCode::EmptyReply | ErrorCode::MalformedResponse => {
            Some(("finish_reason", ErrorFact::FinishReason))
        }
        ErrorCode::OutOfScopeTool | ErrorCode::UnboundTool | ErrorCode::ModelOnlyTool => {
            Some(("name", ErrorFact::Name))
        }
        ErrorCode::TaskNotOwned | ErrorCode::TaskConsumed | ErrorCode::TaskCanceled => {
            Some(("task", ErrorFact::Task))
        }
        _ => None,
    }
}

/// The fact `key` of `error` as the string field `name`, or nothing when
/// the fact is absent or not a string.
fn string_field(error: &Error, name: &str, key: ErrorFact) -> Vec<(String, ErrorField)> {
    error
        .facts
        .get(&key)
        .and_then(Json::as_str)
        .map(|value| vec![(name.to_owned(), ErrorField::String(value.to_owned()))])
        .unwrap_or_default()
}

/// The `Tasks` fact's ids as one string joined by `, `, the `tasks` field
/// of a `make_tasks_live_error` table.
fn joined_tasks(error: &Error) -> Option<String> {
    let Json::Array(tasks) = error.facts.get(&ErrorFact::Tasks)? else {
        return None;
    };
    let joined = tasks
        .iter()
        .filter_map(Json::as_str)
        .collect::<Vec<_>>()
        .join(", ");
    (!joined.is_empty()).then_some(joined)
}

/// Classifies a universal [`Error`] into the [`ErrorKind`] reported in a Lua
/// error table's `kind` field.
///
/// Classification depends only on `error.code`, so it is cheap and ignores
/// `error.facts`, `error.message`, and `error.prose`. Pair with
/// [`error_fields`] to recover the table's extra fields.
#[must_use]
pub fn error_kind(error: &Error) -> ErrorKind {
    kind_of(error.code)
}

/// Extracts the extra fields a universal [`Error`] places on its Lua error
/// table beside `kind`, `code`, and `message`.
///
/// Reads only the facts recognized for `error.code` and omits any expected fact
/// that is absent or has an unexpected JSON type:
///
/// - [`ErrorKind::Store`] errors emit `reason` (from `error.code.tag()`)
///   followed by any present `path`, `valid_up_to`, `rule`, `anchor`, and
///   `count` facts in that order (JSON strings become [`ErrorField::String`];
///   numbers convertible with `as_i64` become [`ErrorField::Integer`]).
/// - [`ErrorCode::InvalidValue`] emits `reason` when `ErrorFact::Reason` is a
///   string, plus `name` when `error.is_unsupported_effort()` is true.
/// - [`ErrorCode::TasksLive`] emits `tasks` with string entries of
///   `ErrorFact::Tasks` joined by `", "` when at least one non-empty string
///   entry is present (when the joined string is non-empty).
/// - [`ErrorCode::ContextExhausted`] and [`ErrorCode::RequirementsUnmet`]
///   emit `reason` (such as `model_absent` for a removed pin);
///   [`ErrorCode::EmptyReply`] and [`ErrorCode::MalformedResponse`] emit
///   `finish_reason`; [`ErrorCode::OutOfScopeTool`],
///   [`ErrorCode::UnboundTool`], and [`ErrorCode::ModelOnlyTool`] emit `name`;
///   [`ErrorCode::TaskNotOwned`], [`ErrorCode::TaskConsumed`], and
///   [`ErrorCode::TaskCanceled`] emit `task`.
/// - All other codes return an empty `Vec` regardless of what facts they carry.
#[must_use]
pub fn error_fields(error: &Error) -> Vec<(String, ErrorField)> {
    match error.code {
        ErrorCode::InvalidValue => {
            let mut fields = string_field(error, "reason", ErrorFact::Reason);
            if error.is_unsupported_effort() {
                fields.extend(string_field(error, "name", ErrorFact::Name));
            }
            fields
        }
        ErrorCode::TasksLive => joined_tasks(error)
            .map(|joined| vec![("tasks".to_owned(), ErrorField::String(joined))])
            .unwrap_or_default(),
        code if kind_of(code) == ErrorKind::Store => store_fact_fields(error),
        code => string_fact(code)
            .map(|(name, key)| string_field(error, name, key))
            .unwrap_or_default(),
    }
}

/// Each store field's name in a Lua error table beside the fact that holds
/// it in a universal error, in the order a table lists them.
const STORE_FACTS: [(&str, ErrorFact); 5] = [
    ("path", ErrorFact::Path),
    ("valid_up_to", ErrorFact::ValidUpTo),
    ("rule", ErrorFact::Rule),
    ("anchor", ErrorFact::Anchor),
    ("count", ErrorFact::Count),
];

/// Returns the code and the variant's own fields, without `reason`, in the
/// shape `make_store_error` documents.
fn store_error_parts(error: &VfsError) -> (ErrorCode, Vec<(String, ErrorField)>) {
    let path_field = |path: &str| vec![("path".to_owned(), ErrorField::String(path.to_owned()))];
    let integer = |value: usize| ErrorField::Integer(i64::try_from(value).unwrap_or(i64::MAX));
    match error {
        VfsError::NotFound { path } => (ErrorCode::NotFound, path_field(path)),
        VfsError::AlreadyExists { path } => (ErrorCode::AlreadyExists, path_field(path)),
        VfsError::NotADirectory { path } => (ErrorCode::NotADirectory, path_field(path)),
        VfsError::IsADirectory { path } => (ErrorCode::IsADirectory, path_field(path)),
        VfsError::DirectoryNotEmpty { path } => (ErrorCode::DirectoryNotEmpty, path_field(path)),
        VfsError::InvalidRange { path, .. } => (ErrorCode::InvalidRange, path_field(path)),
        VfsError::PermissionDenied { path, .. } => (ErrorCode::PermissionDenied, path_field(path)),
        VfsError::ApprovalRequired { path, .. } => (ErrorCode::ApprovalRequired, path_field(path)),
        VfsError::ScopeEnded { path } => (ErrorCode::ScopeEnded, path_field(path)),
        VfsError::ReadOnly { path } => (ErrorCode::ReadOnly, path_field(path)),
        VfsError::OutsideRoot { path, .. } => (ErrorCode::OutsideRoot, path_field(path)),
        VfsError::RootProtected { path } => (ErrorCode::RootProtected, path_field(path)),
        VfsError::CrossMount { path, .. } => (ErrorCode::CrossMount, path_field(path)),
        VfsError::Io { path, .. } => (ErrorCode::Io, path_field(path)),
        VfsError::Unsupported { path, .. } => (ErrorCode::Unsupported, path_field(path)),
        VfsError::Conflict { path, .. } => (ErrorCode::Conflict, path_field(path)),
        VfsError::NotUtf8 { path, valid_up_to } => (
            ErrorCode::NotUtf8,
            vec![
                ("path".to_owned(), ErrorField::String(path.clone())),
                ("valid_up_to".to_owned(), integer(*valid_up_to)),
            ],
        ),
        VfsError::InvalidPath { path, reason } => (
            ErrorCode::InvalidPath,
            vec![
                ("path".to_owned(), ErrorField::String(path.clone())),
                (
                    "rule".to_owned(),
                    ErrorField::String(reason.tag().to_owned()),
                ),
            ],
        ),
        VfsError::Anchor {
            path,
            anchor,
            count,
        } => (
            ErrorCode::Anchor,
            vec![
                ("path".to_owned(), ErrorField::String(path.clone())),
                ("anchor".to_owned(), ErrorField::String(anchor.clone())),
                ("count".to_owned(), integer(*count)),
            ],
        ),
        _ => (ErrorCode::Backend, Vec::new()),
    }
}

/// Returns the expected extra-field list for a [`VfsError`] as a Lua store
/// error table presents it: `reason` (from `error.tag()`) first, followed by
/// the variant's fields.
///
/// Available only in unit tests or with the `test-support` feature. Matches
/// [`error_fields`] on [`make_store_error`] for every explicitly matched
/// [`VfsError`] variant; an unmatched future variant emits `error.tag()` here,
/// whereas [`make_store_error`] collapses it to [`ErrorCode::Backend`] (so
/// [`error_fields`] emits `"backend"`).
#[cfg(any(test, feature = "test-support"))]
#[must_use]
pub fn store_error_value_fields(error: &VfsError) -> Vec<(String, ErrorField)> {
    let mut fields = vec![(
        "reason".to_owned(),
        ErrorField::String(error.tag().to_owned()),
    )];
    fields.extend(store_error_parts(error).1);
    fields
}

/// Converts a [`VfsError`] leaving the VFS into a universal [`Error`] ready for
/// [`error_kind`] and [`error_fields`].
///
/// Sets `code` to the matching store [`ErrorCode`] (or [`ErrorCode::Backend`]
/// for unmatched variants), `message` to `error.to_string()`, and `prose` to
/// `code.prose()`. Populates `error.facts` with the variant's fields:
///
/// - Most variants store only `ErrorFact::Path` (string, rendered in Lua as
///   `path`).
/// - [`VfsError::NotUtf8`] stores `ErrorFact::Path` (`path`, string) and
///   `ErrorFact::ValidUpTo` (`valid_up_to`, integer, clamped to `i64::MAX`).
/// - [`VfsError::InvalidPath`] stores `ErrorFact::Path` (`path`, string) and
///   `ErrorFact::Rule` (`rule`, string from `reason.tag()`).
/// - [`VfsError::Anchor`] stores `ErrorFact::Path` (`path`, string),
///   `ErrorFact::Anchor` (`anchor`, string), and `ErrorFact::Count` (`count`,
///   integer, clamped to `i64::MAX`).
/// - [`VfsError::Backend`] and any future unmatched variant store no facts.
///
/// `reason` is omitted from `error.facts` because [`error_fields`] derives it
/// from `error.code.tag()`. Pick [`make_store_failure_error`] instead when
/// replacing `Error::message` (diagnostic text) with custom text such as
/// [`store_error_message`]; `error.prose` (and the Lua table's `message`
/// field) remains `code.prose()`.
#[must_use]
pub fn make_store_error(error: &VfsError) -> Error {
    let (code, fields) = store_error_parts(error);
    let mut converted = Error::new(code, error.to_string(), code.prose());
    for (name, field) in fields {
        let Some(&(_, key)) = STORE_FACTS.iter().find(|(known, _)| *known == name) else {
            continue;
        };
        let value = match field {
            ErrorField::String(text) => Json::from(text),
            ErrorField::Integer(number) => Json::from(number),
        };
        converted.facts.insert(key, value);
    }
    converted
}

/// Converts a [`VfsError`] into a universal [`Error`] with `message` in place
/// of [`VfsError`]'s own display text.
///
/// Produces the same `code`, `prose`, and `facts` as [`make_store_error`], so
/// `error.prose` (and therefore the Lua error table's `message` field) stays
/// `code.prose()`. Use this instead of [`make_store_error`] when attaching
/// operation-specific diagnostic text for `error.message` from
/// [`store_error_message`] or [`store_error_message_for_glob`], or a
/// caller-specific message such as a scope-refusal failure.
#[must_use]
pub fn make_store_failure_error(cause: &VfsError, message: String) -> Error {
    let mut error = make_store_error(cause);
    error.message = message;
    error
}

/// Formats operation-specific diagnostic text for a failed store [`VfsOp`].
///
/// Delegates to [`store_error_message_for_glob`] with
/// `matches!(op, VfsOp::Glob { .. })`. Pick [`store_error_message_for_glob`]
/// instead when you only have that boolean and not the full [`VfsOp`].
#[must_use]
pub fn store_error_message(op: &VfsOp, error: &VfsError) -> String {
    store_error_message_for_glob(matches!(op, VfsOp::Glob { .. }), error)
}

/// Formats operation-specific diagnostic text for a failed store operation when
/// only whether the operation was a glob (`is_glob`) is known.
///
/// `is_glob` affects only [`VfsError::InvalidPath`], choosing
/// `"invalid glob pattern ..."` when `true` and `"invalid path ..."` when
/// `false`. For [`VfsError::Anchor`], distinguishes an empty anchor, zero
/// matches, and any non-zero count (which always prints
/// `occurs {count} times ... expected exactly one`, with no special-casing for
/// `count == 1`). Any future unmatched [`VfsError`] variant formats as
/// `"store operation failed"`. Pick [`store_error_message`] instead when you
/// already have a [`VfsOp`].
#[must_use]
pub fn store_error_message_for_glob(is_glob: bool, error: &VfsError) -> String {
    match error {
        VfsError::NotFound { path } => format!("file not found in store: {path}"),
        VfsError::AlreadyExists { path } => format!("file already exists in store: {path}"),
        VfsError::NotADirectory { path } => format!("not a directory in store: {path}"),
        VfsError::IsADirectory { path } => format!("is a directory in store: {path}"),
        VfsError::DirectoryNotEmpty { path } => format!("directory not empty in store: {path}"),
        VfsError::NotUtf8 { path, valid_up_to } => {
            format!("file in store is not UTF-8 after byte {valid_up_to}: {path}")
        }
        VfsError::InvalidPath { path, reason } => {
            if is_glob {
                format!("invalid glob pattern {path:?}: {reason}")
            } else {
                format!("invalid path {path:?}: {reason}")
            }
        }
        VfsError::InvalidRange { path, reason } => {
            format!("invalid line range for {path}: {reason}")
        }
        VfsError::Anchor {
            path,
            anchor,
            count,
        } => {
            if anchor.is_empty() {
                format!("str_replace requires a non-empty anchor: {path}")
            } else if *count == 0 {
                format!("anchor {anchor:?} was not found in {path}, expected exactly one")
            } else {
                format!(
                    "anchor {anchor:?} occurs {count} times in {path}, expected exactly one; \
                     include more surrounding text so it matches once"
                )
            }
        }
        VfsError::PermissionDenied { path, reason } => {
            format!("permission denied for store path {path}: {reason}")
        }
        VfsError::ApprovalRequired { path, reason } => {
            format!("store path {path} needs approval, which this run cannot give: {reason}")
        }
        VfsError::ScopeEnded { path } => format!(
            "store access ended: the run or tool call that owned it has ended, so {path} \
             can no longer be touched through it"
        ),
        VfsError::ReadOnly { path } => format!("store path is read-only: {path}"),
        VfsError::OutsideRoot { path, detail } => {
            format!("store path {path} is outside the mounted root: {detail}")
        }
        VfsError::RootProtected { path } => {
            format!("the store's mounted root cannot be removed, renamed, or replaced: {path}")
        }
        VfsError::CrossMount { path, detail } => {
            format!("store operation on {path} spans two mounts: {detail}")
        }
        VfsError::Io { path, message, .. } => format!("store I/O failure on {path}: {message}"),
        VfsError::Unsupported { path, detail } => {
            format!("unsupported store operation on {path}: {detail}")
        }
        VfsError::Conflict { path, detail } => format!("store conflict on {path}: {detail}"),
        VfsError::Backend { message } => format!("store backend failure: {message}"),
        _ => "store operation failed".to_owned(),
    }
}

/// Returns the fields a store failure's universal error renders into its
/// Lua error table, the inverse of [`make_store_error`].
fn store_fact_fields(error: &Error) -> Vec<(String, ErrorField)> {
    let mut fields = vec![(
        "reason".to_owned(),
        ErrorField::String(error.code.tag().to_owned()),
    )];
    for (name, key) in STORE_FACTS {
        let field = match error.facts.get(&key) {
            Some(Json::String(text)) => ErrorField::String(text.clone()),
            Some(value) => match value.as_i64() {
                Some(number) => ErrorField::Integer(number),
                None => continue,
            },
            None => continue,
        };
        fields.push((name.to_owned(), field));
    }
    fields
}

/// Returns the VM's shared error metatable.
fn metatable(lua: &Lua) -> mlua::Result<Table> {
    if let Value::Table(existing) = lua.named_registry_value::<Value>(METATABLE_REGISTRY)? {
        return Ok(existing);
    }
    let metatable = lua.create_table()?;
    let tostring = lua.create_function(|_lua, table: Table| table.raw_get::<Value>("message"))?;
    metatable.raw_set("__tostring", tostring)?;
    let concat = lua
        .load(CONCAT_SOURCE)
        .set_name(CONCAT_CHUNK_NAME)
        .call::<Function>(())?;
    metatable.raw_set("__concat", concat)?;
    crate::globals::pin_engine_metatable(lua, &metatable)?;
    lua.set_named_registry_value(METATABLE_REGISTRY, &metatable)?;
    Ok(metatable)
}

/// Returns the VM's table from each error table rendered from a universal
/// error to that error, creating it on first use. Its keys are weak, so a
/// retained error lives exactly as long as its table.
fn retained(lua: &Lua) -> mlua::Result<Table> {
    if let Value::Table(existing) = lua.named_registry_value::<Value>(RETAINED_REGISTRY)? {
        return Ok(existing);
    }
    let retained = lua.create_table()?;
    let weak = lua.create_table()?;
    weak.raw_set("__mode", "k")?;
    retained.set_metatable(Some(weak))?;
    lua.set_named_registry_value(RETAINED_REGISTRY, &retained)?;
    Ok(retained)
}

/// Renders a universal error as the Lua error table: the `kind`
/// [`error_kind`] names, the error's code, its `message`, and the
/// [`error_fields`] beside them, under the shared metatable.
pub(crate) fn error_table(lua: &Lua, error: &Error) -> mlua::Result<Table> {
    let table = lua.create_table()?;
    table.raw_set("message", &*message(error))?;
    for (name, value) in error_fields(error) {
        let value = match value {
            ErrorField::String(value) => Value::String(lua.create_string(value)?),
            ErrorField::Integer(value) => Value::Integer(value),
        };
        table.raw_set(name, value)?;
    }
    table.raw_set("kind", error_kind(error).tag())?;
    table.raw_set("code", error.code.tag())?;
    table.set_metatable(Some(metatable(lua)?))?;
    retained(lua)?.raw_set(&table, lua.create_any_userdata(error.clone())?)?;
    Ok(table)
}

/// The `message` of the error table of `error`.
fn message(error: &Error) -> Cow<'_, str> {
    match &error.at {
        Some(at) if error.code != ErrorCode::Internal => {
            Cow::Owned(format!("{}: {}", coordinates(at), error.prose))
        }
        _ => Cow::Borrowed(&error.prose),
    }
}

/// Reads back the universal error a raised value was rendered from, when
/// it is an error table built on this VM. Any other value is `None`.
pub(crate) fn retained_error(lua: &Lua, value: &Value) -> mlua::Result<Option<Error>> {
    let Value::Table(table) = value else {
        return Ok(None);
    };
    match retained(lua)?.raw_get::<Option<AnyUserData>>(table)? {
        Some(error) => Ok(Some(error.borrow::<Error>()?.clone())),
        None => Ok(None),
    }
}

/// Builds a `LuaRuntime` error table with `message` and retains its universal
/// [`Error`] in `RETAINED_REGISTRY` so [`retained_error`] recovers it if uncaught.
pub(crate) fn lua_error_table(lua: &Lua, message: &str) -> mlua::Result<Table> {
    let table = lua.create_table()?;
    table.raw_set("kind", ErrorKind::Lua.tag())?;
    table.raw_set("code", ErrorCode::LuaRuntime.tag())?;
    table.raw_set("message", message)?;
    table.set_metatable(Some(metatable(lua)?))?;
    let error = make_lua_runtime_error(message);
    retained(lua)?.raw_set(&table, lua.create_any_userdata(error)?)?;
    Ok(table)
}

/// Builds the VM's shared error metatable.
pub(crate) fn install_metatable(lua: &Lua) -> mlua::Result<()> {
    metatable(lua).map(drop)
}

/// A Rust callback's failure as the universal error its table renders.
fn classified(lua: &Lua, error: &mlua::Error) -> Error {
    let (failure, what) = match error.downcast_ref::<Error>() {
        Some(typed) => (typed.clone(), None),
        None => match root_cause(error) {
            root @ (mlua::Error::RuntimeError(_)
            | mlua::Error::SyntaxError { .. }
            | mlua::Error::MemoryError(_)
            | mlua::Error::BadArgument { .. }
            | mlua::Error::FromLuaConversionError { .. }
            | mlua::Error::UserDataTypeMismatch
            | mlua::Error::SerializeError(_)
            | mlua::Error::DeserializeError(_)
            | mlua::Error::ExternalError(_)) => (
                make_lua_runtime_error(lua_text(root)),
                Some(root_text(error)),
            ),
            root => return make_internal_error(root.to_string()),
        },
    };
    let line = traceback_line(error)
        .or_else(|| author_line(lua))
        .or_else(|| call_line(lua));
    authored_at(
        failure,
        &prompt_file(lua),
        line,
        what.as_deref().map(failure_text),
    )
}

/// The prompt line of the innermost author frame in the traceback mlua
/// took as a callback in `error` failed.
fn traceback_line(error: &mlua::Error) -> Option<NonZeroU32> {
    match error {
        mlua::Error::CallbackError { traceback, cause } => {
            traceback_line(cause).or_else(|| first_prompt_line(traceback))
        }
        mlua::Error::WithContext { cause, .. } => traceback_line(cause),
        _ => None,
    }
}

/// The text a Rust callback's failure prints as.
pub(crate) fn failure_message(lua: &Lua, failure: &mlua::Error) -> String {
    message(&classified(lua, failure)).into_owned()
}

/// Returns what `normalize_failure` returns for `value`.
pub(crate) fn normalized(lua: &Lua, value: Value) -> mlua::Result<Value> {
    match value {
        Value::Error(error) => Ok(Value::Table(error_table(lua, &classified(lua, &error))?)),
        Value::String(text) => {
            let position = engine_position_len(&text.as_bytes());
            if position == 0 {
                return Ok(Value::String(text));
            }
            let raised = lua.create_string(&text.as_bytes()[position..])?;
            Ok(Value::String(raised))
        }
        other => Ok(other),
    }
}

#[cfg(test)]
#[path = "error_value-tests.rs"]
mod tests;
