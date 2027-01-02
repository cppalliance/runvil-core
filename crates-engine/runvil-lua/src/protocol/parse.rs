//! Validates a Lua value yielded by a suspended block coroutine into a typed
//! [`Request`] and classifies every failure before anything reaches the
//! scheduler.
//!
//! Reach for this module's public items ([`YieldParse`] and
//! [`Request::from_yield`]) when turning a raw yielded table from script space
//! into a suspending Engine call. From a [`crate::SectionVm`], prefer
//! [`crate::SectionVm::request_from_yield`] instead: it supplies the VM's Lua
//! state and takes the first value from the yielded `MultiValue` (defaulting to
//! `Value::Nil`). Call [`Request::from_yield`] directly when you already hold
//! `&mlua::Lua` and the single yielded `&mlua::Value`, such as in unit tests
//! constructing synthetic request tables. For the request vocabulary itself,
//! see [`Request`]; for resuming the coroutine with an outcome, use
//! [`crate::SectionVm::resume_block_coro_answer`] with [`super::Answer`].
//!
//! Every request table field (and each entry and field of a `tool_calls` array)
//! is read with `raw_get` so script-space metatables cannot intercept or forge
//! values; `join_any` reads its `tasks` members with `sequence_values`. Parsing
//! runs while the VM handle is live and copies or converts everything it keeps,
//! so nothing lifetime-bound escapes into [`Request`]. It separates two failure
//! kinds automatically:
//!
//! - **Malformed or direct yields** ([`YieldParse::Malformed`]): the yielded
//!   value is not a request table, has a missing, non-string, non-UTF-8, or
//!   unknown `op`, or has a shim-internal field of the wrong shape. Because the
//!   `coroutine` global is stripped from author code, only shims yield in a
//!   well-formed run; anything else fails the block with
//!   `"scripts may not yield directly"`.
//! - **Author-argument errors** ([`YieldParse::Refused`]): the request shape
//!   is valid for a shim call, but an argument the author supplied has the
//!   wrong type, encoding, or value. Returning this error as the call's answer
//!   lets the shim raise it at the call site, where an author `pcall` can catch
//!   it.
//!
//! Callers must branch on [`YieldParse`]: dispatch [`YieldParse::Request`],
//! resume [`YieldParse::Refused`] as an error answer through the shim without
//! treating it as a corrupted yield, and fail the block on
//! [`YieldParse::Malformed`] without mutating scheduler state.

use std::num::NonZeroU64;
use std::sync::Arc;
use std::time::Duration;

use mlua::{BorrowedStr, Lua, Value};
use runvil_engine_types::ids::TaskId;
use runvil_types::{Error, ModelBinding};
use runvil_vfs::VfsOp;

use super::NonEmpty;
use super::record::ToolCallRecord;
use super::request::{AdhocToolOutcome, ModelCall, Request};
use crate::data::data_of;
use crate::error::{self, make_lua_runtime_error};
use crate::json::{json_of, to_json};
use crate::messages::MessageList;
use crate::models::LuaModelHandle;
use crate::order::whole_i64;
use crate::section::{LibraryKey, resolve_section_target, scalar_return};
use crate::tools::{model_tool_name, tool_id};

/// The fixed failure for a yield that is not a well-formed request table.
///
/// The coroutine global is stripped from author reach, so the only yields in
/// a well-formed run are shim yields, which are well-formed by construction;
/// anything else is a hand-rolled or corrupted yield and fails the block as a
/// loud authoring error rather than confusing the driver.
const DIRECT_YIELD: &str = "scripts may not yield directly";

/// The fixed direct-yield failure.
fn make_direct_yield_error() -> Error {
    make_lua_runtime_error(DIRECT_YIELD)
}

/// How reading one request field failed.
enum FieldFailure {
    /// A shim-internal field was absent or unreadable: the shims set those
    /// fields by construction, so the yield is malformed.
    Malformed,
    /// An author-supplied argument had the wrong shape: the call's error,
    /// resumed as the answer so the shim raises it at the call site - an
    /// author `pcall` catches it.
    Argument(Error),
}

/// Frames one author-argument failure as the call's error.
fn call_error(message: String) -> FieldFailure {
    FieldFailure::Argument(make_lua_runtime_error(message))
}

/// Reads one author-supplied string value as UTF-8 text; invalid UTF-8 is
/// the call's error naming the argument.
fn call_text(
    value: &mlua::LuaString,
    name: &str,
) -> std::result::Result<BorrowedStr, FieldFailure> {
    match value.to_str() {
        Ok(text) => Ok(text),
        Err(_) => Err(call_error(error::not_utf8(name))),
    }
}

/// Borrows one required string for immediate parsing. Every wrong shape,
/// absent included, is the call's error, raised at the call site.
fn call_str(table: &mlua::Table, name: &str) -> std::result::Result<BorrowedStr, FieldFailure> {
    match table.raw_get::<Value>(name) {
        Ok(Value::String(value)) => call_text(&value, name),
        Ok(other) => Err(call_error(format!(
            "{name} must be a string, got {}",
            other.type_name()
        ))),
        Err(_) => Err(FieldFailure::Malformed),
    }
}

/// Copies a required string when the request keeps its text.
fn call_string(table: &mlua::Table, name: &str) -> std::result::Result<String, FieldFailure> {
    Ok(call_str(table, name)?.to_owned())
}

/// What the `args` of a `call`, an `execute`, or a spawn must be, the
/// text every refusal of another shape starts with.
const ARGS_SHAPE: &str = "args must be a table of named fields or a string";

/// Reads the author-supplied `args` of a `call`, an `execute`, or a
/// spawn, the arguments the chain it starts reads: absent or nil is
/// `None`, a string is that string, and a table of named fields is the
/// JSON object it converts to under the `json.encode` rules. Those rules
/// read a read-only view as the table it stands for, so the caller's own
/// `args` passes on as its data. An unmarked empty table is the empty
/// object. A list, a marked empty one included, a value of any other
/// type, and a table with no JSON form are each the call's error.
fn call_args(
    lua: &Lua,
    table: &mlua::Table,
) -> std::result::Result<Option<serde_json::Value>, FieldFailure> {
    match table.raw_get::<Value>("args") {
        Ok(Value::Nil) => Ok(None),
        Ok(Value::String(text)) => Ok(Some(serde_json::Value::String(
            call_text(&text, "args")?.to_owned(),
        ))),
        Ok(value @ Value::Table(_)) => match to_json(lua, "args", false, &value) {
            Ok(object @ serde_json::Value::Object(_)) => Ok(Some(object)),
            Ok(_) => Err(call_error(format!("{ARGS_SHAPE}, got a list"))),
            Err(error) => Err(FieldFailure::Argument(error::make_lua_error(error))),
        },
        Ok(other) => Err(call_error(format!(
            "{ARGS_SHAPE}, got {}",
            other.type_name()
        ))),
        Err(_) => Err(FieldFailure::Malformed),
    }
}

/// Reads one shim-produced optional string field: absent or nil is `None`,
/// a string is `Some`, and any other shape is a malformed yield.
fn shim_optional_string(
    table: &mlua::Table,
    name: &str,
) -> std::result::Result<Option<String>, FieldFailure> {
    match table.raw_get::<Value>(name) {
        Ok(Value::Nil) => Ok(None),
        Ok(Value::String(value)) => match value.to_str() {
            Ok(text) => Ok(Some(text.to_owned())),
            Err(_) => Err(FieldFailure::Malformed),
        },
        Ok(_) | Err(_) => Err(FieldFailure::Malformed),
    }
}

/// Reads one shim-produced optional integer field: absent or nil is
/// `None`, an integer within `u32` range is `Some`, and any other shape (a
/// float included) is a malformed yield.
fn shim_optional_u32(
    table: &mlua::Table,
    name: &str,
) -> std::result::Result<Option<u32>, FieldFailure> {
    match table.raw_get::<Value>(name) {
        Ok(Value::Nil) => Ok(None),
        Ok(Value::Integer(value)) => match u32::try_from(value) {
            Ok(value) => Ok(Some(value)),
            Err(_) => Err(FieldFailure::Malformed),
        },
        Ok(_) | Err(_) => Err(FieldFailure::Malformed),
    }
}

/// Reads the shim-produced `var` snapshot: an opaque [`crate::var::VarSnapshot`]
/// userdata cloned by `Arc` in O(1), or a plain JSON-representable table for
/// synthetic protocol tests.
fn shim_var(
    lua: &Lua,
    table: &mlua::Table,
) -> std::result::Result<Arc<serde_json::Value>, FieldFailure> {
    match table.raw_get::<Value>("var") {
        Ok(Value::UserData(ud)) => ud
            .borrow::<crate::var::VarSnapshot>()
            .map(|snapshot| Arc::clone(&snapshot.0))
            .map_err(|_| FieldFailure::Malformed),
        Ok(value @ Value::Table(_)) => json_of(lua, value)
            .map(Arc::new)
            .map_err(|_| FieldFailure::Malformed),
        Ok(_) | Err(_) => Err(FieldFailure::Malformed),
    }
}

/// Reads the author-supplied `target` of a `call` or `spawn`; a non-string
/// target fails as `resolve_section_target` fails.
fn call_target(table: &mlua::Table) -> std::result::Result<String, FieldFailure> {
    match table.raw_get::<Value>("target") {
        Ok(value) => resolve_section_target(value)
            .map_err(|error| FieldFailure::Argument(error::make_lua_error(error))),
        Err(_) => Err(FieldFailure::Malformed),
    }
}

/// The classified outcome of validating one yielded value at the resume
/// boundary.
///
/// One instance tells the caller whether to dispatch a suspending call, hand an
/// author-argument error back to the shim so it raises at the call site, or
/// fail the block because the yield itself is malformed. Use this enum to keep
/// script-space mistakes catchable by `pcall` while failing corrupted or direct
/// yields loudly without mutating scheduler state.
///
/// Returned by [`Request::from_yield`] and
/// [`crate::SectionVm::request_from_yield`]. Match all three variants: dispatch
/// [`YieldParse::Request`], resume [`YieldParse::Refused`] as an error answer
/// for the calling shim, and fail the block on [`YieldParse::Malformed`].
#[derive(Debug)]
pub enum YieldParse {
    /// A validated suspending call, ready for the scheduler to dispatch.
    ///
    /// Choose this branch to execute the requested operation and later resume
    /// the coroutine with the resulting [`super::Answer`] or error. Argument
    /// shapes and shim-internal fields have already been checked; runtime
    /// checks (such as store line bounds, non-empty chat lists, or task
    /// ownership) still happen during dispatch.
    Request(Request),
    /// A well-formed shim call whose author-supplied argument failed
    /// validation.
    ///
    /// Holds the typed [`Error`] to resume into the coroutine as the call's
    /// answer. The shim raises this error at the script call site, where an
    /// author `pcall` can catch it. Handle this separately from
    /// [`YieldParse::Malformed`] so ordinary script mistakes behave like call
    /// errors rather than failing the block.
    Refused(Error),
    /// A yielded value that is not a well-formed request table.
    ///
    /// Holds the fixed runtime [`Error`] with message
    /// `"scripts may not yield directly"`. Produced for non-tables, missing,
    /// non-string, non-UTF-8, or unknown `op` values, and malformed
    /// shim-internal fields. Fail the block with this error without mutating
    /// scheduler state; avoid resuming it as a catchable call error.
    Malformed(Error),
}

impl Request {
    /// Validates a single yielded value into a [`YieldParse`] outcome while the
    /// VM handle is live.
    ///
    /// Prefer [`crate::SectionVm::request_from_yield`] when driving a
    /// [`crate::SectionVm`], since it extracts the first value from the
    /// yielded `MultiValue` and supplies the VM's Lua state. Call this method
    /// directly when you already hold `&mlua::Lua` and the single yielded
    /// `&mlua::Value`, such as in unit tests building synthetic request tables.
    ///
    /// Request table fields (and `tool_calls` array entries and their fields)
    /// are read with `raw_get` so script-space metatables cannot intercept or
    /// forge them. The parser dispatches on the `op` string across the
    /// suspending operations and converts or clones every retained value so
    /// nothing borrows from `lua`. `join_any` reads its `tasks` members via
    /// `sequence_values`.
    ///
    /// Automatic classification rules:
    ///
    /// - Non-tables, missing, non-string, non-UTF-8, or unknown `op` values,
    ///   and shim-internal fields of the wrong shape (such as an invalid `var`,
    ///   `messages`, `calls`, `tasks`, `from`, or `ok` field, a mismatched
    ///   `call_id` and `turn` pair, or a `concurrency` `limit` that is
    ///   negative, zero, non-finite, non-integral, or non-numeric) become
    ///   [`YieldParse::Malformed`] with `"scripts may not yield directly"`.
    /// - Author-supplied argument errors become [`YieldParse::Refused`] so the
    ///   shim can raise them at the call site where `pcall` can catch them.
    ///   Notable cases: a non-string or non-UTF-8 `call` or `spawn` `target`
    ///   keeps `resolve_section_target`'s error; `args` for `call`, `execute`,
    ///   or `spawn` accepts nil, a string, or a table converting to a JSON
    ///   object (rejecting lists, including marked empty ones, and non-JSON
    ///   tables); `timer` rejects seconds values no `Duration` can hold;
    ///   `concurrency` rejects a finite whole floating-point `limit` at or
    ///   above 2^64; `store` rejects unknown `store_op` values and bad argument
    ///   shapes while leaving line-range checks to execution; and `join_any`
    ///   refuses non-UTF-8 or unparseable task ids inside an otherwise valid
    ///   `tasks` table or optional `timer` string.
    /// - For `adhoc_tool_done`, a bad handler return value (or a non-string
    ///   rejection reason when `rejected` is true) produces
    ///   [`YieldParse::Request`] carrying [`AdhocToolOutcome::BadReturn`]
    ///   rather than [`YieldParse::Refused`].
    ///
    /// Parsing leaves scheduler state untouched. For a model-issued
    /// `tool_call` (one with `call_id`) and each entry of `tool_calls`, reading
    /// `ModelToolArgs` userdata consumes it with `take` before validating
    /// `turn` or later entries; if parsing fails afterward or `from_yield` is
    /// called a second time on the same Lua table, the consumed entry fails
    /// with [`YieldParse::Refused`], so retrying on that table is not safe.
    ///
    /// Caller duties: match the returned [`YieldParse`] and dispatch
    /// [`YieldParse::Request`], resume [`YieldParse::Refused`] as an error
    /// answer through the shim, or fail the block on [`YieldParse::Malformed`]
    /// without mutating scheduler state.
    pub fn from_yield(lua: &Lua, yielded: &Value) -> YieldParse {
        let Value::Table(table) = yielded else {
            return YieldParse::Malformed(make_direct_yield_error());
        };
        let Ok(Value::String(op_value)) = table.raw_get::<Value>("op") else {
            return YieldParse::Malformed(make_direct_yield_error());
        };
        let Ok(op) = op_value.to_str() else {
            return YieldParse::Malformed(make_direct_yield_error());
        };
        match &*op {
            "infer" => classify(parse_infer(table)),
            "call" => classify(parse_call(lua, table)),
            "execute" => classify(parse_execute(lua, table)),
            "spawn" => classify(parse_spawn(lua, table)),
            "timer" => classify(parse_timer(table)),
            "join_any" => classify(parse_join_any(table)),
            "ready" => classify(parse_ready(table)),
            "status" => classify(parse_status(table)),
            "pending" => YieldParse::Request(Request::Pending),
            "note" => classify(parse_note(table)),
            "receive" => YieldParse::Request(Request::Receive),
            "try_receive" => YieldParse::Request(Request::TryReceive),
            "send" => classify(parse_send(table)),
            "reply" => classify(parse_reply(table)),
            "arrivals" => YieldParse::Request(Request::Arrivals),
            "concurrency" => classify(parse_concurrency(table)),
            "cancel" => classify(parse_cancel(table)),
            "cancel_timer" => classify(parse_cancel_timer(table)),
            "tool_call" => classify(parse_tool_call(lua, table)),
            "tool_calls" => classify(parse_tool_calls(lua, table)),
            "adhoc_tool_done" => match parse_adhoc_tool_done(table) {
                Some(request) => YieldParse::Request(request),
                None => YieldParse::Malformed(make_direct_yield_error()),
            },
            "chat" => classify(parse_chat(table)),
            "store" => classify(parse_store(table)),
            "model_available" => classify(parse_model_available(lua, table)),
            "model_get_all" => classify(parse_model_get_all(table)),
            "model_get" => classify(parse_model_select(lua, table, "models.get", false)),
            "model_use" => classify(parse_model_select(lua, table, "models.use", true)),
            "model_current" => YieldParse::Request(Request::ModelCurrent),
            _ => YieldParse::Malformed(make_direct_yield_error()),
        }
    }
}

/// Maps one per-op parse to the boundary outcome: a validated request, an
/// author-argument failure as the call's error, or a malformed yield.
fn classify(parsed: std::result::Result<Request, FieldFailure>) -> YieldParse {
    match parsed {
        Ok(request) => YieldParse::Request(request),
        Err(FieldFailure::Argument(error)) => YieldParse::Refused(error),
        Err(FieldFailure::Malformed) => YieldParse::Malformed(make_direct_yield_error()),
    }
}

/// Parses an `infer` request: the author-supplied `prompt` and the
/// optional handle `call_handle` reads.
fn parse_infer(table: &mlua::Table) -> std::result::Result<Request, FieldFailure> {
    let prompt = call_string(table, "prompt")?;
    let binding = call_handle(table, "models.infer")?;
    Ok(Request::Infer { prompt, binding })
}

fn parse_argc(table: &mlua::Table) -> std::result::Result<usize, FieldFailure> {
    match table.raw_get::<Value>("argc") {
        Ok(Value::Integer(n)) => usize::try_from(n).map_err(|_| FieldFailure::Malformed),
        _ => Err(FieldFailure::Malformed),
    }
}

fn parse_model_available(
    lua: &Lua,
    table: &mlua::Table,
) -> std::result::Result<Request, FieldFailure> {
    let argc = parse_argc(table)?;
    let filter = table
        .raw_get::<Value>("kind")
        .map_err(|_| FieldFailure::Malformed)?;
    let kind =
        crate::models::parse_kind_filter(lua, filter, argc).map_err(FieldFailure::Argument)?;
    Ok(Request::ModelAvailable { kind })
}

fn parse_model_get_all(table: &mlua::Table) -> std::result::Result<Request, FieldFailure> {
    let argc = parse_argc(table)?;
    let name = table
        .raw_get::<Value>("name")
        .map_err(|_| FieldFailure::Malformed)?;
    let name = crate::models::parse_role_name(name, argc).map_err(FieldFailure::Argument)?;
    Ok(Request::ModelGetAll { name })
}

fn parse_model_select(
    lua: &Lua,
    table: &mlua::Table,
    function: &str,
    set_current: bool,
) -> std::result::Result<Request, FieldFailure> {
    let argc = parse_argc(table)?;
    let target = table
        .raw_get::<Value>("target")
        .map_err(|_| FieldFailure::Malformed)?;
    let options = table
        .raw_get::<Value>("options")
        .map_err(|_| FieldFailure::Malformed)?;
    let (target, changes, reset_thinking) =
        crate::models::parse_select_args(lua, function, target, options, argc)
            .map_err(FieldFailure::Argument)?;
    Ok(Request::ModelSelect {
        target,
        changes,
        reset_thinking,
        set_current,
    })
}

/// Reads the optional model handle of `models.infer` or `models.loop` off
/// the request's `handle` field, which the shim sets from the call's
/// leading handle: absent or nil is `None`, a
/// model handle's userdata is its frozen [`ModelBinding`] cloned out of
/// its borrow while the VM handle is live, and any other value is the
/// call's error naming the call, since the handle is author-supplied.
fn call_handle(
    table: &mlua::Table,
    call: &str,
) -> std::result::Result<Option<ModelBinding>, FieldFailure> {
    match table.raw_get::<Value>("handle") {
        Ok(Value::Nil) => Ok(None),
        Ok(Value::UserData(userdata)) => match userdata.borrow::<LuaModelHandle>() {
            Ok(handle) => Ok(Some(handle.binding().clone())),
            Err(_) => Err(call_error(format!("{call} handle must be a model handle"))),
        },
        Ok(other) => Err(call_error(format!(
            "{call} handle must be a model handle, got {}",
            other.type_name()
        ))),
        Err(_) => Err(FieldFailure::Malformed),
    }
}

/// Parses a `call` request: the author-supplied `target` and `args`,
/// plus the shim-produced `var` snapshot.
fn parse_call(lua: &Lua, table: &mlua::Table) -> std::result::Result<Request, FieldFailure> {
    let target = call_target(table)?;
    let args = call_args(lua, table)?;
    let var = shim_var(lua, table)?;
    let from = shim_from(table)?;
    Ok(Request::Call {
        target,
        args,
        var,
        from,
    })
}

/// Parses an `execute` request: the author-supplied `name` and `args`.
fn parse_execute(lua: &Lua, table: &mlua::Table) -> std::result::Result<Request, FieldFailure> {
    let name = call_string(table, "name")?;
    let args = call_args(lua, table)?;
    Ok(Request::Execute { name, args })
}

/// Reads the shim-produced `from` of a `call` or `spawn`: the identity of
/// the library whose code made the call, absent for a section's own code.
fn shim_from(table: &mlua::Table) -> std::result::Result<Option<LibraryKey>, FieldFailure> {
    Ok(shim_optional_string(table, "from")?.map(LibraryKey::new))
}

/// Parses a `chat` request: the optional `handle` and the `messages` list.
fn parse_chat(table: &mlua::Table) -> std::result::Result<Request, FieldFailure> {
    let binding = call_handle(table, "models.loop")?;
    let list = match table.raw_get::<Value>("messages") {
        Ok(Value::UserData(userdata)) => userdata
            .borrow::<MessageList>()
            .map(|list| MessageList::clone(&list))
            .map_err(|_| FieldFailure::Malformed)?,
        Ok(_) | Err(_) => return Err(FieldFailure::Malformed),
    };
    Ok(Request::Chat { list, binding })
}

/// Reads one author-supplied optional line bound: absent or nil is `None`,
/// an integer (or a float with an integral value) is `Some`, any other shape
/// is the call's error.
fn call_optional_line(
    table: &mlua::Table,
    name: &str,
) -> std::result::Result<Option<i64>, FieldFailure> {
    match table.raw_get::<Value>(name) {
        Ok(Value::Nil) => Ok(None),
        Ok(other) => whole_i64(&other).map(Some).ok_or_else(|| {
            call_error(format!(
                "{name} must be an integer, got {}",
                other.type_name()
            ))
        }),
        Err(_) => Err(FieldFailure::Malformed),
    }
}

/// Parses a `store` request: the operation name and its author-supplied
/// arguments.
fn parse_store(table: &mlua::Table) -> std::result::Result<Request, FieldFailure> {
    let op = call_str(table, "store_op")?;
    let op = match &*op {
        "write" => VfsOp::Write {
            path: call_string(table, "path")?,
            contents: call_string(table, "contents")?.into_bytes(),
        },
        "append" => VfsOp::Append {
            path: call_string(table, "path")?,
            contents: call_string(table, "contents")?.into_bytes(),
        },
        "read" => VfsOp::Read {
            path: call_string(table, "path")?,
            start: call_optional_line(table, "start")?,
            end: call_optional_line(table, "end")?,
        },
        "read_numbered" => VfsOp::ReadNumbered {
            path: call_string(table, "path")?,
            start: call_optional_line(table, "start")?,
            end: call_optional_line(table, "end")?,
        },
        "str_replace" => VfsOp::StrReplace {
            path: call_string(table, "path")?,
            old: call_string(table, "old")?,
            new: call_string(table, "new")?,
        },
        "delete" => VfsOp::Delete {
            path: call_string(table, "path")?,
        },
        "glob" => VfsOp::Glob {
            pattern: call_string(table, "pattern")?,
        },
        "exists" => VfsOp::Exists {
            path: call_string(table, "path")?,
        },
        other => {
            return Err(call_error(format!("unknown store operation {other:?}")));
        }
    };
    Ok(Request::Store { op })
}

/// Parses one task id string.
fn parse_task_id(text: &str) -> std::result::Result<TaskId, FieldFailure> {
    match text.parse() {
        Ok(task) => Ok(task),
        Err(error) => Err(call_error(format!(
            "`{text}` is not a task id such as `0.1`: {error}"
        ))),
    }
}

/// Reads the author-supplied `task` id off the request table.
fn call_task(table: &mlua::Table) -> std::result::Result<TaskId, FieldFailure> {
    parse_task_id(&call_str(table, "task")?)
}

/// Parses a `spawn` request.
fn parse_spawn(lua: &Lua, table: &mlua::Table) -> std::result::Result<Request, FieldFailure> {
    let target = call_target(table)?;
    let args = call_args(lua, table)?;
    let item = match table.raw_get::<Value>("item") {
        Ok(Value::Nil) => None,
        Ok(value @ (Value::Function(_) | Value::UserData(_) | Value::Thread(_))) => {
            return Err(call_error(format!(
                "item must be JSON data, got {}",
                value.type_name()
            )));
        }
        Ok(value) => match data_of(lua, value) {
            Ok(item) => Some(item),
            Err(error) => {
                return Err(call_error(format!(
                    "item must be a JSON-representable value: {error}"
                )));
            }
        },
        Err(_) => return Err(FieldFailure::Malformed),
    };
    let index = match table.raw_get::<Value>("index") {
        Ok(Value::Nil) => None,
        Ok(Value::Integer(index)) => match u64::try_from(index) {
            Ok(index) => Some(index),
            Err(_) => {
                return Err(call_error(format!(
                    "index must be a non-negative integer, got {index}"
                )));
            }
        },
        Ok(other) => {
            return Err(call_error(format!(
                "index must be a non-negative integer, got {}",
                other.type_name()
            )));
        }
        Err(_) => return Err(FieldFailure::Malformed),
    };
    let var = shim_var(lua, table)?;
    let from = shim_from(table)?;
    Ok(Request::Spawn {
        target,
        args,
        item,
        index,
        var,
        from,
    })
}

/// Parses a `timer` request.
fn parse_timer(table: &mlua::Table) -> std::result::Result<Request, FieldFailure> {
    let seconds = match table.raw_get::<Value>("seconds") {
        Ok(Value::Number(seconds)) => seconds,
        #[expect(
            clippy::cast_precision_loss,
            reason = "a duration in seconds needs no more than f64 precision"
        )]
        Ok(Value::Integer(seconds)) => seconds as f64,
        Ok(other) => {
            return Err(call_error(format!(
                "timeout must be a number, got {}",
                other.type_name()
            )));
        }
        Err(_) => return Err(FieldFailure::Malformed),
    };
    match Duration::try_from_secs_f64(seconds) {
        Ok(duration) => Ok(Request::Timer { duration }),
        Err(_) => Err(call_error(format!(
            "timeout must be a non-negative finite number of seconds, got {seconds}"
        ))),
    }
}

/// Parses a `join_any` request.
fn parse_join_any(table: &mlua::Table) -> std::result::Result<Request, FieldFailure> {
    let Ok(Value::Table(set)) = table.raw_get::<Value>("tasks") else {
        return Err(FieldFailure::Malformed);
    };
    let mut tasks = Vec::new();
    for member in set.sequence_values::<Value>() {
        let Ok(Value::String(text)) = member else {
            return Err(FieldFailure::Malformed);
        };
        let Ok(text) = text.to_str() else {
            return Err(call_error(error::not_utf8("task")));
        };
        tasks.push(parse_task_id(&text)?);
    }
    let Some(tasks) = NonEmpty::from_vec(tasks) else {
        return Err(FieldFailure::Malformed);
    };
    let timer = match table.raw_get::<Value>("timer") {
        Ok(Value::Nil) => None,
        Ok(Value::String(text)) => {
            let Ok(text) = text.to_str() else {
                return Err(call_error(error::not_utf8("task")));
            };
            Some(parse_task_id(&text)?)
        }
        _ => return Err(FieldFailure::Malformed),
    };
    Ok(Request::JoinAny { tasks, timer })
}

/// Parses a `ready` request: the one task id.
fn parse_ready(table: &mlua::Table) -> std::result::Result<Request, FieldFailure> {
    Ok(Request::Ready {
        task: call_task(table)?,
    })
}

/// Parses a `status` request: the one task id.
fn parse_status(table: &mlua::Table) -> std::result::Result<Request, FieldFailure> {
    Ok(Request::Status {
        task: call_task(table)?,
    })
}

/// Parses a `cancel` request: the one task id.
fn parse_cancel(table: &mlua::Table) -> std::result::Result<Request, FieldFailure> {
    Ok(Request::Cancel {
        task: call_task(table)?,
    })
}

/// Parses an internal `cancel_timer` request: the one timer id.
fn parse_cancel_timer(table: &mlua::Table) -> std::result::Result<Request, FieldFailure> {
    Ok(Request::CancelTimer {
        task: call_task(table)?,
    })
}

/// Parses a `note` request: the author-supplied `text`.
fn parse_note(table: &mlua::Table) -> std::result::Result<Request, FieldFailure> {
    Ok(Request::Note {
        text: call_string(table, "text")?,
    })
}

/// Parses a `send` request: the one task id, then the author-supplied `text`.
fn parse_send(table: &mlua::Table) -> std::result::Result<Request, FieldFailure> {
    Ok(Request::Send {
        task: call_task(table)?,
        text: call_string(table, "text")?,
    })
}

/// Parses a `reply` request.
fn parse_reply(table: &mlua::Table) -> std::result::Result<Request, FieldFailure> {
    let Ok(value) = table.raw_get::<Value>("value") else {
        return Err(FieldFailure::Malformed);
    };
    match scalar_return(Some(value)) {
        Ok(text) => Ok(Request::Reply {
            text: text.unwrap_or_default(),
        }),
        Err(error) => Err(FieldFailure::Argument(error)),
    }
}

/// Parses a `concurrency` request.
fn parse_concurrency(table: &mlua::Table) -> std::result::Result<Request, FieldFailure> {
    let limit = match table.raw_get::<Value>("limit") {
        Ok(Value::Nil) => None,
        Ok(Value::Integer(limit)) => match u64::try_from(limit).ok().and_then(NonZeroU64::new) {
            Some(limit) => Some(limit),
            None => return Err(FieldFailure::Malformed),
        },
        Ok(Value::Number(limit)) => {
            if limit.fract() != 0.0 || limit < 1.0 {
                return Err(FieldFailure::Malformed);
            }
            if limit >= 18_446_744_073_709_551_616.0 {
                return Err(call_error(format!(
                    "concurrency limit must be a positive whole number in 64-bit range, got {limit}"
                )));
            }
            #[expect(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "the value is checked integral, at least 1, and below 2^64 before the cast"
            )]
            let converted = limit as u64;
            NonZeroU64::new(converted)
        }
        Ok(_) | Err(_) => return Err(FieldFailure::Malformed),
    };
    Ok(Request::Concurrency { limit })
}

/// The fields of one parsed `tool_call` table.
struct ToolCallFields {
    alias: String,
    args: serde_json::Value,
    call_id: Option<String>,
    turn: Option<u32>,
}

/// Parses a `tools.call` request.
fn parse_tool_call(lua: &Lua, table: &mlua::Table) -> std::result::Result<Request, FieldFailure> {
    let call_id = shim_optional_string(table, "call_id")?;
    let ToolCallFields {
        alias,
        args,
        call_id,
        turn,
    } = read_tool_call(lua, table, call_id)?;
    let model = match (call_id, turn) {
        (Some(call_id), Some(turn)) => Some(ModelCall { call_id, turn }),
        (None, None) => None,
        (Some(_), None) | (None, Some(_)) => return Err(FieldFailure::Malformed),
    };
    Ok(Request::ToolCall { alias, args, model })
}

/// Reads a `tool_call` table.
fn read_tool_call(
    lua: &Lua,
    table: &mlua::Table,
    call_id: Option<String>,
) -> std::result::Result<ToolCallFields, FieldFailure> {
    let decode = if call_id.is_some() {
        model_tool_name
    } else {
        tool_id
    };
    let alias = match table.raw_get::<Value>("alias") {
        Ok(value) => decode(&value).map_err(|error| call_error(error.to_string()))?,
        Err(_) => return Err(FieldFailure::Malformed),
    };
    let args = match table.raw_get::<Value>("args") {
        Ok(Value::Nil) => serde_json::Value::Object(serde_json::Map::new()),
        Ok(Value::UserData(userdata)) if call_id.is_some() => {
            match userdata.take::<crate::models_loop::ModelToolArgs>() {
                Ok(crate::models_loop::ModelToolArgs(args)) => args,
                Err(_) => {
                    return Err(call_error("args must be a table, got userdata".to_owned()));
                }
            }
        }
        Ok(value @ Value::Table(_)) => match data_of(lua, value) {
            Ok(args) => args,
            Err(error) => {
                return Err(call_error(format!(
                    "args must be a JSON-representable table: {error}"
                )));
            }
        },
        Ok(other) => {
            return Err(call_error(format!(
                "args must be a table, got {}",
                other.type_name()
            )));
        }
        Err(_) => return Err(FieldFailure::Malformed),
    };
    let turn = shim_optional_u32(table, "turn")?;
    Ok(ToolCallFields {
        alias,
        args,
        call_id,
        turn,
    })
}

/// Parses a `tool_calls` request.
fn parse_tool_calls(lua: &Lua, table: &mlua::Table) -> std::result::Result<Request, FieldFailure> {
    let Some(turn) = shim_optional_u32(table, "turn")? else {
        return Err(FieldFailure::Malformed);
    };
    let Ok(Value::Table(entries)) = table.raw_get::<Value>("calls") else {
        return Err(FieldFailure::Malformed);
    };
    let calls = (1..=entries.raw_len())
        .map(|index| {
            let Ok(Value::Table(entry)) = entries.raw_get::<Value>(index) else {
                return Err(FieldFailure::Malformed);
            };
            let Some(call_id) = shim_optional_string(&entry, "call_id")? else {
                return Err(FieldFailure::Malformed);
            };
            let ToolCallFields {
                alias,
                args,
                call_id: Some(id),
                ..
            } = read_tool_call(lua, &entry, Some(call_id))?
            else {
                return Err(FieldFailure::Malformed);
            };
            Ok(ToolCallRecord::new(id, alias, args))
        })
        .collect::<std::result::Result<_, _>>()?;
    Ok(Request::ToolCalls { calls, turn })
}

/// Parses an `adhoc_tool_done` request.
fn parse_adhoc_tool_done(table: &mlua::Table) -> Option<Request> {
    let outcome = match table.raw_get::<Value>("ok").ok()? {
        Value::Boolean(true) => {
            let rejected = match table.raw_get::<Value>("rejected").ok()? {
                Value::Nil | Value::Boolean(false) => false,
                Value::Boolean(true) => true,
                _ => return None,
            };
            let value = table.raw_get::<Value>("value").ok()?;
            if rejected {
                match value {
                    Value::String(reason) => AdhocToolOutcome::Returned(reason.to_string_lossy()),
                    other => AdhocToolOutcome::BadReturn(make_lua_runtime_error(format!(
                        "stop tool rejection reason must be a string, got {}",
                        other.type_name()
                    ))),
                }
            } else {
                match scalar_return(Some(value)) {
                    Ok(text) => AdhocToolOutcome::Returned(text.unwrap_or_default()),
                    Err(error) => AdhocToolOutcome::BadReturn(error),
                }
            }
        }
        Value::Boolean(false) => AdhocToolOutcome::Raised,
        _ => return None,
    };
    Some(Request::AdhocToolDone { outcome })
}
