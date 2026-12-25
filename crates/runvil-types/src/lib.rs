//! Shared vocabulary for one model turn, from request to replay.
//!
//! Start with [`InferenceRequest::prompt`] for a text prompt. Read the
//! finished answer even if you also display previews from an [`EventSink`].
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
//! To select the highest advertised active effort, use
//! `InferenceOptions::default().with_effort(Effort::Highest)`. An exact
//! spelling such as `"max"` is literal. For a native token allowance use
//! `with_thinking_budget` with a positive count. See [`ModelControls`] for
//! deployment facts and [`InferenceOptions::resolve_for`] for validation.
//!
//! ```text
//! let options = InferenceOptions::default().with_effort(Effort::Highest);
//! let request = InferenceRequest::prompt(info.id().clone(), "Review this change.")
//!     .with_options(options)
//!     .resolve_for(&info)?;
//! let asked = request.requested_options();
//! let selected = request.options();
//! ```
//!
//! For tools, authorize each pending call locally. Append the entire exchange,
//! including signed blocks and errors, before submitting the next round.
//!
//! ```text
//! use runvil_types::{Error, InferenceBroker, InferenceRequest, Message,
//!                    ToolCall, ToolDefinition, ToolResult};
//!
//! async fn follow_up(
//!     broker: &dyn InferenceBroker, info: &runvil_types::ModelInfo, tools: Vec<ToolDefinition>,
//!     run_local: impl Fn(&ToolCall) -> Result<ToolResult, Error>,
//! ) -> Result<String, Error> {
//!     let mut history = vec![Message::user("Check VERSION.")];
//!     let request = InferenceRequest::new(info.id().clone(), history.clone(), tools, Default::default())?
//!         .resolve_for(info)?;
//!     let reply = broker.infer(request.clone(), None).await?;
//!     let calls = reply.pending_calls();
//!     if calls.is_empty() {
//!         return Ok(reply.visible_text());
//!     }
//!     let results = calls.into_iter().map(run_local).collect::<Result<Vec<_>, _>>()?;
//!     history.extend(reply.exchange(results)?);
//!     let next = request.with_messages(history)?;
//!     Ok(broker.infer(next, None).await?.visible_text())
//! }
//! ```
//!
//! [`Error`], [`ErrorCode`], [`ErrorFact`], and [`SourceLoc`] form the
//! universal failure record. [`make_classify_http_failure_error`],
//! [`make_classify_stream_error`], and [`escape_controls`] classify backend
//! HTTP and stream failures without exposing raw provider text in model-facing
//! prose.
//!
//! [`ModelId`], [`ModelInfo`], [`ModelKind`], [`ModelCatalog`], [`ModelRole`],
//! and [`ThinkingMode`] describe catalogued models. [`ToolInfo`] describes
//! callable tools, prompt contracts, and function schemas. [`Message`],
//! [`Role`], [`Temperature`], [`ModelInvocation`], [`InferenceOptions`],
//! [`ModelBinding`], and [`ModelSet`] shape requests. [`InferenceResponse`]
//! preserves ordered output and exposes the work a caller may dispatch.
//! [`CallMetrics`], [`Usage`], [`LlamaTimings`], [`VllmMetrics`], and
//! [`ClientTiming`] record per-call measurements. [`InferenceBroker`],
//! [`ModelSelection`], [`OfflineBroker`], [`EventSink`], [`Round`],
//! [`RoundId`], [`ReplyOrigin`], and [`BoxFuture`] define the async inference seam.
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

mod broker;
mod catalog;
mod error;
mod event;
mod message;
mod metrics;
mod reply;
mod request;
mod resolution;
mod tool;

pub use crate::broker::{
    BoxFuture, InferenceBroker, ModelSelection, OfflineBroker, ReplyOrigin, Round, RoundId,
};
pub use crate::catalog::{
    ContextKind, ControlSupport, ModelCatalog, ModelControls, ModelId, ModelInfo, ModelKind,
    ModelRole, ThinkingMode, ThinkingOn,
};
pub use crate::error::{
    Error, ErrorCode, ErrorFact, SourceLoc, classify_http_failure, coordinates, escape_controls,
    make_classify_http_failure_error, make_classify_stream_error, make_context_overflow_error,
    make_failure_error, make_invalid_id_error, make_invalid_parts_error, phrase, place,
    prose_retry_seconds, with_fact,
};
pub use crate::event::{BlockIndex, BlockType, Delta, EventSink, InferenceEvent};
pub use crate::message::{
    Block, BlockKind, Citation, Document, Executor, Image, Message, ProviderData, ResultPart,
    ToolResult,
};
pub use crate::metrics::{CallMetrics, ClientTiming, LlamaTimings, Usage, VllmMetrics};
pub use crate::reply::{
    ArgumentNames, InferenceResponse, RawExchange, StopReason, ToolArguments, ToolCall,
};
pub use crate::request::{
    InferenceOptions, InferenceRequest, ModelBinding, ModelInvocation, ModelSet, Role, Temperature,
    Thinking, ToolDefinition, chat_has_tools, is_alias, make_schema_error, validate_tool_schema,
};
pub use crate::resolution::{Effort, is_active_effort_name};
pub use crate::tool::ToolInfo;
