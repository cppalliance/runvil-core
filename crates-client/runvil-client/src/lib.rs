//! A client for chat-completions servers, plus the few opt-in extras that the
//! Runvil Gateway adds.
//!
//! [`GatewayClient`] (also exported as [`GatewayBroker`]) is the HTTP client
//! and [`InferenceBroker`] implementation. It sends one round to one server
//! URL and presents the server's shared bearer key when built with one. Every
//! request streams: the server's `/chat/completions` endpoint answers with
//! server-sent events (SSE). [`GatewayClient::complete`] sends the request
//! body and reads the stream within the client's byte cap and per-receive
//! timeout. It calls the caller's callback with each [`Delta`] as it arrives
//! and returns the one [`Completion`] the round produced.
//! [`GatewayClient::fetch_models`] and [`InferenceBroker::models`] list the
//! server's models.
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
//!
//! A round takes its messages as any type that serde writes as a
//! chat-completions message, so a caller with its own message type passes it
//! as it is. [`Message`] is for a caller that has none. [`ToolInfo`] and
//! [`CompletionOptions`] describe the tools and the request settings.
//!
//! ## Invariants
//!
//! - Every failure is an [`Error`] with an [`ErrorCode`]. Its `prose` holds
//!   this crate's own wording and never server text. Server text goes in the
//!   `message` only, bounded and control-escaped.
//! - A credential is never written to logs, `Debug`, `Display`, or error text.
//! - A credential leaves a [`SecretString`] only in an outbound authentication
//!   header (`Authorization`, `x-api-key`, `x-goog-api-key`, or
//!   `x-subscription-token`) or through [`SecretString::expose_secret`], which
//!   a caller uses to write the key where a program that calls the server
//!   itself reads it.
//! - A [`DirectClient`] sends requests without authentication when the
//!   caller supplies a keyless [`Endpoint`].
//! - A Gateway client sends requests without a key only when built with
//!   [`GatewayClient::keyless`], which accepts any endpoint address,
//!   or when [`Gateway::find_env`] finds no key for a loopback URL. A client
//!   built with [`GatewayClient::disabled`] holds no key and sends no
//!   requests.
//! - The reply of a round has passed one set of rules: the byte cap, the
//!   `[DONE]` sentinel, the truncation rule for a batch of tool calls, and the
//!   strict turn parse.

pub use runvil_types::{
    ArgumentNames, BoxFuture, CallMetrics, ClientTiming, Completion, CompletionOptions,
    CompletionResult, Delta, Error, ErrorCode, ErrorFact, InferenceBroker, LlamaTimings, Message,
    ModelBinding, ModelCatalog, ModelId, ModelInfo, ModelInvocation, ModelKind, ModelRole,
    ModelSet, OfflineBroker, PieceSink, RawExchange, ReplyOrigin, Role, Round, RoundId, SourceLoc,
    Temperature, ThinkingMode, ToolArguments, ToolCall, ToolInfo, Usage, VllmMetrics,
    build_request_body, classify_http_failure, coordinates, escape_controls, is_alias,
    make_classify_http_failure_error, make_classify_stream_error, make_context_overflow_error,
    make_failure_error, make_invalid_parts_error, phrase, place, validate_tool_schema, with_fact,
};

mod direct;
#[cfg(feature = "discovery")]
mod discovery;
mod gateway;
mod pacer;
mod retry;
mod search;
mod transport;
mod wire;

pub use runvil_providers::{
    ALL_PROVIDERS, BaseUrl, Dialect, Endpoint, ProviderSpec, provider_by_name, resolve_model_slug,
};

pub use crate::direct::DirectClient;
pub use crate::gateway::{Gateway, GatewayEndpoint, SecretString};
pub use crate::search::{
    DEFAULT_BRAVE_BASE_URL, RateLimit, SafeSearch, SearchFreshness, SearchRequest, SearchResult,
    SearchResults, WEB_SEARCH_RESOURCE, WebSearchClient, WebSearchResource, canonicalize_web_url,
    clean_web_url,
};
pub use crate::transport::{GatewayBroker, GatewayClient};
