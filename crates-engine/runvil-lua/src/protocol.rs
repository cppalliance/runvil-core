//! The coroutine protocol: validated request and answer types for the
//! yield/resume boundary between section Lua and the scheduler driver.
//!
//! Every suspending Engine call is a Lua-side shim that yields a request
//! table; the driver validates the yield into a [`Request`], dispatches it,
//! and resumes the coroutine with the `(ok, result)` envelope rendered from
//! an [`Answer`]. The two enums are
//! the audit surface: what a script can cause the Engine to do is one
//! short read, and each variant's fields are the compiler-checked
//! per-message contract.
//!
//! The submodules split the protocol along that boundary: `request` the
//! request vocabulary (the [`Request`] enum), `record` the
//! message-record types a chat request is built from and their
//! validation, `answer` the answer vocabulary (the [`Answer`] enum and its
//! payload types), and `parse` the yield-to-request validation; this module
//! holds the answer-to-envelope rendering and the [`NonEmpty`] sequence
//! that `request`, `record`, and `parse` use.

mod answer;
mod parse;
mod record;
mod request;
#[cfg(test)]
mod tests;

use mlua::{Lua, LuaSerdeExt, MultiValue, Table, Value};
use runvil_types::Error;
use runvil_vfs::VfsOutcome;

use crate::error::authored;
use crate::error_value::error_table;
use crate::tools::adhoc_handler;
pub use answer::{
    Answer, Blocked, ChatOutcome, ChatResult, TaskDelivery, TaskPhase, TaskStatus, ToolCallOutcome,
};
pub use parse::YieldParse;
pub(crate) use record::parse_record;
pub use record::{ContentPart, MessageContent, MessageRecord, ToolCallRecord};
pub use request::{AdhocToolOutcome, ModelCall, Request};

/// A vector holding at least one element.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct NonEmpty<T>(Vec<T>);

impl<T> NonEmpty<T> {
    /// The sequence of `first` followed by `rest`.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn new(first: T, rest: Vec<T>) -> Self {
        let mut items = Vec::with_capacity(rest.len() + 1);
        items.push(first);
        items.extend(rest);
        Self(items)
    }

    /// `items` as a non-empty sequence, or `None` when it holds nothing.
    #[must_use]
    pub(crate) fn from_vec(items: Vec<T>) -> Option<Self> {
        if items.is_empty() {
            None
        } else {
            Some(Self(items))
        }
    }

    /// The elements, in order.
    #[must_use]
    pub fn into_vec(self) -> Vec<T> {
        self.0
    }
}

impl<T> Extend<T> for NonEmpty<T> {
    fn extend<I: IntoIterator<Item = T>>(&mut self, items: I) {
        self.0.extend(items);
    }
}

impl<T> std::ops::Deref for NonEmpty<T> {
    type Target = [T];

    fn deref(&self) -> &[T] {
        &self.0
    }
}

impl<T> IntoIterator for NonEmpty<T> {
    type Item = T;
    type IntoIter = std::vec::IntoIter<T>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.into_iter()
    }
}

impl<'a, T> IntoIterator for &'a NonEmpty<T> {
    type Item = &'a T;
    type IntoIter = std::slice::Iter<'a, T>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.iter()
    }
}

/// An answer's typed error and the error table rendered from it.
#[derive(Debug)]
pub(crate) struct Retained {
    /// The typed error the answer owned.
    pub(crate) error: Error,
    /// The error table the envelope holds.
    pub(crate) table: Table,
}

/// Renders one [`TaskStatus`] as the plain Lua status table.
fn task_status_table(lua: &Lua, status: TaskStatus) -> mlua::Result<Table> {
    let table = lua.create_table()?;
    table.raw_set("target", status.target)?;
    table.raw_set("state", status.state.tag())?;
    match status.state {
        TaskPhase::Running { section, blocked } => {
            if let Some(section) = section {
                table.raw_set("section", section)?;
            }
            if let Some(blocked) = blocked {
                table.raw_set("blocked", blocked.tag())?;
            }
        }
        TaskPhase::Done { ok } => table.raw_set("ok", ok)?,
        TaskPhase::Canceled | TaskPhase::Abandoned => table.raw_set("ok", false)?,
    }
    table.raw_set("turns", status.turns)?;
    table.raw_set("tasks", task_id_sequence(lua, &status.tasks)?)?;
    table.raw_set("depth", status.depth)?;
    if let Some(note) = status.note {
        table.raw_set("note", note)?;
    }
    Ok(table)
}

/// Renders `items` as a 1-based sequence marked with Lua's array metatable.
fn marked_sequence<T: mlua::IntoLua>(
    lua: &Lua,
    items: impl IntoIterator<Item = T>,
) -> mlua::Result<Table> {
    let sequence = lua.create_sequence_from(items)?;
    sequence.set_metatable(Some(lua.array_metatable()))?;
    Ok(sequence)
}

/// Renders task ids as a 1-based sequence of their path strings, marked as a
/// JSON array.
fn task_id_sequence(lua: &Lua, tasks: &[runvil_engine_types::ids::TaskId]) -> mlua::Result<Table> {
    let sequence = lua.create_table_with_capacity(tasks.len(), 0)?;
    for (position, task) in tasks.iter().enumerate() {
        sequence.raw_set(position + 1, task.to_string())?;
    }
    sequence.set_metatable(Some(lua.array_metatable()))?;
    Ok(sequence)
}

/// Renders a store op's return value.
fn store_value(lua: &Lua, outcome: VfsOutcome) -> mlua::Result<Value> {
    Ok(match outcome {
        VfsOutcome::Text(text) => Value::String(lua.create_string(&text)?),
        VfsOutcome::Paths(paths) => Value::Table(marked_sequence(lua, paths)?),
        VfsOutcome::Bool(exists) => Value::Boolean(exists),
        VfsOutcome::Unit | VfsOutcome::Stat(_) | VfsOutcome::Entries(_) | VfsOutcome::Bytes(_) => {
            Value::Nil
        }
    })
}

/// Renders a `join_any` delivery's resume values after the `ok` flag.
fn delivery_values(
    lua: &Lua,
    delivery: TaskDelivery,
) -> mlua::Result<([Value; 3], Option<Retained>)> {
    let id = Value::String(lua.create_string(delivery.task.to_string())?);
    let (ok, result, retained) = match delivery.outcome {
        Ok(text) => (true, Value::String(lua.create_string(&text)?), None),
        Err(error) => {
            let error = authored(lua, error);
            let table = error_table(lua, &error)?;
            (
                false,
                Value::Table(table.clone()),
                Some(Retained { error, table }),
            )
        }
    };
    Ok(([id, Value::Boolean(ok), result], retained))
}

/// Renders one answered request's resume values for the shim, with the
/// typed error to retain when they hold one.
pub(crate) fn render_envelope(
    lua: &Lua,
    answer: std::result::Result<Answer, Error>,
) -> mlua::Result<(MultiValue, Option<Retained>)> {
    let answer = match answer {
        Ok(answer) => answer,
        Err(error) => {
            let error = authored(lua, error);
            let table = error_table(lua, &error)?;
            return Ok((
                MultiValue::from_vec(vec![Value::Boolean(false), Value::Table(table.clone())]),
                Some(Retained { error, table }),
            ));
        }
    };
    let mut retained = None;
    let envelope = match answer {
        Answer::Infer(text)
        | Answer::Call(Some(text))
        | Answer::Receive(text)
        | Answer::Reply(text)
        | Answer::ToolCallResult(ToolCallOutcome::Plain(text)) => {
            vec![
                Value::Boolean(true),
                Value::String(lua.create_string(&text)?),
            ]
        }
        Answer::Spawn(task) | Answer::Timer(task) => {
            vec![
                Value::Boolean(true),
                Value::String(lua.create_string(task.to_string())?),
            ]
        }
        Answer::JoinAny(delivery) => {
            let (values, member_error) = delivery_values(lua, delivery)?;
            retained = member_error;
            let mut envelope = Vec::with_capacity(values.len() + 1);
            envelope.push(Value::Boolean(true));
            envelope.extend(values);
            envelope
        }
        Answer::Ready(ready) => vec![Value::Boolean(true), Value::Boolean(ready)],
        Answer::Send(queued) => vec![Value::Boolean(true), Value::Boolean(queued)],
        Answer::Arrivals(texts) => {
            vec![
                Value::Boolean(true),
                Value::Table(marked_sequence(lua, texts)?),
            ]
        }
        Answer::ToolCallsResult(results) => {
            let entries = lua.create_table_with_capacity(results.len(), 0)?;
            entries.set_metatable(Some(lua.array_metatable()))?;
            for (i, result) in results.into_iter().enumerate() {
                entries.raw_set(i + 1, lua.create_userdata(ModelResult(result))?)?;
            }
            vec![Value::Boolean(true), Value::Table(entries)]
        }
        Answer::ToolCallResult(ToolCallOutcome::Model(result)) => {
            // The script shim reads the text. The loop also takes the
            // typed result in the slot following the absent adhoc handler.
            let [runvil_types::ToolReplyPart::Text { text }] = result.content.as_slice() else {
                return Err(mlua::Error::external(crate::error::make_internal_error(
                    "a local tool returns one text part",
                )));
            };
            vec![
                Value::Boolean(true),
                Value::String(lua.create_string(text)?),
                Value::Nil,
                Value::UserData(lua.create_userdata(ModelResult(result))?),
            ]
        }
        Answer::Status(status) => vec![
            Value::Boolean(true),
            Value::Table(task_status_table(lua, *status)?),
        ],
        Answer::Pending(tasks) => vec![
            Value::Boolean(true),
            Value::Table(task_id_sequence(lua, &tasks)?),
        ],
        Answer::Concurrency(limit) => vec![
            Value::Boolean(true),
            Value::Integer(i64::try_from(limit).unwrap_or(i64::MAX)),
        ],
        Answer::Call(None) | Answer::EmptyInbox | Answer::Note | Answer::Cancel => {
            vec![Value::Boolean(true), Value::Nil]
        }
        Answer::ToolCallResult(ToolCallOutcome::Structured(json)) => {
            vec![Value::Boolean(true), lua.to_value(&json)?]
        }
        Answer::ToolCallResult(ToolCallOutcome::Adhoc { alias, args, stop }) => vec![
            Value::Boolean(true),
            Value::Nil,
            Value::Function(adhoc_handler(lua, &alias)?),
            lua.to_value(&args)?,
            Value::Boolean(stop),
        ],
        Answer::Chat(result) => vec![
            Value::Boolean(true),
            Value::UserData(lua.create_userdata(*result)?),
        ],
        Answer::Store(outcome) => vec![Value::Boolean(true), store_value(lua, outcome)?],
    };
    Ok((MultiValue::from_vec(envelope), retained))
}

/// Preserves the original id and error status through the Lua trampoline.
pub(crate) struct ModelResult(pub(crate) runvil_types::ToolReply);
impl mlua::UserData for ModelResult {}

#[cfg(test)]
pub(crate) fn fixture_list(lua: &mlua::Lua, records: &str) -> crate::MessageList {
    let list = crate::MessageList::default();
    let array = lua
        .load(format!("return {records}"))
        .eval::<mlua::Table>()
        .unwrap();
    for (i, entry) in array.sequence_values::<mlua::Value>().enumerate() {
        let json = crate::data::data_of(lua, entry.unwrap()).unwrap();
        list.push(parse_record(i + 1, &json, usize::MAX, usize::MAX).unwrap())
            .unwrap();
    }
    list
}
