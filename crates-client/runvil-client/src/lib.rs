//! Run one model turn through a direct provider or the Runvil Gateway.
//! Use [`InferenceRequest::prompt`] for a question, or [`InferenceRequest::new`]
//! for a conversation with tools. Both routes implement [`InferenceBroker::infer`].
//! Read [`InferenceResponse::visible_text`] for the answer. Authorize only
//! [`InferenceResponse::pending_calls`] and use [`InferenceResponse::exchange`]
//! to append the complete reply and its matching tool results to history.
//!
//! For a configured set of direct models, build a [`Broker`] from
//! [`BrokerConfig`]. It supplies the selected model and role bindings to
//! ordinary and journaled runs. Its catalog is local. Use [`DirectClient`]
//! for one endpoint or explicit provider discovery, [`GatewayClient`] for
//! a Gateway and [`OfflineBroker`] when model access is disabled. All four
//! implement [`InferenceBroker`].
//!
//! ```text
//! let config = BrokerConfig::new(endpoints)
//!     .with_model("gemini/gemini-2.5-pro")
//!     .with_role(ModelRole::Fast, "gemini/gemini-2.5-flash");
//! let broker = Arc::new(Broker::new(config)?);
//! let setup = RunSetup::new(recorder, broker.clone(), timer);
//! ```
//!
//! [`GatewayClient`] sends one round to one server URL and presents the
//! server's shared bearer key when built with one. Inference uses
//! `POST /v1/infer`. The optional callback receives previews while
//! the client waits for one validated final response. A broken stream fails
//! the round, even when the previews looked complete.
//! Both Gateway discovery calls use `GET /v1/models`.
//! [`GatewayClient::fetch_models`] retains sparse entries for display.
//! [`InferenceBroker::models`] skips entries without a context window and
//! rejects a zero window or a missing thinking mode on the remaining entries.
//!
//! [`Gateway`] says where a Gateway is and how to log in. A program that knows
//! the address builds one with [`Gateway::new`]. A program configured through
//! the environment calls [`Gateway::find_env`]. With the `discovery` feature,
//! which is on by default, `Gateway::find` reads the file that a Gateway on
//! this machine writes. [`Gateway::client`] makes the [`GatewayClient`] for it.
//! [`GatewayEndpoint`] is an alias for [`BaseUrl`].
//!
//! [`DirectClient::from_endpoint`] selects a model on a local or cloud
//! [`Endpoint`]. Each endpoint has an ID for routing, a shared [`ProviderSpec`]
//! for its name and [`Dialect`], a [`BaseUrl`] and an optional [`SecretString`].
//! [`BrokerPool`] shares HTTP connections and quota state across direct brokers.
//! Local catalogs start with exact provider profiles. To use live deployment
//! facts, pass the matching [`DirectClient::fetch_models`] entry to
//! [`DirectClient::with_model_info`] or [`BrokerConfig::with_model_info`].
//! A plain request also works on an unknown model. An explicit reasoning
//! selection requires verified support.
//!
//! ```text
//! let info = client.model_info();
//! let request = InferenceRequest::prompt(info.id().clone(), "Review this change.")
//!     .with_options(InferenceOptions::default().with_effort(Effort::Highest))
//!     .resolve_for(info)?;
//! let reply = client.infer(request, None).await?;
//! ```
//!
//! For a local model such as an Unsloth deployment, verify the loaded
//! template's on and off behavior first (see [`Endpoint::validate_model_info`]).
//! Discovery alone never opts a template in. Install the same snapshot with
//! [`BrokerConfig::with_model_info`] when configuring multiple models.
//!
//! ```text
//! let mut info = client.model_info().clone();
//! info.thinking = Some(ThinkingMode::Switchable);
//! info.controls.verified_template_switch = true;
//! let client = client.with_model_info(info)?;
//! let request = InferenceRequest::prompt(client.model_id().clone(), "Summarize this.")
//!     .with_options(InferenceOptions::default().with_thinking(Thinking::Disabled));
//! let reply = client.infer(request, None).await?;
//! ```
//!
//! [`Message`] preserves the order of blocks and provider replay data.
//! [`ToolDefinition`] and [`InferenceOptions`] describe tools and settings.
//!
//! ## Invariants
//!
//! - Every failure is an [`Error`] with an [`ErrorCode`]. Its `prose` holds
//!   this crate's own wording and never server text. Server text goes in the
//!   `message` only, bounded and control-escaped.
//! - A credential is never written to logs, `Debug`, `Display`, or error text.
//! - The client uses [`SecretString::expose_secret`] to set each outbound
//!   authentication header (`Authorization`, `x-api-key`, `x-goog-api-key`,
//!   or `x-subscription-token`). [`BrokerPool`] identifies a credential by
//!   its SHA-256 fingerprint and keeps authentication on each request.
//! - A [`DirectClient`] sends requests without authentication when the
//!   caller supplies a keyless [`Endpoint`].
//! - A Gateway client sends requests without a key only when built with
//!   [`GatewayClient::keyless`], which accepts any endpoint address,
//!   or when [`Gateway::find_env`] finds no key for a loopback URL. A client
//!   built with [`GatewayClient::disabled`] holds no key and sends no
//!   requests.
//! - Each decoder enforces the response byte cap and its protocol's terminal
//!   signal. Validation rejects partial calls before a tool can run.

pub use runvil_types::{
    ArgumentNames, Block, BlockIndex, BlockKind, BlockType, BoxFuture, CallMetrics, Citation,
    ClientTiming, ContextKind, ControlSupport, Delta, Document, Effort, Error, ErrorCode,
    ErrorFact, EventSink, Executor, Image, InferenceBroker, InferenceEvent, InferenceOptions,
    InferenceRequest, InferenceResponse, LlamaTimings, Message, ModelBinding, ModelCatalog,
    ModelControls, ModelId, ModelInfo, ModelInvocation, ModelKind, ModelRole, ModelSelection,
    ModelSet, OfflineBroker, ProviderData, RawExchange, ReplyOrigin, ResultPart, Role, Round,
    RoundId, SourceLoc, StopReason, Temperature, Thinking, ThinkingMode, ThinkingOn, ToolArguments,
    ToolCall, ToolDefinition, ToolInfo, ToolResult, Usage, VllmMetrics, classify_http_failure,
    coordinates, escape_controls, is_alias, make_classify_http_failure_error,
    make_classify_stream_error, make_context_overflow_error, make_failure_error,
    make_invalid_parts_error, phrase, place, validate_tool_schema, with_fact,
};

mod broker;
mod direct;
#[cfg(feature = "discovery")]
mod discovery;
mod gateway;
pub mod gateway_protocol;
mod pacer;
mod pool;
mod retry;
mod search;
mod transport;
mod wire;

pub use runvil_providers::{
    ALL_PROVIDERS, BaseUrl, Dialect, Endpoint, ProviderSpec, provider_by_name, resolve_model_slug,
};

pub use crate::broker::{Broker, BrokerConfig};
pub use crate::direct::DirectClient;
pub use crate::gateway::{Gateway, GatewayEndpoint, SecretString};
pub use crate::pool::BrokerPool;
pub use crate::search::{
    DEFAULT_BRAVE_BASE_URL, RateLimit, SafeSearch, SearchFreshness, SearchRequest, SearchResult,
    SearchResults, WEB_SEARCH_RESOURCE, WebSearchClient, WebSearchResource, canonicalize_web_url,
    clean_web_url,
};
pub use crate::transport::GatewayClient;
