//! Provider wire-dialect translators, bounded UTF-8-safe Server-Sent Events
//! framing, provider defaults and configured inference endpoints.
//!
//! [`encode_request`] writes a portable turn directly in its target dialect.
//! [`NativeStream`] and [`decode_reply`] decode Responses, Anthropic Messages and Gemini
//! replies into the same ordered output. Only a finished response authorizes
//! inspection of pending calls. Previews exclude private replay data.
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
mod endpoint;
mod gemini;
mod gemini_reply;
mod openai;
mod profiles;
mod replay;
mod responses;
mod responses_reply;
mod sse;
#[cfg(test)]
mod test_support;
mod translate;

pub use self::catalog::{
    ALL_PROVIDERS, Dialect, ProviderSpec, provider_by_name, resolve_model_slug,
};
pub use self::endpoint::{BaseUrl, Endpoint};
pub use self::gemini::address as gemini_address;
pub use self::profiles::apply_profile;
pub use self::sse::{
    SseEvent, SseSplitter, data as sse_data, ends_event as ends_sse_event, lines as sse_lines,
    lines_inclusive as sse_lines_inclusive,
};
pub use self::translate::{NativeStream, decode_reply, encode_for_provider, encode_request};
