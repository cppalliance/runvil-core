//! The structured error value every failure takes when it reaches Lua.
//!
//! A failure that crosses into author code - a shim's own argument error,
//! a Rust-raised error answered through the `(ok, result)` envelope, a
//! Engine function's own failure (`tools.offer`, `models.get`, a `sys` or `var`
//! guard) caught by `pcall`, or a shim raise such as
//! `make_tool_loop_exhausted_error` - is one Lua table `{ kind, code, message, ... }`
//! under a shared metatable whose `__tostring` returns `message`. The
//! message is the failure's prose, the text an author may hand a model,
//! which a table rendered from a universal error placed on a prompt line
//! puts after that line's `file:line`; a caller that branches reads
//! `kind`, `code`, the stable tag of the failure's [`ErrorCode`], and the
//! kind's own fields (such as `reason` for `make_context_exhausted_error` and
//! `finish_reason` for `empty_model_reply`; [`error_fields`] gives them
//! all).
//!
//! [`ErrorKind`] names the closed vocabulary of kinds; [`error_kind`] and
//! [`error_fields`] render a universal error into the shape; and
//! [`normalized`] is what the shim's `pcall` and `xpcall` replacements
//! run a caught value through (so a Rust callback's failure, which mlua
//! raises as an opaque userdata, takes the same shape). A table rendered
//! from a universal error keeps that error beside it, which
//! [`retained_error`] reads back whole.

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

/// The closed vocabulary of failure kinds an author can branch on.
///
/// The tag is the `kind` string the Lua table holds; the set is fixed by
/// the protocol and a new failure classifies into one of these rather than
/// inventing a tag.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ErrorKind {
    /// The model tool loop ran its iteration cap without a final reply.
    ToolLoopExhausted,
    /// A request overflowed the model's context window and compaction did
    /// not make it fit; includes `reason`.
    ContextExhausted,
    /// The model returned a turn with no product; includes `finish_reason`
    /// when the backend supplied one.
    EmptyModelReply,
    /// A model round or a catalog fetch failed for any reason other than an
    /// empty reply: transport, backend, decode, or configuration.
    ModelFailure,
    /// A model round found no selected model and no prompt-wide default.
    ModelRequired,
    /// The model named a tool outside the section's advertised scope;
    /// includes `name`.
    OutOfScopeTool,
    /// A script `tools.call` named an id that is no adhoc tool and no
    /// catalog tool in the run; includes `name`.
    UnboundTool,
    /// A script `tools.call` named a catalog tool that only a model may
    /// call; includes `name`.
    ModelOnlyTool,
    /// A dispatched tool's own failure.
    Tool,
    /// A task operation named a task the caller does not own; includes
    /// `task`.
    TaskNotOwned,
    /// A task's result was already delivered once; includes `task`.
    TaskConsumed,
    /// A section ended while tasks it owns were still live; includes
    /// `tasks`, the ids joined by `, `.
    TasksLive,
    /// The run was canceled, the caller dropped a call the run was waiting
    /// on, or a wait delivered a task its owner canceled (that value
    /// includes `task`).
    Canceled,
    /// A store operation's own failure; includes `reason` and the
    /// [`VfsError`] variant's fields.
    Store,
    /// A Lua authoring or runtime failure: a compile error, a runtime error
    /// or memory refusal in author code, an Engine function's argument
    /// error (including a model selection, with `reason` and, for an
    /// unavailable literal level among active levels, `name = "effort"`), the arguments
    /// of an `execute` that the executed prompt's `args` declaration
    /// refuses, a failed substitution, the call-depth cap, or an exhausted
    /// Engine quota.
    Lua,
    /// An internal invariant was violated, or a failure outside the prompt the
    /// author cannot act on that has no kind of its own.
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

/// One field of an error table: a string or an integer, so a field like
/// a store anchor's `count` stays numeric in Lua instead of being
/// stringified.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ErrorField {
    /// A string-valued field.
    String(String),
    /// An integer-valued field (a store anchor's `count`, a UTF-8 failure's
    /// `valid_up_to`).
    Integer(i64),
}

impl ErrorField {
    /// The field's string value, when it is one.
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
        ErrorCode::ContextExhausted => Some(("reason", ErrorFact::Reason)),
        ErrorCode::EmptyReply => Some(("finish_reason", ErrorFact::FinishReason)),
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

/// Returns the kind a universal error's Lua error table names, which its
/// code classifies as.
#[must_use]
pub fn error_kind(error: &Error) -> ErrorKind {
    kind_of(error.code)
}

/// Returns the fields a universal error's Lua error table holds beside
/// `kind`, `code`, and `message`, from its facts.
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

/// Returns the full field set a store error value carries, `reason` first,
/// in the shape [`make_store_error`] documents.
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

/// Returns the universal error a store failure becomes where it leaves the
/// VFS: the code named after the variant, the variant's fields as facts under
/// the names a Lua error table gives them, the failure's display text as the
/// message, and the code's default prose.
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

/// The store failure `cause` with `message` in place of its own text.
#[must_use]
pub fn make_store_failure_error(cause: &VfsError, message: String) -> Error {
    let mut error = make_store_error(cause);
    error.message = message;
    error
}

/// The model-facing message for a failed store operation.
#[must_use]
pub fn store_error_message(op: &VfsOp, error: &VfsError) -> String {
    store_error_message_for_glob(matches!(op, VfsOp::Glob { .. }), error)
}

/// The model-facing message for a failed store operation when only whether the
/// operation was a glob (`is_glob`) is needed.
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
