//! Conversation records, inference requests and context accounting.
//!
//! A [`Projection`] freezes the ordered items for one request. Borrow its
//! items for encoding and keep a cheap clone for comparison on the next round.
//! The caller owns inference, tool execution and persistence.
//!
//! Start with [`InferenceRequest::prompt`] for a text prompt. Read the
//! finished answer even if you also display previews from a [`runvil_types::StreamEventSink`].
//!
//! ```text
//! use runvil_context::{InferenceBroker, InferenceRequest};
//! use runvil_types::{Error, ModelId};
//!
//! async fn ask(broker: &dyn InferenceBroker, model: ModelId) -> Result<String, Error> {
//!     let request = InferenceRequest::prompt(model, "Which version do we ship?");
//!     Ok(broker.infer(request, None).await?.visible_text())
//! }
//! ```
//!
//! Different models use different names for reasoning levels. Ask for
//! [`runvil_types::ThinkingEffort::Highest`] to select the last level the model lists.
//! Here the model calls that level `high`. You can inspect both the original
//! request and the settings the model will receive.
//!
//! ```text
//! use runvil_context::InferenceRequest;
//! use runvil_types::{
//!     Error, InferenceOptions, ModelDescriptor, ModelId, ThinkingEffort, ThinkingSupport,
//! };
//!
//! fn review() -> Result<InferenceRequest, Error> {
//!     let info = ModelDescriptor::new(
//!         ModelId::new("local", "reviewer")?,
//!         "Reviewer",
//!         None,
//!         ThinkingSupport::Switchable,
//!     )
//!     .with_effort_levels(vec!["low".into(), "high".into()]);
//!     let options = InferenceOptions::default().with_effort(ThinkingEffort::Highest);
//!     InferenceRequest::prompt(info.id().clone(), "Review this change.")
//!         .with_options(options)
//!         .resolve_for(&info)
//! }
//! ```
//!
//! For tools, authorize each pending call locally. Append the entire exchange,
//! including signed blocks and errors, before submitting the next round.
//!
//! ```text
//! use runvil_context::{Conversation, InferenceBroker, InferenceRequest, Record};
//! use runvil_types::{Error, InferenceOptions, ModelDescriptor, ToolCall, ToolOffer, ToolReply};
//!
//! async fn follow_up(
//!     broker: &dyn InferenceBroker,
//!     info: &ModelDescriptor,
//!     tools: Vec<ToolOffer>,
//!     run_local: impl Fn(&ToolCall) -> ToolReply,
//! ) -> Result<String, Error> {
//!     let mut history = Conversation::default();
//!     history.push(Record::user("Check VERSION."))?;
//!     let request = InferenceRequest::new(
//!         info.id().clone(),
//!         history.project()?,
//!         tools,
//!         InferenceOptions::default(),
//!     )?
//!     .resolve_for(info)?;
//!     let reply = broker.infer(request.clone(), None).await?;
//!     let calls = reply.pending_calls();
//!     if calls.is_empty() {
//!         return Ok(reply.visible_text());
//!     }
//!     let replies = calls.into_iter().map(run_local).collect();
//!     history.append_exchange(&reply, replies)?;
//!     let next = request.with_messages(history.project()?)?;
//!     Ok(broker.infer(next, None).await?.visible_text())
//! }
//! ```
//!

mod broker;
mod budget;
mod compactors;
mod conversation;
mod exchange;
mod item;
mod projection;
mod record;

pub use crate::broker::{
    InferenceBroker, OfflineBroker, lookup_catalog_model, resolve_model_selection,
    resolve_role_descriptor, resolve_role_id, resolve_role_options,
};
pub use crate::budget::{
    TokenBudget, TokenTotals, cached_percent, estimate_wire_tokens, input_limit, output_reserve,
    uncached_prompt_tokens,
};
pub use crate::compactors::{
    Compaction, ContextAdmission, InvalidSummary, OverflowReason, Rewrite, SummaryPlan,
    UsageAnchor, estimate_tokens, exhaustion_detail,
};
pub use crate::conversation::{Conversation, StaleRewrite};
pub use crate::exchange::{
    InferenceRequest, InferenceResponse, chat_has_tools, validate_history, validate_tool_offers,
};
pub use crate::item::{ItemBody, ItemData, SharedItem};
pub use crate::record::{
    Authored, ContentPart, FragmentView, InferenceRef, MessageContent, OutputView, Record,
};

use std::sync::Arc;

/// A stable sequence of immutable inference items in provider order.
/// Clones share the sequence, including replay data.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
#[serde(transparent)]
pub struct Projection {
    items: Arc<Vec<SharedItem>>,
    #[serde(skip)]
    source: Option<Conversation>,
}

impl PartialEq for Projection {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.items, &other.items) || self.items == other.items
    }
}

impl Eq for Projection {}

impl From<Vec<SharedItem>> for Projection {
    fn from(items: Vec<SharedItem>) -> Self {
        Self {
            items: Arc::new(items),
            source: None,
        }
    }
}

impl AsRef<[SharedItem]> for Projection {
    fn as_ref(&self) -> &[SharedItem] {
        &self.items
    }
}

impl std::ops::Deref for Projection {
    type Target = [SharedItem];

    fn deref(&self) -> &Self::Target {
        self.as_ref()
    }
}

impl Projection {
    fn with_source(mut self, source: Conversation) -> Self {
        self.source = Some(source);
        self
    }

    /// Visit the frozen items without borrowing the live conversation.
    pub fn messages(&self) -> std::slice::Iter<'_, SharedItem> {
        self.iter()
    }
}

impl<'a> IntoIterator for &'a Projection {
    type Item = &'a SharedItem;
    type IntoIter = std::slice::Iter<'a, SharedItem>;

    fn into_iter(self) -> Self::IntoIter {
        self.messages()
    }
}

#[cfg(feature = "schema")]
impl schemars::JsonSchema for Projection {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed("Projection")
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        <Vec<SharedItem> as schemars::JsonSchema>::json_schema(generator)
    }
}
