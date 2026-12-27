//! Shared types for models, conversations, tools, and run records.
//! Import these names directly from `runvil_types`.
//!
//! Start with [`InferenceRequest::prompt`] for a text prompt. Read the
//! finished answer even if you also display previews from a [`StreamEventSink`].
//!
//! ```text
//! use runvil_types::{Error, InferenceBroker, InferenceRequest, ModelId};
//!
//! async fn ask(broker: &dyn InferenceBroker, model: ModelId) -> Result<String, Error> {
//!     let request = InferenceRequest::prompt(model, "Which version do we ship?");
//!     Ok(broker.infer(request, None).await?.visible_text())
//! }
//! ```
//!
//! Different models use different names for reasoning levels. Ask for
//! [`ThinkingEffort::Highest`] to select the last level the model lists.
//! Here the model calls that level `high`. You can inspect both the original
//! request and the settings the model will receive.
//!
//! ```text
//! use runvil_types::{
//!     Error, InferenceOptions, InferenceRequest, ModelDescriptor, ModelId, ThinkingEffort,
//!     ThinkingSupport,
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
//! use runvil_types::{
//!     Error, InferenceBroker, InferenceOptions, InferenceRequest, Message, ModelDescriptor,
//!     ToolCall, ToolOffer, ToolReply,
//! };
//!
//! async fn follow_up(
//!     broker: &dyn InferenceBroker,
//!     info: &ModelDescriptor,
//!     tools: Vec<ToolOffer>,
//!     run_local: impl Fn(&ToolCall) -> ToolReply,
//! ) -> Result<String, Error> {
//!     let mut history = vec![Message::user("Check VERSION.")];
//!     let request = InferenceRequest::new(
//!         info.id().clone(),
//!         history.clone(),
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
//!     history.extend(reply.exchange(replies)?);
//!     let next = request.with_messages(history)?;
//!     Ok(broker.infer(next, None).await?.visible_text())
//! }
//! ```
//!
//! [`Error`], [`ErrorCode`], [`ErrorFact`], and [`SourceSpan`] form the
//! universal failure record. [`make_classify_http_failure_error`],
//! [`make_classify_stream_error`], and [`escape_controls`] classify backend
//! HTTP and stream failures without exposing raw provider text in model-facing
//! prose.
//!
//! An [`InferenceBroker`] lists the available models in a [`ModelCatalog`].
//! The Harness uses [`ModelSelection`] to choose models for a run. A prompt
//! refers to a model through a [`ModelBinding`]. To offer a tool, convert
//! its [`ToolDescriptor`] to a [`ToolOffer`]. Read [`InferenceMetrics`]
//! on the completed [`InferenceResponse`] for token counts and timings.
//!
//! ## Invariants
//!
//! - Every failure is an [`Error`] with an [`ErrorCode`]. Model-facing wording
//!   lives in [`Error::prose`] and never includes raw provider error bodies;
//!   bounded, control-escaped provider text goes in [`Error::message`] only.
//! - [`InferenceRequest`] selects one model. Its wire name is the public
//!   selector. The caller resolves it to a local [`ModelId`].
//! - [`InferenceResponse`] checks calls across all output items. Only its
//!   finished client calls are actionable. [`InferenceResponse::exchange`]
//!   pairs them with exactly one result each, preserving original ids.
//! - Wire decoding uses the same checks as construction. Translators check
//!   the format, size, and compatibility of provider-specific replay data.

mod error;
mod future;
mod inference;
mod media;
mod message;
mod model;
mod model_decisions;
mod secret;
mod thinking;
mod timestamp;
mod tool;

pub use crate::error::{
    Error, ErrorCode, ErrorFact, SourceSpan, classify_http_failure, classify_stream_error,
    coordinates, escape_controls, make_classify_http_failure_error, make_classify_stream_error,
    make_context_overflow_error, make_failure_error, make_invalid_id_error,
    make_invalid_parts_error, phrase, place, prose_retry_seconds, with_fact,
};
pub use crate::future::BoxFuture;
pub use crate::inference::broker::{InferenceBroker, OfflineBroker};
pub use crate::inference::exchange::{
    InferenceRequest, InferenceResponse, InferenceStopReason, RawProviderExchange, chat_has_tools,
    validate_history, validate_tool_offers,
};
pub use crate::inference::metrics::{
    ClientTimings, InferenceMetrics, LlamaCppMetrics, TokenUsage, VllmMetrics,
};
pub use crate::inference::options::{InferenceOptions, SamplingTemperature};
pub use crate::inference::round::{InferenceRound, InferenceRoundId, InferenceRoundOrigin};
pub use crate::inference::stream::{
    StreamBlockKind, StreamBlockPosition, StreamDelta, StreamEvent, StreamEventSink,
};
pub use crate::media::{DocumentSource, ImageSource};
pub use crate::message::{
    BlockContent, Message, MessageBlock, MessageRole, ProviderReplayData, TextCitation,
};
pub use crate::model::binding::{ModelBinding, ModelBindingOptions, ModelBindings, is_alias};
pub use crate::model::catalog::{
    ContextWindowLayout, ModelCatalog, ModelControlSupport, ModelControls, ModelDescriptor,
    ModelId, ModelWorkload,
};
pub use crate::model::selection::{ModelRole, ModelSelection};
pub use crate::model_decisions::ModelDecisions;
pub use crate::secret::SecretString;
pub use crate::thinking::{
    ThinkingActivation, ThinkingEffort, ThinkingRequest, ThinkingSupport, is_active_effort_name,
};
pub use crate::timestamp::Timestamp;
pub use crate::tool::definition::descriptor::ToolDescriptor;
pub use crate::tool::definition::ids::{
    PackId, ToolId, is_reserved_pack_id, validate_name_segment,
};
pub use crate::tool::execution::{ToolCallOrigin, ToolCaller, ToolOutput, ToolOutputTrust};
pub use crate::tool::protocol::{
    ToolArgumentNames, ToolArguments, ToolCall, ToolExecutor, ToolOffer, ToolReply, ToolReplyPart,
    make_schema_error, validate_tool_schema,
};
