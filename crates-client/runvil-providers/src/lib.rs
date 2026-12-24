//! Provider wire-dialect translators, bounded UTF-8-safe Server-Sent Events
//! framing, provider defaults and configured inference endpoints.
//!
//! This crate declares no async runtime and no HTTP client dependency. It
//! translates OpenAI-shaped chat requests and streams to and from Anthropic
//! Messages and Google Gemini dialects, resolves `<provider>/<model>` slugs to
//! built-in provider defaults and credential environment variables, and reports
//! failures as universal [`runvil_types::Error`] values.
//!
//! ## Invariants
//!
//! - Every failure is a [`runvil_types::Error`] with a stable
//!   [`runvil_types::ErrorCode`].
//! - Zero async runtime (`tokio`) and zero HTTP client (`reqwest`) dependencies.
//! - Built-in provider descriptors cover static endpoint URLs, wire dialects,
//!   and credential environment variable names without network I/O.
//! - [`BaseUrl`] validates API roots without echoing rejected URLs, and
//!   [`SecretString`] redacts credentials in `Debug` and `Display` output.
//! - Outbound Anthropic and Gemini request translators shape prefixes of at
//!   least `4,096` UTF-8 bytes for provider KV prefix caching while leaving
//!   smaller payloads unchanged.

mod anthropic;
mod catalog;
mod endpoint;
mod gemini;
mod sse;
mod translate;

pub use self::anthropic::{AnthropicStream, request as anthropic_request};
pub use self::catalog::{
    ALL_PROVIDERS, Dialect, ProviderSpec, provider_by_name, resolve_model_slug,
};
pub use self::endpoint::{BaseUrl, Endpoint, SecretString};
pub use self::gemini::{GeminiStream, address as gemini_address, request as gemini_request};
pub use self::sse::{
    SseEvent, SseSplitter, data as sse_data, ends_event as ends_sse_event, lines as sse_lines,
    lines_inclusive as sse_lines_inclusive,
};
pub use self::translate::{Provider, ProviderStream, wants_usage};
