//! The section's append-only Lua context and shared engine history.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use mlua::{Lua, UserData, UserDataMethods, Value, Variadic};
use runvil_context::{Conversation, InferenceResponse, Projection, Record, Rewrite};
use runvil_engine_types::model_checks::input_digest;
use runvil_types::{InferenceRoundId, MessageRole, ModelDescriptor, ToolReply};
use serde_json::Value as Json;

use crate::bindings::{OfferMode, RenderedTools, ToolBinding};
use crate::data::data_of;
use crate::error::{self, Result, author_refusal, make_lua_runtime_error};
use crate::protocol::parse_record;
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

/// What a list holds.
#[derive(Debug, Default)]
struct ListState {
    /// The records, in order, shared with snapshots.
    conversation: Conversation,
    /// The last issued send: its round, model, and wire request.
    last_send: Option<(InferenceRoundId, Option<ModelDescriptor>, Projection)>,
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

    /// Identifies the complete input, including aliases, summary markers and replay.
    ///
    /// # Errors
    /// Returns a recorder failure if the records cannot be serialized.
    pub fn input_digest(&self) -> Result<String> {
        input_digest(&self.snapshot().records())
    }

    /// Shallow record handles in conversation order.
    #[must_use]
    pub fn to_records(&self) -> Vec<Record> {
        self.snapshot().records().to_vec()
    }

    /// Freeze the current conversation, then validate outside the section lock.
    ///
    /// # Errors
    /// Reports invalid fragment combinations and incomplete tool batches.
    pub fn project(&self) -> Result<Projection> {
        self.snapshot()
            .project()
            .map_err(|error| make_lua_runtime_error(error.message))
    }

    /// Whether a loop would start without any messages.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn len(&self) -> usize {
        self.state().conversation.records().len()
    }

    pub(crate) fn push(&self, record: Record) -> Result<()> {
        self.state()
            .conversation
            .push(record)
            .map_err(|error| make_lua_runtime_error(error.message))
    }

    pub(crate) fn append_exchange(
        &self,
        response: &InferenceResponse,
        replies: Vec<ToolReply>,
    ) -> Result<()> {
        self.state().conversation.append_exchange(response, replies)
    }

    pub(crate) fn apply(&self, rewrite: Rewrite) -> Result<()> {
        self.state().conversation.apply(rewrite).map_err(|error| {
            make_lua_runtime_error("cannot apply a stale compaction plan").with_cause(&error)
        })
    }

    #[cfg(test)]
    fn set_records(&self, records: Vec<Record>) {
        let mut conversation = Conversation::default();
        for record in records {
            conversation.push(record).unwrap();
        }
        self.restore(conversation);
    }

    /// Records `sent` as the list's send in `round` to `model`, and
    /// returns the previous send's round and how many leading messages
    /// `sent` shares with that send; `None` on the first.
    #[must_use]
    pub fn commit(
        &self,
        round: InferenceRoundId,
        model: impl Into<Option<ModelDescriptor>>,
        sent: &Projection,
    ) -> Option<(InferenceRoundId, u64)> {
        let latest = (round, model.into(), sent.clone());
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
        state.rendered.as_ref()?.binding(wire_name)
    }

    /// Attaches `tools` as the section's frozen sets and returns the sets
    /// the list holds. A list that already holds some keeps them.
    ///
    /// The Engine calls this only on a list with none attached.
    #[must_use]
    pub fn attach_rendered_tools(&self, tools: RenderedTools) -> Arc<RenderedTools> {
        Arc::clone(self.state().rendered.get_or_insert_with(|| Arc::new(tools)))
    }

    /// A cheap snapshot of history only. Loop ownership, frozen tools and
    /// previous-send tracking remain with the section across rollback.
    pub(crate) fn snapshot(&self) -> Conversation {
        self.state().conversation.clone()
    }

    pub(crate) fn restore(&self, snapshot: Conversation) {
        self.state().conversation = snapshot;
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
                let budget = WalkBudget::for_vm(lua);
                let record = parse_record(index, role, content, budget.values(), budget.bytes())
                    .map_err(author_refusal)?;
                list.push(record).map_err(mlua::Error::external)
            });
        }
    }
}

#[cfg(test)]
#[path = "messages-tests.rs"]
mod tests;
