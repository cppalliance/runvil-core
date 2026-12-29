//! The section's append-only Lua context and shared engine history.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use mlua::{Lua, UserData, UserDataMethods, Value, Variadic};
use runvil_engine_types::model_checks::input_digest;
use runvil_types::{Error, InferenceRoundId, Message, MessageRole, ModelDescriptor};
use serde_json::{Map, Value as Json};

use crate::bindings::{OfferMode, RenderedTools, ToolBinding};
use crate::data::data_of;
use crate::error::{self, Result, author_refusal, make_lua_runtime_error};
use crate::projection::project_messages;
use crate::protocol::{MessageRecord, parse_record};
use crate::walk_budget::WalkBudget;

/// Assignment refusal for the protected context global.
pub(crate) const ASSIGNMENT_REFUSAL: &str =
    "context belongs to this section and cannot be reassigned";

/// Installs `list` as the `context` global, served from the guard's slot.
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

/// A section's history, shared by context and private chat requests.
#[derive(Clone, Debug, Default)]
pub struct MessageList(Arc<Mutex<ListState>>);

/// The refusal of an edit that would put the system record at the 1-based
/// `index` behind a non-system record, which leaves the list unchanged.
pub(crate) fn make_late_system_error(index: usize) -> Error {
    make_lua_runtime_error(format!(
        "messages[{index}] is a system message after a non-system message; system messages \
         lead the list"
    ))
}

/// What a list holds.
#[derive(Debug, Default)]
struct ListState {
    /// The records, in order, shared with snapshots.
    records: Vec<Arc<MessageRecord>>,
    /// The last issued send: its round, model, and wire request.
    last_send: Option<(InferenceRoundId, Option<ModelDescriptor>, Vec<Message>)>,
    /// Attached at the first successful build and never detached.
    rendered: Option<Arc<RenderedTools>>,
    /// The section VM's flag set while `models.loop` runs.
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
}

/// Shared records from before compaction, for rollback.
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

impl UserData for MessageList {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        for (name, role) in [
            ("system", MessageRole::System),
            ("user", MessageRole::User),
            ("assistant", MessageRole::Assistant),
        ] {
            methods.add_method(name, move |lua, list, mut args: Variadic<Value>| {
                if list.state().loop_running.load(Ordering::Relaxed) {
                    return Err(author_refusal(
                        "cannot append to context while a loop is running in this section"
                            .to_owned(),
                    ));
                }
                if args.len() != 1 {
                    return Err(author_refusal(format!(
                        "context:{name} expects exactly one argument"
                    )));
                }
                let index = list.len() + 1;
                let content = json(lua, args.remove(0), |reason| {
                    format!("messages[{index}] content must be JSON-representable: {reason}")
                })?;
                let mut entry = Map::new();
                entry.insert("role".to_owned(), Json::from(role.as_str()));
                entry.insert("content".to_owned(), content);
                let budget = WalkBudget::for_vm(lua);
                let record =
                    parse_record(index, &Json::Object(entry), budget.values(), budget.bytes())
                        .map_err(author_refusal)?;
                list.push(record).map_err(mlua::Error::external)
            });
        }
    }
}

#[cfg(test)]
#[path = "messages-tests.rs"]
mod tests;
