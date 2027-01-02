//! Shared vocabulary for models, message blocks, tools, and run records.
//! Import these names directly from `runvil_types`.
//!
//! Different models use different names for reasoning levels. Ask for
//! [`ThinkingEffort::Highest`] to select the last level the model lists.
//! Here the model calls that level `high`.
//!
//! ```text
//! use runvil_types::{
//!     Error, InferenceOptions, ModelDescriptor, ModelId, ThinkingEffort, ThinkingSupport,
//! };
//!
//! let info = ModelDescriptor::new(
//!     ModelId::new("local", "reviewer")?,
//!     "Reviewer",
//!     None,
//!     ThinkingSupport::Switchable,
//! )
//! .with_effort_levels(vec!["low".into(), "high".into()]);
//! let options = InferenceOptions::default().with_effort(ThinkingEffort::Highest);
//! let selected = options.resolve_for(&info, false)?;
//! assert_eq!(selected.effort, Some(ThinkingEffort::from("high")));
//! ```
//!
//! [`Error`], [`ErrorCode`], [`ErrorFact`], and [`SourceSpan`] form the
//! universal failure record. [`make_classify_http_failure_error`],
//! [`make_classify_stream_error`], and [`escape_controls`] classify backend
//! HTTP and stream failures without exposing raw provider text in model-facing
//! prose.
//!
//! A [`ModelCatalog`] lists the available deployments.
//! The Harness uses [`ModelSelection`] to choose models for a run. A prompt
//! refers to a model through a [`ModelBinding`]. To offer a tool, convert
//! its [`ToolDescriptor`] to a [`ToolOffer`]. Read [`InferenceMetrics`]
//! for token counts and timings.
//!
//! ## Invariants
//!
//! - Every failure is an [`Error`] with an [`ErrorCode`]. Model-facing wording
//!   lives in [`Error::prose`] and never includes raw provider error bodies;
//!   bounded, control-escaped provider text goes in [`Error::message`] only.
//! - A [`ModelId`] identifies one model on a specific server.
//! - Wire decoding uses the same checks as construction. Translators check
//!   the format, size, and compatibility of provider-specific replay data.

mod error;
mod future;
mod inference;
mod media;
mod message;
mod model;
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
pub use crate::inference::exchange::{InferenceStopReason, RawProviderExchange};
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
    BlockContent, MessageBlock, MessageRole, ProviderReplayData, TextCitation,
};
pub use crate::model::binding::{ModelBinding, ModelBindingOptions, ModelBindings, is_alias};
pub use crate::model::catalog::{
    ContextWindowLayout, InputModalities, ModelCatalog, ModelControlSupport, ModelControls,
    ModelDeprecation, ModelDescriptor, ModelId, ModelWorkload, OutputModalities,
};
pub use crate::model::selection::{
    ModelRole, ModelRoleMember, ModelSelection, ModelTarget, RoleAssignment,
};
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
