//! Use an [`Endpoint`] to translate a model turn for a configured server.
//! [`Endpoint::encode_request`] takes an owned request. [`Endpoint::encode_parts`]
//! borrows messages, tools and options. Both check the model and its limits.
//!
//! ```text
//! let body = endpoint.encode_request(&info, request)?;
//! let mut stream = NativeStream::for_endpoint(&endpoint, info.id().name())?;
//! ```
//!
//! For Responses, Anthropic Messages and Gemini use [`Endpoint::decode_reply`]
//! for a buffered reply or [`NativeStream::for_endpoint`] for a stream. This
//! keeps private Responses items tied to their original route. Feed each
//! chunk to [`NativeStream::push`] for previews. Only [`NativeStream::finish`]
//! returns the validated turn that authorizes tool calls.
//!
//! ## Inspect a format
//!
//! Use [`encode_request`], [`encode_for_provider`] and [`decode_reply`] to
//! inspect a dialect independently of a deployment. For example:
//!
//! ```text
//! let body = encode_request(Dialect::Gemini, &request)?;
//! let reply = decode_reply(Dialect::Gemini, model, &recorded_body)?;
//! ```
//!
//! For raw Server-Sent Events, [`SseSplitter`] frames bounded events.
//! [`sse_data`], [`ends_sse_event`], [`sse_lines`] and [`sse_lines_inclusive`]
//! inspect the event data and line boundaries.
//!
//! ## Invariants
//!
//! - Every failure is a [`runvil_types::Error`] with a stable
//!   [`runvil_types::ErrorCode`].
//! - Zero async runtime (`tokio`) and zero HTTP client (`reqwest`) dependencies.
//! - Built-in provider descriptors cover static endpoint URLs, wire dialects,
//!   and credential environment variable names without network I/O.
//! - [`BaseUrl`] validates API roots without echoing rejected URLs, and
//!   [`runvil_types::SecretString`] redacts credentials in `Debug` and `Display` output.
//! - Outbound Anthropic and Gemini request translators shape prefixes of at
//!   least `4,096` UTF-8 bytes for provider KV prefix caching while leaving
//!   smaller payloads unchanged.

mod anthropic;
mod anthropic_reply;
mod catalog;
mod display_name;
mod endpoint;
mod gemini;
mod gemini_reply;
mod openai;
mod profiles;
mod replay;
mod responses;
mod responses_reply;
mod sheet;
mod sse;
#[cfg(test)]
mod test_support;
mod translate;
mod writer;

pub use self::catalog::{
    ALL_PROVIDERS, Dialect, ProviderSpec, provider_by_name, resolve_model_slug,
};
pub use self::display_name::{format_base_name, format_model_label};
pub use self::endpoint::{BaseUrl, Endpoint};
pub use self::gemini::address as gemini_address;
pub use self::profiles::apply_profile;
pub use self::sheet::{ModelSheet, install_model_sheet};
pub use self::sse::{
    SseSplitter, data as sse_data, ends_event as ends_sse_event, lines as sse_lines,
    lines_inclusive as sse_lines_inclusive,
};
pub use self::translate::{NativeStream, decode_reply, encode_for_provider, encode_request};
