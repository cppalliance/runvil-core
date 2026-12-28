//! The `messages` global: the section's one Rust-backed conversation.
//!
//! Every section VM owns one [`MessageList`], which injection installs as
//! the `messages` global, served from the `_G` guard's slot table so it
//! keeps its identity for the section's whole life and an assignment of
//! the global raises [`ASSIGNMENT_REFUSAL`]. Its chainable
//! `system`/`user`/`assistant`/`tool`/`append` builders, `replace`, `prune`,
//! and `clear` are colon methods, and `replace`, `prune`, and `clear` work
//! when no loop or compaction is running in the section. Each
//! builder takes an optional last `meta`, which the projection never
//! sends. Each edit validates its records as it adds
//! them, keeps the system records leading the list, and drops fields a
//! record does not hold, so a refused edit raises at the author's call and
//! leaves the list unchanged. `#messages` counts the records,
//! `messages[i]`, `pairs`, and `ipairs` read them as read-only views with
//! metamethods only, and assignment by index is refused. A view's table
//! fields are built fresh on every read, so writing into one never reaches
//! the record. `pairs` stops at
//! the record count it started with, as the sandbox `pairs` does for a
//! table, while `ipairs` reads the live list.
//!
//! Author edits validate the records they add. Records the Engine adds by
//! calling [`MessageList::push`] itself - the loop's state machine - are
//! well formed by construction and skip that validation; `push` checks
//! only the leading-system rule. So such a record is not held to the
//! limits of depth and of size that the validation has, and a view of one
//! past them does not convert. A model round's request holds a clone of
//! the same list, so the round reads every record with no second
//! validation.
//!
//! The list also holds the section's frozen sets, which the Engine
//! attaches at the section's first loop round, so they last exactly as
//! long as the section. Once they are attached, every offer
//! function raises. A compaction edits the list in place and keeps a
//! snapshot of its records to put back if the compaction fails; neither
//! the snapshot nor `clear` touches the last send or the frozen sets.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use mlua::{
    AnyUserData, Function, Lua, LuaSerdeExt, MetaMethod, UserData, UserDataMethods, Value, Variadic,
};
use runvil_engine_types::model_checks::input_digest;
use runvil_types::{Error, InferenceRoundId, Message, MessageRole, ModelDescriptor};
use serde_json::{Map, Value as Json};

use crate::bindings::{OfferMode, RenderedTools, ToolBinding};
use crate::data::data_of;
use crate::error::{self, Result, author_refusal, make_lua_runtime_error};
use crate::order::whole_i64;
use crate::projection::project_messages;
use crate::protocol::{JsonSize, MessageRecord, parse_record};
use crate::walk_budget::WalkBudget;

/// The refusal of an assignment of the `messages` global.
pub(crate) const ASSIGNMENT_REFUSAL: &str = "messages is the section's conversation and cannot \
                                             be reassigned; add records with append(record), \
                                             or rewrite history with replace, prune, or clear";

/// The refusal of an edit made while a loop or a compaction runs in the section.
pub(crate) const EDIT_WHILE_RUNNING_REFUSAL: &str =
    "cannot edit messages while a loop or compaction is running in this section";

/// Installs `list` as the `messages` global, served from the guard's slot.
///
/// # Errors
/// Returns a `LuaRuntime` failure if the userdata cannot be built or the
/// guard's slot table cannot be written.
pub(crate) fn install_messages(lua: &Lua, list: &MessageList) -> Result<()> {
    let userdata = lua
        .create_userdata(list.clone())
        .map_err(error::make_lua_error)?;
    crate::globals::set_messages(lua, userdata)
}

/// A section's conversation, which the `messages` global holds. The same
/// value is the Lua userdata and the handle a model round's request
/// holds; clones share one list.
#[derive(Clone, Debug, Default)]
pub struct MessageList(Arc<Mutex<ListState>>);

/// The refusal of an edit that would put the system record at the 1-based
/// `index` behind a non-system record, which leaves the list unchanged.
pub(crate) fn make_late_system_error(index: usize) -> Error {
    make_lua_runtime_error(format!(
        "messages[{index}] is a system message after a non-system message; system messages \
         lead the list, and only replace can change the leading block"
    ))
}

/// The size of the JSON form of the record `data` is a view of, or `None`
/// when `data` is no such view. A view converts to data as that form, and
/// the conversion never fails.
pub(crate) fn viewed_size(data: &AnyUserData) -> Option<JsonSize> {
    let view = data.borrow::<RecordView>().ok()?;
    Some(view.0.json_size())
}

/// What a list holds.
#[derive(Debug, Default)]
struct ListState {
    /// The records, in order, shared with the views read from them.
    records: Vec<Arc<MessageRecord>>,
    /// The last issued send: its round, model, and wire request.
    last_send: Option<(InferenceRoundId, Option<ModelDescriptor>, Vec<Message>)>,
    /// Attached at the first successful build and never detached.
    rendered: Option<Arc<RenderedTools>>,
    /// The section VM's flag set while `models.loop` or `models.compact` runs.
    loop_running: Arc<AtomicBool>,
}

impl MessageList {
    /// A new, empty list sharing the section VM's `loop_running` flag.
    #[must_use]
    pub(crate) fn new(loop_running: Arc<AtomicBool>) -> Self {
        Self(Arc::new(Mutex::new(ListState {
            loop_running,
            ..ListState::default()
        })))
    }

    /// The list's state. Every edit swaps in its result whole, so a lock
    /// poisoned by a panic elsewhere still guards a valid list.
    fn state(&self) -> MutexGuard<'_, ListState> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether an author edit (`replace`, `prune`, or `clear`) is refused:
    /// while a loop or compaction runs in this section.
    fn edit_refused(&self) -> bool {
        self.state().loop_running.load(Ordering::Relaxed)
    }

    /// Sets or clears the `loop_running` flag in unit tests.
    #[cfg(test)]
    pub(crate) fn set_loop_running(&self, running: bool) {
        self.state().loop_running.store(running, Ordering::Relaxed);
    }

    /// Returns a clone of the shared records, for compaction planning.
    #[must_use]
    pub(crate) fn records_shared(&self) -> Vec<Arc<MessageRecord>> {
        self.state().records.clone()
    }

    /// Identifies the actual records used for compaction, including metadata,
    /// original assistant output, tool ids and error status lost in projection.
    ///
    /// # Errors
    /// Returns a recorder failure if the records cannot be serialized.
    pub fn input_digest(&self) -> Result<String> {
        let state = self.state();
        input_digest(&state.records)
    }

    /// Replaces the list's records wholesale; the last send and the frozen
    /// sets stay.
    pub(crate) fn set_records(&self, records: Vec<Arc<MessageRecord>>) {
        self.state().records = records;
    }

    /// Returns a copy of the records in order, for a round's projection.
    #[must_use]
    pub fn to_records(&self) -> Vec<MessageRecord> {
        self.state()
            .records
            .iter()
            .map(|record| MessageRecord::clone(record))
            .collect()
    }

    /// Projects the list's records under the lock without deep-cloning
    /// [`MessageRecord`] values.
    ///
    /// # Errors
    /// Returns a Lua error if calls and results do not pair.
    pub fn project(&self) -> Result<Vec<Message>> {
        project_messages(&self.state().records)
    }

    /// Whether a loop would start without any messages.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// How many records the list holds.
    fn len(&self) -> usize {
        self.state().records.len()
    }

    /// The record at the 1-based `index`, if the list holds one there.
    fn record(&self, index: usize) -> Option<Arc<MessageRecord>> {
        let position = index.checked_sub(1)?;
        self.state().records.get(position).map(Arc::clone)
    }

    /// Returns one unique tool-call id for each id in `raw`, preserving every
    /// id that neither this list nor an earlier entry in `raw` already holds
    /// and adding a numeric suffix (`_2`, `_3`, ...) to each collision.
    pub(crate) fn unique_tool_call_ids<'a>(
        &self,
        raw: impl IntoIterator<Item = &'a str>,
    ) -> Vec<String> {
        let state = self.state();
        let raw = raw.into_iter();
        let (lower, _) = raw.size_hint();
        let mut out: Vec<String> = Vec::with_capacity(lower);
        for id in raw {
            let taken = |candidate: &str| {
                out.iter().any(|prev| prev == candidate)
                    || state.records.iter().any(|record| {
                        record.tool_call_id.as_deref() == Some(candidate)
                            || record.tool_calls.iter().any(|call| call.id == candidate)
                    })
            };
            if !taken(id) {
                out.push(id.to_owned());
                continue;
            }
            let mut suffix = 2u64;
            loop {
                let candidate = format!("{id}_{suffix}");
                if !taken(&candidate) {
                    out.push(candidate);
                    break;
                }
                suffix += 1;
            }
        }
        out
    }

    /// Appends `record`. A system record after any non-system record is
    /// refused.
    ///
    /// # Errors
    /// Returns the [`make_late_system_error`] refusal naming a late system record's
    /// position.
    pub(crate) fn push(&self, record: MessageRecord) -> Result<()> {
        self.push_shared(Arc::new(record))
    }

    /// Appends an already-shared record, refusing a system record after any
    /// non-system record.
    pub(crate) fn push_shared(&self, record: Arc<MessageRecord>) -> Result<()> {
        self.extend_shared(vec![record])
    }

    /// Publish the complete exchange under one lock, after checking every
    /// record. A refused append never leaves a partial assistant turn.
    pub(crate) fn extend_shared(&self, records: Vec<Arc<MessageRecord>>) -> Result<()> {
        let mut state = self.state();
        if records
            .iter()
            .any(|record| record.role == MessageRole::System)
        {
            let mut leading = state
                .records
                .iter()
                .all(|record| record.role == MessageRole::System);
            for (offset, record) in records.iter().enumerate() {
                if record.role != MessageRole::System {
                    leading = false;
                } else if !leading {
                    return Err(make_late_system_error(state.records.len() + offset + 1));
                }
            }
        }
        state.records.extend(records);
        Ok(())
    }

    /// Replaces the 1-based inclusive range `first..=last` with
    /// `records`, where `1 <= first <= last + 1 <= len + 1`, then checks
    /// the leading-system and cross-record rules. A refused edit leaves
    /// the list unchanged.
    fn replace(&self, first: usize, last: usize, records: Vec<MessageRecord>) -> Result<()> {
        let mut state = self.state();
        let len = state.records.len();
        if !(first >= 1 && last <= len && first <= last + 1) {
            return Err(make_out_of_bounds_error(first, last, len));
        }
        let roles = state.records[..first - 1]
            .iter()
            .map(|record| record.role)
            .chain(records.iter().map(|record| record.role))
            .chain(state.records[last..].iter().map(|record| record.role));
        let mut seen_non_system = false;
        for (index, role) in roles.enumerate() {
            if role == MessageRole::System {
                if seen_non_system {
                    return Err(make_late_system_error(index + 1));
                }
            } else {
                seen_non_system = true;
            }
        }
        let mut edited = Vec::with_capacity(len - (last + 1 - first) + records.len());
        edited.extend(state.records[..first - 1].iter().map(Arc::clone));
        edited.extend(records.into_iter().map(Arc::new));
        edited.extend(state.records[last..].iter().map(Arc::clone));
        crate::projection::validate(&edited)?;
        state.records = edited;
        Ok(())
    }

    /// Drops every record or atomic tool-call unit marked
    /// [`CompactHint::Discard`].
    pub(crate) fn prune(&self) {
        let mut state = self.state();
        state.records = prune_records(&state.records);
    }

    /// Validates `entry` as the record at `index` on `lua`.
    fn parsed(lua: &Lua, index: usize, entry: &Json) -> mlua::Result<MessageRecord> {
        let budget = WalkBudget::for_vm(lua);
        parse_record(index, entry, budget.values(), budget.bytes()).map_err(author_refusal)
    }

    /// Charge the same conversion limits for views as for tables. Only the
    /// actual userdata can restore private replay data, never a JSON copy.
    fn copy_record(lua: &Lua, index: usize, value: Value) -> mlua::Result<MessageRecord> {
        let original = match &value {
            Value::UserData(data) => data
                .borrow::<RecordView>()
                .ok()
                .map(|view| Arc::clone(&view.0)),
            _ => None,
        };
        let entry = json(lua, value, |reason| {
            format!("messages[{index}] must be a JSON-representable message table: {reason}")
        })?;
        let parsed = Self::parsed(lua, index, &entry)?;
        Ok(original.map_or(parsed, |record| (*record).clone()))
    }

    /// Appends the record a builder makes from `role` and `fields`, leaving
    /// out each field given as nil, and returns the list for chaining.
    fn build<const N: usize>(
        lua: &Lua,
        this: AnyUserData,
        role: MessageRole,
        fields: [(&str, Value); N],
    ) -> mlua::Result<AnyUserData> {
        let list = this.borrow::<MessageList>()?.clone();
        let index = list.len() + 1;
        let mut entry = Map::new();
        entry.insert("role".to_owned(), Json::from(role.as_str()));
        for (name, value) in fields {
            if !value.is_nil() {
                let value = json(lua, value, |reason| {
                    format!("messages[{index}] {name} must be JSON-representable: {reason}")
                })?;
                entry.insert(name.to_owned(), value);
            }
        }
        let record = Self::parsed(lua, index, &Json::Object(entry))?;
        list.push(record).map_err(mlua::Error::external)?;
        Ok(this)
    }

    /// Records `sent` as the list's send in `round` to `model`, and
    /// returns the previous send's round and how many leading messages
    /// `sent` shares with that send; `None` on the first.
    #[must_use]
    pub fn commit(
        &self,
        round: InferenceRoundId,
        model: impl Into<Option<ModelDescriptor>>,
        sent: &[Message],
    ) -> Option<(InferenceRoundId, u64)> {
        let latest = (round, model.into(), sent.to_vec());
        let previous = self.state().last_send.replace(latest);
        previous.map(|(after, _, earlier)| {
            let keep = earlier
                .iter()
                .zip(sent)
                .take_while(|(earlier, now)| earlier == now)
                .count();
            (after, u64::try_from(keep).unwrap_or(u64::MAX))
        })
    }

    /// Records the resolved dispatch model for `round` once its reply
    /// arrives, when `round` matches the committed send.
    pub fn set_round_model(&self, round: InferenceRoundId, model: ModelDescriptor) {
        let mut state = self.state();
        if let Some((sent_round, slot, _)) = state.last_send.as_mut()
            && *sent_round == round
        {
            *slot = Some(model);
        }
    }

    /// Returns the current deployment of the last send, when known.
    #[must_use]
    pub fn last_model(&self) -> Option<ModelDescriptor> {
        self.state()
            .last_send
            .as_ref()
            .and_then(|(_, model, _)| model.clone())
    }

    /// The attached frozen sets, if they are attached.
    #[must_use]
    pub fn rendered_tools(&self) -> Option<Arc<RenderedTools>> {
        self.state().rendered.as_ref().map(Arc::clone)
    }

    /// The binding the attached sets hold under `wire_name`, with the set
    /// that holds it, if frozen sets are attached and either holds it.
    #[must_use]
    pub(crate) fn rendered_target(&self, wire_name: &str) -> Option<(ToolBinding, OfferMode)> {
        let state = self.state();
        let (binding, set) = state.rendered.as_ref()?.binding(wire_name)?;
        Some((binding.clone(), set))
    }

    /// Attaches `tools` as the section's frozen sets and returns the sets
    /// the list holds. A list that already holds some keeps them.
    ///
    /// The Engine calls this only on a list with none attached.
    #[must_use]
    pub fn attach_rendered_tools(&self, tools: RenderedTools) -> Arc<RenderedTools> {
        Arc::clone(self.state().rendered.get_or_insert_with(|| Arc::new(tools)))
    }

    /// The list's records as they stand.
    pub(crate) fn snapshot(&self) -> Snapshot {
        Snapshot(self.state().records.clone())
    }

    /// Puts the records back; the last send and the frozen sets stay.
    pub(crate) fn restore(&self, snapshot: Snapshot) {
        self.state().records = snapshot.0;
    }

    /// Removes every record; the last send and the frozen sets stay.
    pub(crate) fn clear(&self) {
        self.state().records.clear();
    }
}

/// Returns `records` with every record or atomic tool-call unit marked
/// [`CompactHint::Discard`] removed.
pub(crate) fn prune_records(records: &[Arc<MessageRecord>]) -> Vec<Arc<MessageRecord>> {
    crate::compactors::prune_discard(records)
}

/// The records a compaction started from. A snapshot shares each record
/// with the list and with every view read from it, so taking one copies no
/// record, and putting it back restores the list's records exactly.
#[derive(Debug)]
pub(crate) struct Snapshot(Vec<Arc<MessageRecord>>);

impl Snapshot {
    /// Projects the snapshot's records without cloning [`MessageRecord`] values.
    pub(crate) fn project(&self) -> Result<Vec<Message>> {
        project_messages(&self.0)
    }

    /// Adds already-shared `records` after the snapshot's own, so putting it
    /// back keeps them without cloning each [`MessageRecord`].
    pub(crate) fn extend_shared(&mut self, records: impl IntoIterator<Item = Arc<MessageRecord>>) {
        self.0.extend(records);
    }
}

/// The fields a view reads, in the order `pairs` visits them.
const FIELDS: [&str; 5] = ["role", "content", "tool_calls", "tool_call_id", "meta"];

/// A read-only view of one record, which `messages[i]` and iteration
/// return.
#[derive(Clone, Debug)]
struct RecordView(Arc<MessageRecord>);

impl serde::Serialize for RecordView {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        self.0.to_json().serialize(serializer)
    }
}

/// Returns the refusal for a `replace` range outside the list's bounds,
/// from the range's positions as given, which leaves the list unchanged.
fn make_out_of_bounds_error(
    first: impl TryInto<i64>,
    last: impl TryInto<i64>,
    len: usize,
) -> Error {
    let first = first.try_into().unwrap_or(i64::MAX);
    let last = last.try_into().unwrap_or(i64::MAX);
    make_lua_runtime_error(format!(
        "replace({first}, {last}) is out of bounds on a list of {len} records: it needs \
         1 <= first <= last + 1 <= {}",
        len.saturating_add(1)
    ))
}

/// One Lua value in its JSON form.
fn json(
    lua: &Lua,
    value: Value,
    wrap_deserialize: impl FnOnce(String) -> String,
) -> mlua::Result<Json> {
    data_of(lua, value).map_err(|error| match error {
        mlua::Error::DeserializeError(reason) => author_refusal(wrap_deserialize(reason)),
        other => other,
    })
}

/// The 1-based list index a Lua key names under the integer rule.
fn key_index(key: &Value) -> Option<usize> {
    whole_i64(key).and_then(|index| usize::try_from(index).ok())
}

/// One `replace` bound under the integer rule.
fn bound(name: &str, value: &Value) -> mlua::Result<i64> {
    whole_i64(value).ok_or_else(|| match value {
        Value::Number(bound) => {
            author_refusal(format!("replace {name} must be an integer, got {bound}"))
        }
        other => author_refusal(format!(
            "replace {name} must be an integer, got {}",
            other.type_name()
        )),
    })
}

/// A new view of `record`.
fn create(lua: &Lua, record: Arc<MessageRecord>) -> mlua::Result<Value> {
    lua.create_ser_userdata(RecordView(record))
        .map(Value::UserData)
}

/// The position in [`FIELDS`] of the field `key` names, if it names one.
fn field_position(key: &Value) -> Option<usize> {
    let Value::String(name) = key else {
        return None;
    };
    let name = name.as_bytes();
    FIELDS.iter().position(|field| field.as_bytes() == &*name)
}

/// The field `name` of `record`, or nil when the record has none.
fn field(lua: &Lua, record: &MessageRecord, name: &str) -> mlua::Result<Value> {
    match name {
        "role" => lua.to_value(record.role.as_str()),
        "content" => lua.to_value(&record.content.to_json()),
        "tool_calls" => match record.tool_calls_json() {
            Some(calls) => lua.to_value(&calls),
            None => Ok(Value::Nil),
        },
        "tool_call_id" => match record.tool_call_id.as_deref() {
            Some(id) => lua.to_value(id),
            None => Ok(Value::Nil),
        },
        "meta" => match &record.meta {
            Some(meta) => lua.to_value(meta),
            None => Ok(Value::Nil),
        },
        _ => Ok(Value::Nil),
    }
}

/// The first field of `record` present after `previous` in [`FIELDS`]
/// order, with its value, or nils past the last.
fn next_field(
    lua: &Lua,
    record: &MessageRecord,
    previous: &Value,
) -> mlua::Result<(Option<&'static str>, Value)> {
    let start = match previous {
        Value::Nil => 0,
        key => field_position(key).map_or(FIELDS.len(), |position| position + 1),
    };
    for name in &FIELDS[start..] {
        let value = field(lua, record, name)?;
        if !value.is_nil() {
            return Ok((Some(*name), value));
        }
    }
    Ok((None, Value::Nil))
}

/// The index after `previous` in a `pairs` walk, and a new view of the
/// live record there, or nils past `extent` or past the live list's end.
/// `extent` is the record count when the walk began, so a loop that
/// appends still ends, as the sandbox `pairs` fixes a table's keys at its
/// start.
fn next_record(
    lua: &Lua,
    list: &MessageList,
    previous: &Value,
    extent: usize,
) -> mlua::Result<(Option<usize>, Value)> {
    let index = match previous {
        Value::Nil => Some(1),
        key => key_index(key).and_then(|index| index.checked_add(1)),
    };
    match index
        .filter(|index| *index <= extent)
        .and_then(|index| Some((index, list.record(index)?)))
    {
        Some((index, record)) => Ok((Some(index), create(lua, record)?)),
        None => Ok((None, Value::Nil)),
    }
}

impl UserData for MessageList {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        for (name, role) in [("system", MessageRole::System), ("user", MessageRole::User)] {
            methods.add_function(
                name,
                move |lua, (this, content, meta): (AnyUserData, Value, Value)| {
                    Self::build(lua, this, role, [("content", content), ("meta", meta)])
                },
            );
        }
        for (name, role, field) in [
            ("assistant", MessageRole::Assistant, "tool_calls"),
            ("tool", MessageRole::Tool, "tool_call_id"),
        ] {
            methods.add_function(
                name,
                move |lua, (this, content, value, meta): (AnyUserData, Value, Value, Value)| {
                    Self::build(
                        lua,
                        this,
                        role,
                        [("content", content), (field, value), ("meta", meta)],
                    )
                },
            );
        }
        methods.add_function("append", |lua, (this, record): (AnyUserData, Value)| {
            let list = this.borrow::<MessageList>()?.clone();
            let index = list.len() + 1;
            let parsed = Self::copy_record(lua, index, record)?;
            list.push(parsed).map_err(mlua::Error::external)?;
            Ok(this)
        });
        methods.add_function(
            "replace",
            |lua, (this, first, last, records): (AnyUserData, Value, Value, Variadic<Value>)| {
                let target = this.borrow::<MessageList>()?.clone();
                if target.edit_refused() {
                    return Err(author_refusal(EDIT_WHILE_RUNNING_REFUSAL.to_owned()));
                }
                let first = bound("first", &first)?;
                let last = bound("last", &last)?;
                let len = target.len();
                let (first, last) = match (usize::try_from(first), usize::try_from(last)) {
                    (Ok(first), Ok(last)) if first >= 1 && last <= len && first <= last + 1 => {
                        (first, last)
                    }
                    _ => {
                        return Err(mlua::Error::external(make_out_of_bounds_error(
                            first, last, len,
                        )));
                    }
                };
                let records = records
                    .into_iter()
                    .enumerate()
                    .map(|(offset, value)| Self::copy_record(lua, first + offset, value))
                    .collect::<mlua::Result<Vec<_>>>()?;
                target
                    .replace(first, last, records)
                    .map_err(mlua::Error::external)?;
                Ok(this)
            },
        );
        methods.add_function("prune", |_, this: AnyUserData| {
            let target = this.borrow::<MessageList>()?.clone();
            if target.edit_refused() {
                return Err(author_refusal(EDIT_WHILE_RUNNING_REFUSAL.to_owned()));
            }
            target.prune();
            Ok(this)
        });
        methods.add_function("clear", |_, this: AnyUserData| {
            let target = this.borrow::<MessageList>()?.clone();
            if target.edit_refused() {
                return Err(author_refusal(EDIT_WHILE_RUNNING_REFUSAL.to_owned()));
            }
            target.clear();
            Ok(this)
        });
        methods.add_meta_method(MetaMethod::Len, |_, this, ()| Ok(this.len()));
        methods.add_meta_method(
            MetaMethod::Index,
            |lua, this, key: Value| match key_index(&key).and_then(|index| this.record(index)) {
                Some(record) => create(lua, record),
                None => Ok(Value::Nil),
            },
        );
        methods.add_meta_function(
            MetaMethod::Pairs,
            |lua, this: AnyUserData| -> mlua::Result<(Function, AnyUserData, Value)> {
                let list = this.borrow::<MessageList>()?.clone();
                let extent = list.len();
                let next = lua.create_function(move |lua, (_, previous): (Value, Value)| {
                    next_record(lua, &list, &previous, extent)
                })?;
                Ok((next, this, Value::Nil))
            },
        );
        methods.add_meta_method(
            MetaMethod::NewIndex,
            |_, _, _: (Value, Value)| -> mlua::Result<()> {
                Err(author_refusal(
                    "messages cannot be assigned to by index; add records with append(record), \
                     or rewrite history with replace, prune, or clear"
                        .to_owned(),
                ))
            },
        );
    }
}

impl UserData for RecordView {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_meta_method(
            MetaMethod::Index,
            |lua, this, key: Value| match field_position(&key) {
                Some(position) => field(lua, &this.0, FIELDS[position]),
                None => Ok(Value::Nil),
            },
        );
        methods.add_meta_method(
            MetaMethod::NewIndex,
            |_, _, _: (Value, Value)| -> mlua::Result<()> {
                Err(author_refusal(
                    "records read from messages are read-only; rewrite history with \
                     replace, prune, or clear"
                        .to_owned(),
                ))
            },
        );
        methods.add_meta_function(
            MetaMethod::Pairs,
            |lua, this: AnyUserData| -> mlua::Result<(Function, AnyUserData, Value)> {
                let record = Arc::clone(&this.borrow::<RecordView>()?.0);
                let next = lua.create_function(move |lua, (_, previous): (Value, Value)| {
                    next_field(lua, &record, &previous)
                })?;
                Ok((next, this, Value::Nil))
            },
        );
    }
}

#[cfg(test)]
#[path = "messages-tests.rs"]
mod tests;
