//! Holds a prompt section's shared conversation history, last-send tracking,
//! and frozen tool sets behind the Lua `context` global.
//!
//! This module lets author Lua code (`context:system`, `context:user`,
//! `context:assistant`), `models.loop` compaction and replay checks, and the
//! Engine's chat dispatch and tool-call attribution all work against the same
//! ordered conversation. Reach for [`MessageList`] when you have a section VM
//! (via `SectionVm::messages`) or a parsed chat request and need to snapshot
//! records, validate messages for inference, fingerprint history for replay
//! checks, track consecutive model sends, or attach and read the section's
//! frozen tool sets.
//!
//! Pick `runvil_context::Conversation` directly when you only need a
//! standalone conversation value without cross-clone sharing, send tracking,
//! frozen tool sets, or Lua `UserData` access. Pick [`Projection`] once you
//! already hold a `Vec<SharedItem>` to wrap with `Projection::from`, or a
//! projection already produced by `Conversation::project`.
//!
//! All [`MessageList`] clones share one mutex-guarded state. Operations that
//! serialize or validate ([`MessageList::input_digest`] and
//! [`MessageList::project`]) clone a cheap snapshot under the lock and release
//! it before doing that work. Each mutation leaves the inner state valid, so
//! calls recover from a poisoned mutex via `PoisonError::into_inner` rather
//! than failing.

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

/// A cloneable handle to a section's shared conversation history, last
/// committed model send, and frozen tool sets.
///
/// One instance backs both the section VM's `context` Lua global and
/// Engine-side chat requests, so every clone observes the same records, send
/// metadata, and attached [`RenderedTools`]. [`MessageList::default`] creates
/// an empty list with a detached loop-running flag (false) for standalone
/// callers and tests; section execution uses the list returned by
/// `SectionVm::messages` so loop-running guards stay tied to the VM.
///
/// From Lua, `UserData` exposes `context:system(content)`,
/// `context:user(content)`, and `context:assistant(content)`. Each call
/// rejects appends while `models.loop` is running, requires one
/// JSON-representable argument, and validates content shape, nesting depth,
/// and the VM's walk budget via `parse_record`. Loop, arity, JSON conversion,
/// record parse, and record push failures (such as a system message after a
/// non-system message) all surface as `LuaRuntime` errors via
/// `mlua::Error::external`, while other `mlua` errors (such as allocation
/// failures) propagate unchanged.
///
/// Clones share one `Arc<Mutex<_>>`. Each edit leaves the inner state valid,
/// so calls recover from a poisoned lock instead of failing.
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

    /// Computes a lowercase hex SHA-256 digest of the list's current records
    /// in order.
    ///
    /// Snapshots the conversation under the lock, releases it, and streams JSON
    /// directly through [`input_digest`] without buffering a serialized copy.
    /// Includes record order, duplicates, multipart flags (`parts`), aliases,
    /// `reply_alias`, summary markers, and private replay data, so pass this
    /// digest into model-check details to detect any history change across rounds
    /// or replays. Use [`MessageList::to_records`]
    /// when you need the [`Record`] values themselves, or
    /// [`MessageList::project`] when validating messages for inference.
    ///
    /// On failure, no list state changes, so retrying is safe once the records
    /// serialize cleanly.
    ///
    /// # Errors
    /// Returns `ErrorCode::RecorderFailed` if the records cannot be serialized
    /// to JSON.
    pub fn input_digest(&self) -> Result<String> {
        input_digest(&self.snapshot().records())
    }

    /// Returns shallow-cloned [`Record`] handles for the current conversation
    /// in order.
    ///
    /// Choose this when inspecting or comparing stored records directly,
    /// including aliases and private replay state. Choose
    /// [`MessageList::project`] to build a validated request for inference, or
    /// [`MessageList::input_digest`] when you only need a change-detection
    /// fingerprint.
    ///
    /// The snapshot is taken under the lock, which is released before copying the
    /// vector, so later appends, exchanges, compaction rewrites, or rollbacks
    /// leave the returned `Vec` unchanged.
    #[must_use]
    pub fn to_records(&self) -> Vec<Record> {
        self.snapshot().records().to_vec()
    }

    /// Freezes the current conversation and validates it into a [`Projection`]
    /// ready for inference.
    ///
    /// Choose this before sending a model request or planning compaction.
    /// Unlike [`MessageList::to_records`], this checks leading-system placement,
    /// invalid fragment combinations, duplicate local IDs, orphan tool records,
    /// and incomplete tool batches. Repeated calls on an unchanged snapshot reuse
    /// the conversation's cached projection or validation error until a mutation
    /// replaces it.
    ///
    /// The snapshot is taken under the lock and validated after releasing it.
    /// Validation allows an empty list; call [`MessageList::is_empty`] first
    /// when at least one message is required. On failure, no list state changes,
    /// so retrying is safe once the conversation records are valid.
    ///
    /// # Errors
    /// Returns `ErrorCode::LuaRuntime` with the validation message when the
    /// snapshot violates leading-system placement or contains invalid fragment
    /// combinations, duplicate local IDs, orphan tool records, or incomplete tool
    /// batches.
    pub fn project(&self) -> Result<Projection> {
        self.snapshot()
            .project()
            .map_err(|error| make_lua_runtime_error(error.message))
    }

    /// Returns `true` when the list holds no conversation records.
    ///
    /// Use this before dispatching a chat round or starting a loop that
    /// requires at least one message. Because the lock is released on return,
    /// another clone can append or rewrite records before a later
    /// [`MessageList::project`] call.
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

    /// Records `sent` as the list's latest issued model send and returns how
    /// many leading messages it shares with the previous send.
    ///
    /// Returns `None` on the first commit for this list. On later commits,
    /// returns `Some((previous_round, shared_prefix_len))`, counting equal
    /// leading items between the prior committed [`Projection`] and `sent`
    /// (saturating at `u64::MAX`). Equality includes private replay data and
    /// tool error status, so changes to either shorten the shared prefix.
    ///
    /// Every commit replaces the previous send's tracked model. Pass `None` for
    /// `model` when the deployment is deferred until the reply arrives; this
    /// clears the tracked model until [`MessageList::set_round_model`] sets one
    /// for that round. Passing a [`ModelDescriptor`] or `Some(descriptor)` stores
    /// it immediately. Only last-send tracking updates; conversation records are
    /// untouched, and history rollbacks leave this tracking intact.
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

    /// Stores the resolved dispatch `model` on the last committed send when its
    /// round matches `round`.
    ///
    /// Call this when an inference reply arrives so later
    /// [`MessageList::last_model`] lookups (for example, tool-call attribution)
    /// report the actual resolved model. A matching round overwrites any
    /// previously stored model. If no send has been committed yet, or if the
    /// tracked send's round does not match `round`, this leaves state unchanged.
    pub fn set_round_model(&self, round: InferenceRoundId, model: ModelDescriptor) {
        let mut state = self.state();
        if let Some((sent_round, slot, _)) = state.last_send.as_mut()
            && *sent_round == round
        {
            *slot = Some(model);
        }
    }

    /// Returns a clone of the [`ModelDescriptor`] recorded for the last
    /// committed send, if one is known.
    ///
    /// Returns `None` before the first [`MessageList::commit`], or when the
    /// last commit passed `None` and [`MessageList::set_round_model`] has not
    /// yet recorded a matching resolved model.
    #[must_use]
    pub fn last_model(&self) -> Option<ModelDescriptor> {
        self.state()
            .last_send
            .as_ref()
            .and_then(|(_, model, _)| model.clone())
    }

    /// Returns the frozen tool sets attached to this list, or `None` before the
    /// first [`MessageList::attach_rendered_tools`] call.
    ///
    /// Returns a cheap `Arc` clone pointing to the immutable Static Set and
    /// Dynamic Set shared across all clones of this list.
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

    /// Attaches `tools` as the list's permanent frozen tool sets if none are
    /// attached yet, returning the sets the list holds.
    ///
    /// Once attached, the frozen sets stay in place for the lifetime of this
    /// list and its clones. If sets are already attached, the existing sets are
    /// kept, `tools` is dropped, and the returned `Arc` points to the original
    /// attachment. Callers ordinarily invoke this only when
    /// [`MessageList::rendered_tools`] is `None`, though repeated calls are
    /// safe and preserve the first set.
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
