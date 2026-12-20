//! Shared model, error, metrics, and broker vocabulary for chat-completions
//! clients and Hosts.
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
//! [`Role`], [`Temperature`], [`ModelInvocation`], [`CompletionOptions`],
//! [`ModelBinding`], [`ModelSet`], and [`build_request_body`] shape
//! chat-completions requests. [`Completion`], [`CompletionResult`], [`ToolCall`], [`ToolArguments`], [`ArgumentNames`],
//! [`RawExchange`], and [`Delta`] represent decoded model replies.
//! [`CallMetrics`], [`Usage`], [`LlamaTimings`], [`VllmMetrics`], and
//! [`ClientTiming`] record per-call measurements. [`InferenceBroker`],
//! [`OfflineBroker`], [`PieceSink`], [`Round`], [`RoundId`], [`ReplyOrigin`],
//! and [`BoxFuture`] define the async inference seam.
//!
//! ## Invariants
//!
//! - Every failure is an [`Error`] with an [`ErrorCode`]. Model-facing wording
//!   lives in [`Error::prose`] and never includes raw provider error bodies;
//!   bounded, control-escaped provider text goes in [`Error::message`] only.
//! - [`build_request_body`] is the single builder for streaming
//!   chat-completions request JSON, and [`Temperature`] guarantees finite
//!   sampling temperatures in `[0.0, 2.0]`.
//! - [`ToolCall::from_parts`] and [`Completion::from_result`] validate
//!   non-blank identifiers, object arguments, non-empty tool-call batches, and
//!   unique tool-call ids within a turn.

mod broker;
mod catalog;
mod error;
mod metrics;
mod reply;
mod request;
mod tool;

pub use crate::broker::{
    BoxFuture, InferenceBroker, OfflineBroker, PieceSink, ReplyOrigin, Round, RoundId,
};
pub use crate::catalog::{ModelCatalog, ModelId, ModelInfo, ModelKind, ModelRole, ThinkingMode};
pub use crate::error::{
    Error, ErrorCode, ErrorFact, SourceLoc, classify_http_failure, coordinates, escape_controls,
    make_classify_http_failure_error, make_classify_stream_error, make_completion_error,
    make_context_overflow_error, make_empty_reply_error, make_failure_error,
    make_invalid_parts_error, phrase, place, with_fact,
};
pub use crate::metrics::{CallMetrics, ClientTiming, LlamaTimings, Usage, VllmMetrics};
pub use crate::reply::{
    ArgumentNames, Completion, CompletionResult, Delta, RawExchange, ToolArguments, ToolCall,
};
pub use crate::request::{
    CompletionOptions, Message, ModelBinding, ModelInvocation, ModelSet, Role, Temperature,
    build_request_body, is_alias, validate_tool_schema,
};
pub use crate::tool::ToolInfo;
