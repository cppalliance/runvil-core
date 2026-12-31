//! The universal error: one [`Error`] record that can describe any Engine or
//! client failure, by a stable [`ErrorCode`], text for people and for the
//! model, an optional [`SourceSpan`], and values named by [`ErrorFact`].
//!
//! [`make_classify_http_failure_error`] takes a non-success status and its
//! bounded, control-escaped body, and [`classify_http_failure`] classifies
//! against a bounded raw body while attaching a shorter control-escaped
//! diagnostic detail. [`make_classify_stream_error`] applies the
//! same body-text rules to an error envelope that arrives inside a 200 stream,
//! where there is no status. All three append the escaped detail to the
//! error's message and never put it in the prose.

use std::collections::BTreeMap;
use std::fmt;
use std::num::NonZeroU32;

use serde::{Deserialize, Deserializer, Serialize, de};
use serde_json::Value;

#[cfg(test)]
#[path = "error-tests.rs"]
mod tests;

/// The specific an empty reply adds to its phrase when the reader dropped a
/// reasoning side channel that it could not use as answer text.
const REASONING_IGNORED: &str = "reasoning content was present but ignored";

/// The specific an empty reply adds to its phrase when the model hit the
/// output token limit while reasoning before producing any reply or tool call.
const REASONING_EXHAUSTED: &str =
    "hit max_tokens during reasoning; raise max_tokens or lower the reasoning effort or budget";

/// The fixed phrase for a request whose messages could not be serialized as
/// chat messages.
const INVALID_REQUEST_PHRASE: &str = "the request messages could not be sent as chat messages";

/// Body phrases the known backends emit when a request exceeds the model's
/// context window (OpenAI and compatible gateways, Anthropic, llama.cpp,
/// vLLM), matched case-insensitively.
const OVERFLOW_PHRASES: &[&str] = &[
    "context length",
    "context window",
    "context size",
    "context_length_exceeded",
    "maximum context length",
    "prompt is too long",
    "too many tokens",
    "exceeds the available context size",
    "exceed_context_size",
    "input is too long",
    "exceeds the maximum number of tokens",
    "too large for model",
];

/// Body substrings that mark a 429 as a hard or long-horizon quota failure
/// even when the provider also includes a retry hint.
const HARD_QUOTA_PHRASES: &[&str] = &[
    "insufficient_quota",
    "perday",
    "per_day",
    "per day",
    "daily quota",
    "permonth",
    "per_month",
    "monthly quota",
    "credit balance",
    "out of credit",
    "billing hard limit",
];

/// Body substrings that mark a 429 as a transient per-second or per-minute
/// rate limit even when the provider calls the bucket a "quota".
const TRANSIENT_429_PHRASES: &[&str] = &[
    "retrydelay",
    "perminute",
    "per_minute",
    "per minute",
    "tokens per min",
    "requests per min",
    "persecond",
    "per_second",
    "per second",
    "per100seconds",
    "rate_limit_exceeded",
    "rate_limit_error",
];

/// Longest body-stated retry delay (in seconds) still treated as a transient
/// rate limit rather than a long-horizon quota lockout.
const MAX_TRANSIENT_429_RETRY_SECS: f64 = 300.0;

/// Fallback body words that mark a 429 as a spent quota when neither hard-quota
/// nor transient rate-limit markers matched.
const QUOTA_WORDS: &[&str] = &["quota", "billing", "insufficient_quota", "credit"];

/// Body words that mark a refusal on content policy grounds.
const REFUSAL_WORDS: &[&str] = &["content_filter", "content policy", "safety", "refus"];

/// The message for a 401 or 403, which says more than the generic
/// unavailable phrase.
const CREDENTIALS_PHRASE: &str = "the model backend did not accept the credentials";

/// A failure reported by Runvil, with separate text for people and for the
/// model.
///
/// Match [`Error::code`] to decide how to handle it. Use `message` for
/// diagnosis and `prose` when answering a model. Keep raw provider errors out
/// of `prose`. Check `at` for the source location and `facts` for details such
/// as a rejected name or token limit.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct Error {
    /// Which failure this is.
    pub code: ErrorCode,
    /// The full diagnostic for logs and people, causes included.
    pub message: String,
    /// The text the model reads: what failed, and what to do instead or that
    /// it can never work.
    pub prose: String,
    /// Where it happened, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<SourceSpan>,
    /// The values the failure names, such as a path or a task id.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub facts: BTreeMap<ErrorFact, Value>,
}

impl Error {
    /// Builds an error with no location and no facts.
    #[must_use]
    pub fn new(code: ErrorCode, message: impl Into<String>, prose: impl Into<String>) -> Error {
        Error {
            code,
            message: message.into(),
            prose: prose.into(),
            at: None,
            facts: BTreeMap::new(),
        }
    }

    /// Uses the same text for the diagnostic and the prose a model reads.
    /// Only pass text safe to show the model. Add diagnostic details with
    /// [`Error::with_cause`] or [`Error::with_detail`].
    #[must_use]
    pub fn from_text(code: ErrorCode, text: impl Into<String>) -> Error {
        let text = text.into();
        Error::new(code, text.clone(), text)
    }

    /// The failure of a canceled run, of a call whose effect the caller
    /// dropped, or of a block that re-raised a caught `canceled` error value
    /// with no `task` after another suspending call.
    #[must_use]
    pub fn canceled() -> Error {
        make_failure_error(
            ErrorCode::Canceled,
            "canceled: the run was canceled or this call was stopped",
        )
    }

    /// Whether this error is a cancel rather than a failure: its code is
    /// [`ErrorCode::Canceled`]. A run that ends with an error ends canceled
    /// exactly when this holds.
    #[must_use]
    pub fn is_canceled(&self) -> bool {
        self.code == ErrorCode::Canceled
    }

    /// Whether the requested literal effort level is unavailable on a
    /// deployment that offers other active levels. Only this case sets
    /// [`ErrorFact::Reason`] to `unsupported_setting` and [`ErrorFact::Name`]
    /// to `effort` together. A deployment that lacks thinking or named levels
    /// cannot use a substitute level and returns `false`, as do failures
    /// involving other controls such as temperature or tools.
    #[must_use]
    pub fn is_unsupported_effort(&self) -> bool {
        self.code == ErrorCode::InvalidValue
            && self.facts.get(&ErrorFact::Reason).and_then(Value::as_str)
                == Some("unsupported_setting")
            && self.facts.get(&ErrorFact::Name).and_then(Value::as_str) == Some("effort")
    }

    /// Whether the provider rejected the credential with HTTP 401 or 403.
    /// Returns the status only when `self.code` is [`ErrorCode::Unavailable`],
    /// [`ErrorFact::Reason`] is `provider_rejected_key`, and
    /// [`ErrorFact::HttpStatus`] is the integer `401` or `403`. Malformed
    /// facts, missing credentials, synthetic in-stream statuses, and unrelated
    /// failures return `None`.
    #[must_use]
    pub fn provider_rejection_status(&self) -> Option<u16> {
        if self.code != ErrorCode::Unavailable
            || self.facts.get(&ErrorFact::Reason).and_then(Value::as_str)
                != Some("provider_rejected_key")
        {
            return None;
        }
        let status = self
            .facts
            .get(&ErrorFact::HttpStatus)
            .and_then(Value::as_u64)?;
        match status {
            401 => Some(401),
            403 => Some(403),
            _ => None,
        }
    }

    /// Builds a model or client failure with the code's fixed [`phrase`] as
    /// both its message and its prose.
    #[must_use]
    pub fn phrased(code: ErrorCode) -> Error {
        Error::from_text(code, phrase(code))
    }

    /// Builds a failure with the code's fixed [`phrase`], then `: ` and
    /// `specific`, which this crate's or the caller's own code wrote.
    #[must_use]
    pub fn specific(code: ErrorCode, specific: impl fmt::Display) -> Error {
        Error::from_text(code, format!("{}: {specific}", phrase(code)))
    }

    /// Builds a [`ErrorCode::MalformedResponse`] failure with `specific`
    /// appended after `: `.
    #[must_use]
    pub fn malformed(specific: impl fmt::Display) -> Error {
        Error::specific(ErrorCode::MalformedResponse, specific)
    }

    /// Builds an [`ErrorCode::InvalidValue`] failure for messages that could
    /// not be written as chat messages, with `specific` appended after `: `.
    #[must_use]
    pub fn invalid_request(specific: impl fmt::Display) -> Error {
        Error::from_text(
            ErrorCode::InvalidValue,
            format!("{INVALID_REQUEST_PHRASE}: {specific}"),
        )
    }

    /// Builds an [`ErrorCode::Unavailable`] failure with its fixed phrase.
    #[must_use]
    pub fn unavailable() -> Error {
        Error::phrased(ErrorCode::Unavailable)
    }

    /// Builds an [`ErrorCode::EmptyReply`] failure, extending its phrase when
    /// `reasoning_present` indicates a reasoning side channel was ignored.
    #[must_use]
    pub fn empty_reply(reasoning_present: bool) -> Error {
        Self::empty_reply_for(reasoning_present, None)
    }

    /// Builds an [`ErrorCode::EmptyReply`] failure and records
    /// `finish_reason` under [`ErrorFact::FinishReason`] when present.
    ///
    /// When `reasoning_present` is true and `finish_reason` is `"length"`, the
    /// message and prose explain that the reply hit `max_tokens` during
    /// reasoning and suggest raising `max_tokens` or lowering the reasoning
    /// effort or budget.
    #[must_use]
    pub fn empty_reply_for(reasoning_present: bool, finish_reason: Option<&str>) -> Error {
        let mut error = if reasoning_present && finish_reason == Some("length") {
            Error::specific(ErrorCode::EmptyReply, REASONING_EXHAUSTED)
        } else if reasoning_present {
            Error::specific(ErrorCode::EmptyReply, REASONING_IGNORED)
        } else {
            Error::phrased(ErrorCode::EmptyReply)
        };
        if let Some(reason) = finish_reason {
            error
                .facts
                .insert(ErrorFact::FinishReason, Value::from(reason));
        }
        error
    }

    /// Builds an [`ErrorCode::InvalidValue`] setup failure with `reason`
    /// stored under [`ErrorFact::Reason`].
    #[must_use]
    pub fn setup(reason: &'static str, message: impl Into<String>) -> Error {
        let mut error = Error::from_text(ErrorCode::InvalidValue, message);
        error.facts.insert(ErrorFact::Reason, Value::from(reason));
        error
    }

    /// Replaces the model-facing prose of this error while keeping its
    /// message unchanged.
    #[must_use]
    pub fn with_prose(mut self, prose: impl Into<String>) -> Error {
        self.prose = prose.into();
        self
    }

    /// Appends server or detail text to the message after `: `. The prose
    /// stays as it was.
    #[must_use]
    pub fn with_detail(mut self, text: &str) -> Error {
        self.message.push_str(": ");
        self.message.push_str(text);
        self
    }

    /// Appends `cause`, and each cause under it, to the message after `: `,
    /// skipping any text the message already holds. A cause whose text
    /// starts with the message's end and then `: ` adds only what follows.
    /// The prose stays as it was.
    #[must_use]
    pub fn with_cause(mut self, cause: &(dyn std::error::Error + 'static)) -> Error {
        let mut text = String::new();
        let mut next = Some(cause);
        while let Some(current) = next {
            text.clear();
            let _ = fmt::Write::write_fmt(&mut text, format_args!("{current}"));
            if !text.is_empty() && !self.message.contains(&text) {
                let repeated = text
                    .rmatch_indices(": ")
                    .map(|(at, _)| at)
                    .find(|&at| at > 0 && self.message.ends_with(&text[..at]));
                if let Some(at) = repeated {
                    self.message.push_str(&text[at..]);
                } else {
                    self.message.push_str(": ");
                    self.message.push_str(&text);
                }
            }
            next = current.source();
        }
        self
    }

    /// Returns the self-contained text of the failure: the message, with
    /// its causes, then where the failure happened.
    ///
    /// A structure or fence failure, the parser's own, ends with its
    /// prompt name, file (when non-empty), line, and column, each when known,
    /// as `(prompt {name}, {file}, line {line}, column {column})`. A
    /// frontmatter failure omits the prompt name and ends with
    /// `({file}, line {line}, column {column})` (each part when known): it
    /// predates the prompt's name, and its `Name` fact, when it has one, is
    /// the refused Pack id or the repeated `prompts:` entry. Any other
    /// failure with a location ends with it as `(at {file}:{line})`: its
    /// prompt file and line, or for an internal fault the Rust source file
    /// and line of the broken invariant.
    #[must_use]
    pub fn located_message(&self) -> String {
        let mut rendered = String::with_capacity(self.message.len() + 32);
        rendered.push_str(&self.message);
        write_location(self, &mut rendered);
        rendered
    }
}

/// Appends the parenthesized location suffix for `error` directly into `out`,
/// when `error` has a location or parser prompt name to display.
fn write_location(error: &Error, out: &mut String) {
    match error.code {
        ErrorCode::FrontmatterInvalid | ErrorCode::StructureInvalid | ErrorCode::FenceInvalid => {
            let prompt_name = error
                .facts
                .get(&ErrorFact::Name)
                .filter(|_| error.code != ErrorCode::FrontmatterInvalid)
                .and_then(Value::as_str);
            if prompt_name.is_none() && error.at.is_none() {
                return;
            }
            out.push_str(" (");
            let mut sep = "";
            if let Some(name) = prompt_name {
                let _ = fmt::Write::write_fmt(out, format_args!("{sep}prompt {name}"));
                sep = ", ";
            }
            if let Some(at) = &error.at {
                if !at.file.is_empty() {
                    let _ = fmt::Write::write_fmt(out, format_args!("{sep}{}", at.file));
                    sep = ", ";
                }
                let _ = fmt::Write::write_fmt(
                    out,
                    format_args!("{sep}line {}, column {}", at.start_line, at.start_column),
                );
            }
            out.push(')');
        }
        _ => {
            if let Some(at) = &error.at {
                let _ = fmt::Write::write_fmt(out, format_args!(" (at {})", coordinates(at)));
            }
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Error {}

/// A range of text in a source file, such as the part of a prompt that caused
/// an error.
///
/// Use [`Error::at`] to find the range to highlight. Lines and columns
/// start at 1. Count each Rust `char` as one column. A letter followed by a
/// separate accent counts as two columns even when displayed as one letter.
/// Include the start position and stop just before the end. A range with
/// equal endpoints is empty.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SourceSpan {
    /// The file. Its extension tells its kind, such as `.md` for a prompt or
    /// `.rs` for Rust.
    pub file: String,
    /// The line the range starts on.
    pub start_line: NonZeroU32,
    /// The column the range starts at.
    pub start_column: NonZeroU32,
    /// The line of the end position.
    pub end_line: NonZeroU32,
    /// The column of the end position, which the range excludes.
    pub end_column: NonZeroU32,
}

#[cfg(feature = "schema")]
impl schemars::JsonSchema for SourceSpan {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed("SourceSpan")
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        #[derive(schemars::JsonSchema)]
        #[serde(deny_unknown_fields)]
        #[expect(
            dead_code,
            reason = "fields exist solely to generate the matching JSON Schema"
        )]
        struct SourceSpanWire {
            /// The file. Its extension tells its kind, such as `.md` for a prompt or
            /// `.rs` for Rust.
            file: String,
            /// The line the range starts on.
            start_line: NonZeroU32,
            /// The column the range starts at.
            start_column: NonZeroU32,
            /// The line of the end position.
            end_line: NonZeroU32,
            /// The column of the end position, which the range excludes.
            end_column: NonZeroU32,
        }

        SourceSpanWire::json_schema(generator)
    }
}

impl<'de> Deserialize<'de> for SourceSpan {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Wire {
            file: String,
            start_line: NonZeroU32,
            start_column: NonZeroU32,
            end_line: NonZeroU32,
            end_column: NonZeroU32,
        }

        let wire = Wire::deserialize(deserializer)?;
        SourceSpan::new(
            wire.file,
            wire.start_line,
            wire.start_column,
            wire.end_line,
            wire.end_column,
        )
        .ok_or_else(|| de::Error::custom("source span end position precedes start position"))
    }
}

impl SourceSpan {
    /// Builds a range, or `None` when the end comes before the start.
    #[must_use]
    pub fn new(
        file: impl Into<String>,
        start_line: NonZeroU32,
        start_column: NonZeroU32,
        end_line: NonZeroU32,
        end_column: NonZeroU32,
    ) -> Option<SourceSpan> {
        ((end_line, end_column) >= (start_line, start_column)).then(|| SourceSpan {
            file: file.into(),
            start_line,
            start_column,
            end_line,
            end_column,
        })
    }

    /// Builds the range covering all of `line`, from column 1 up to column 1
    /// of the next line. On line `u32::MAX` the range is empty.
    #[must_use]
    pub fn line(file: impl Into<String>, line: NonZeroU32) -> SourceSpan {
        SourceSpan {
            file: file.into(),
            start_line: line,
            start_column: NonZeroU32::MIN,
            end_line: line.saturating_add(1),
            end_column: NonZeroU32::MIN,
        }
    }
}

/// Places `error` in the prompt `file`. This is the only code that gives a
/// location its prompt file or turns a known line into a prompt location:
/// the parser's span constructors build spans with no file, which this
/// completes, and the Lua crate's `make_internal_at_error` writes Rust locations.
///
/// An [`ErrorCode::Internal`] error comes back unchanged, so it keeps its
/// Rust location. Any other error that has a location keeps it, so the
/// first placement wins; only an empty file in it becomes `file`, since the
/// parser locates a failure before it knows the file. Otherwise a known
/// `line` becomes [`SourceSpan::line`] in `file`, and with no `line` the
/// error comes back unchanged.
#[must_use]
pub fn place(mut error: Error, file: &str, line: Option<NonZeroU32>) -> Error {
    if error.code == ErrorCode::Internal {
        return error;
    }
    match &mut error.at {
        Some(at) if at.file.is_empty() => file.clone_into(&mut at.file),
        Some(_) => {}
        None => error.at = line.map(|line| SourceSpan::line(file, line)),
    }
    error
}

/// Builds a failure with `code`, `message`, and the code's default prose.
#[must_use]
pub fn make_failure_error(code: ErrorCode, message: impl Into<String>) -> Error {
    Error::new(code, message, code.prose())
}

/// Reports an invalid or repeated ID with the rejected text as its only fact.
#[must_use]
pub fn make_invalid_id_error(message: String, rejected: &str) -> Error {
    with_fact(
        make_failure_error(ErrorCode::InvalidValue, message),
        ErrorFact::Name,
        rejected,
    )
}

/// Gives `error` the fact `key` with `value`.
#[must_use]
pub fn with_fact(mut error: Error, key: ErrorFact, value: impl Into<Value>) -> Error {
    error.facts.insert(key, value.into());
    error
}

/// Formats `at` as `{file}:{line}`: its file and start line, with no
/// column. This is the only code that formats a location as `file:line`.
#[must_use]
pub fn coordinates(at: &SourceSpan) -> String {
    format!("{}:{}", at.file, at.start_line)
}

/// Returns the fixed phrase of a model code: one lowercase phrase written
/// for a model to read. Any other code returns its default prose.
#[must_use]
pub fn phrase(code: ErrorCode) -> &'static str {
    match code {
        ErrorCode::ContextOverflow => "the request is larger than the model's context window",
        ErrorCode::RateLimited => "the model backend is limiting the request rate",
        ErrorCode::QuotaExhausted => "the model backend says the usage quota is spent",
        ErrorCode::Overloaded => "the model backend is overloaded",
        ErrorCode::Refused => "the model backend refused the request on content policy grounds",
        ErrorCode::Timeout => "the model backend did not answer in time",
        ErrorCode::Transport => "the connection to the model backend failed",
        ErrorCode::ServerError => "the model backend reported a fault of its own",
        ErrorCode::Rejected => "the model backend rejected the request",
        ErrorCode::MalformedResponse => {
            "the model backend sent a reply that could not be understood"
        }
        ErrorCode::EmptyReply => "the model replied with no text and no tool calls",
        ErrorCode::Unavailable => "model access is turned off or not configured",
        ErrorCode::InvalidParts => "the completion was built from invalid parts",
        other => other.prose(),
    }
}

/// Builds a `ContextOverflow` failure with the token counts the provider
/// stated: the prompt tokens as the `Count` fact and the window as the
/// `Limit` fact. A count the provider omitted is absent.
#[must_use]
pub fn make_context_overflow_error(
    prompt_tokens: Option<u32>,
    window: Option<u32>,
    message: impl Into<String>,
) -> Error {
    let mut error = Error::from_text(ErrorCode::ContextOverflow, message);
    if let Some(tokens) = prompt_tokens {
        error.facts.insert(ErrorFact::Count, Value::from(tokens));
    }
    if let Some(window) = window {
        error.facts.insert(ErrorFact::Limit, Value::from(window));
    }
    error
}

/// Builds an `InvalidParts` failure naming which part was refused.
#[must_use]
pub fn make_invalid_parts_error(part: impl fmt::Display) -> Error {
    Error::specific(ErrorCode::InvalidParts, part)
}

/// Truncates a backend response body and escapes its control characters so it
/// is safe to show in a diagnostic.
///
/// The function keeps the first `max` characters of `body`. It replaces each
/// control character among them, including newlines and carriage returns, with
/// its escaped form, such as `\n` or `\u{1b}`. Escaping can make the result
/// longer than `max` characters. An empty body returns the fixed marker
/// `(empty body)`.
///
/// The escaping stops a backend body from forging log lines or slipping
/// terminal control sequences into a diagnostic.
///
/// A transport passes the error body of a response with a failure status
/// through this function to form the bounded diagnostic `detail` attached to
/// [`Error::message`]. Every transport therefore truncates and escapes stored
/// backend diagnostics by the same rule.
#[must_use]
pub fn escape_controls(body: &str, max: usize) -> String {
    if body.is_empty() {
        return "(empty body)".to_owned();
    }
    let mut escaped = String::with_capacity(body.len().min(max));
    for ch in body.chars().take(max) {
        if ch.is_control() {
            escaped.extend(ch.escape_default());
        } else {
            escaped.push(ch);
        }
    }
    escaped
}

/// Classifies a failed HTTP response into an [`Error`] under a model
/// [`ErrorCode`], without an accompanying `Retry-After` header signal.
///
/// Equivalent to `classify_http_failure(status, body, body, false)`; see
/// [`classify_http_failure`] for the full classification rules.
#[must_use]
pub fn make_classify_http_failure_error(status: u16, body: &str) -> Error {
    classify_http_failure(status, body, body, false)
}

/// Classifies a failed HTTP response into an [`Error`] under a model
/// [`ErrorCode`].
///
/// `raw_body` is the bounded UTF-8 response body inspected for status-specific
/// classification markers (before diagnostic character truncation). `detail`
/// must already be bounded and passed through [`escape_controls`]; the error's
/// message ends with `detail` after `: `, and the prose never includes either
/// string. `has_retry_after` reports whether the response carried a
/// short-horizon `Retry-After` or `retry-after-ms` header.
///
/// The prose is the code's fixed phrase with ` (status N)` appended. A 401 or
/// 403 is [`ErrorCode::Unavailable`], and its prose uses
/// `the model backend did not accept the credentials` in place of the phrase.
///
/// A 400 or 413 that names a context limit is [`ErrorCode::ContextOverflow`].
/// Otherwise a 400 that names a content policy is [`ErrorCode::Refused`].
///
/// On status 429, classification evaluates three ordered tiers:
/// 1. Hard or long-horizon quota markers (`insufficient_quota`, hard-zero
///    `limit: 0` or `"quotaValue": "0"`, daily/monthly limits, or exhausted
///    credit balance) classify as [`ErrorCode::QuotaExhausted`].
/// 2. A short retry header, a rate-limit marker or a parsed retry hint
///    classifies as [`ErrorCode::RateLimited`] if the longest delay in the
///    body is at most 300 seconds or the body specifies no delay.
/// 3. Remaining bodies mentioning `quota`, `billing`, or `credit` classify as
///    [`ErrorCode::QuotaExhausted`], and any other 429 is
///    [`ErrorCode::RateLimited`].
///
/// A 503 or 529 (or any 5xx mentioning `overloaded`) is
/// [`ErrorCode::Overloaded`]. Other 5xx responses are [`ErrorCode::ServerError`].
/// Remaining failures are [`ErrorCode::Rejected`].
#[must_use]
pub fn classify_http_failure(
    status: u16,
    raw_body: &str,
    detail: &str,
    has_retry_after: bool,
) -> Error {
    let lower = raw_body.to_lowercase();
    let http = |code: ErrorCode| make_http_error(code, phrase(code), status).with_detail(detail);
    if matches!(status, 400 | 413) && names_any(&lower, OVERFLOW_PHRASES) {
        let (prompt_tokens, window) = overflow_counts(&lower);
        let overflow = make_context_overflow_error(
            prompt_tokens,
            window,
            format!("{} (status {status})", phrase(ErrorCode::ContextOverflow)),
        );
        return overflow.with_detail(detail);
    }
    match status {
        429 => http(classify_429(&lower, has_retry_after)),
        503 | 529 => http(ErrorCode::Overloaded),
        500..=599 if lower.contains("overloaded") => http(ErrorCode::Overloaded),
        500..=599 => http(ErrorCode::ServerError),
        401 | 403 => {
            make_http_error(ErrorCode::Unavailable, CREDENTIALS_PHRASE, status).with_detail(detail)
        }
        400 if names_any(&lower, REFUSAL_WORDS) => http(ErrorCode::Refused),
        _ => http(ErrorCode::Rejected),
    }
}

fn classify_429(lower: &str, has_retry_after: bool) -> ErrorCode {
    if names_any(lower, HARD_QUOTA_PHRASES) || has_hard_zero_quota(lower) {
        return ErrorCode::QuotaExhausted;
    }
    let delay = max_body_retry_seconds(lower);
    if delay.is_none_or(|secs| secs <= MAX_TRANSIENT_429_RETRY_SECS)
        && (delay.is_some() || has_retry_after || names_any(lower, TRANSIENT_429_PHRASES))
    {
        return ErrorCode::RateLimited;
    }
    if names_any(lower, QUOTA_WORDS) {
        ErrorCode::QuotaExhausted
    } else {
        ErrorCode::RateLimited
    }
}

fn has_hard_zero_quota(lower: &str) -> bool {
    let zero_limit = lower.match_indices("limit: 0").any(|(idx, matched)| {
        let after = &lower[idx + matched.len()..];
        !matches!(after.chars().next(), Some('.' | '0'..='9'))
    });
    if zero_limit {
        return true;
    }
    lower.match_indices("quotavalue").any(|(idx, matched)| {
        let after = lower[idx + matched.len()..]
            .trim_start_matches('\\')
            .strip_prefix('"')
            .map(str::trim_start)
            .and_then(|s| s.strip_prefix(':'))
            .map(str::trim_start)
            .map(|s| s.trim_start_matches('\\'));
        after.is_some_and(|s| s.starts_with("\"0\""))
    })
}

fn max_body_retry_seconds(lower: &str) -> Option<f64> {
    let mut max_secs = prose_retry_seconds(lower);
    for (idx, matched) in lower.match_indices("retrydelay") {
        let after = lower[idx + matched.len()..]
            .trim_start_matches('\\')
            .strip_prefix('"')
            .map(str::trim_start)
            .and_then(|s| s.strip_prefix(':'))
            .map(str::trim_start)
            .map(|s| s.trim_start_matches('\\'))
            .and_then(|s| s.strip_prefix('"'));
        if let Some(secs) = after.and_then(parse_leading_duration_secs) {
            max_secs = Some(max_secs.map_or(secs, |prev| prev.max(secs)));
        }
    }
    max_secs
}

/// Returns the longest delay after "retry in" or "try again in" in a
/// lowercased message. Units can be adjacent (`1m2s`) or spaced
/// (`1 minute 2 seconds`). The caller applies its own wait limit.
#[must_use]
pub fn prose_retry_seconds(lower: &str) -> Option<f64> {
    let mut max_secs: Option<f64> = None;
    for marker in ["retry in ", "try again in "] {
        for (idx, matched) in lower.match_indices(marker) {
            if let Some(secs) = parse_leading_duration_secs(&lower[idx + matched.len()..]) {
                max_secs = Some(max_secs.map_or(secs, |prev| prev.max(secs)));
            }
        }
    }
    max_secs
}

fn parse_leading_duration_secs(text: &str) -> Option<f64> {
    let mut rest = text.trim_start();
    let mut total = 0.0_f64;
    let mut matched = false;
    while !rest.is_empty() {
        let Some((value, after_num)) = parse_positive_float_prefix(rest) else {
            break;
        };
        let after_space = after_num.strip_prefix(' ').unwrap_or(after_num);
        let (scale, tail) = if let Some(t) =
            strip_unit_word(after_space, &["milliseconds", "millisecond", "ms"])
        {
            (0.001, t)
        } else if let Some(t) =
            strip_unit_word(after_space, &["seconds", "second", "secs", "sec", "s"])
        {
            (1.0, t)
        } else if let Some(t) =
            strip_unit_word(after_space, &["minutes", "minute", "mins", "min", "m"])
        {
            (60.0, t)
        } else if let Some(t) = strip_unit_word(after_space, &["hours", "hour", "hrs", "hr", "h"]) {
            (3_600.0, t)
        } else {
            break;
        };
        total += value * scale;
        matched = true;
        rest = tail.trim_start();
    }
    matched.then_some(total)
}

fn parse_positive_float_prefix(text: &str) -> Option<(f64, &str)> {
    let int_len = text
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(text.len());
    if int_len == 0 {
        return None;
    }
    let after_int = &text[int_len..];
    let total_len = if let Some(after_dot) = after_int.strip_prefix('.') {
        let frac_len = after_dot
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(after_dot.len());
        if frac_len > 0 {
            int_len + 1 + frac_len
        } else {
            int_len
        }
    } else {
        int_len
    };
    let value: f64 = text[..total_len].parse().ok()?;
    (value.is_finite() && value >= 0.0).then_some((value, &text[total_len..]))
}

fn strip_unit_word<'a>(text: &'a str, units: &[&str]) -> Option<&'a str> {
    for &unit in units {
        if let Some(tail) = text.strip_prefix(unit)
            && !tail.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
        {
            return Some(tail);
        }
    }
    None
}

/// Classifies an error envelope that arrives inside a 200 response stream,
/// reading classification signals from `raw_body` and attaching the bounded,
/// control-escaped `detail` to the error's message.
///
/// The envelope carries body text alone, so only the body-text rules apply,
/// in this order. Text that names a context limit is
/// [`ErrorCode::ContextOverflow`]. Text that names quota or billing is
/// [`ErrorCode::QuotaExhausted`]. Text that contains `overloaded` is
/// [`ErrorCode::Overloaded`]. Text that names a content policy term is
/// [`ErrorCode::Refused`]. Any other text is [`ErrorCode::Transport`], because
/// the stream died in flight.
///
/// The prose is the code's fixed phrase alone. `detail` must already be bounded
/// and control-escaped. The error's message ends with it after `: `.
#[must_use]
pub fn classify_stream_error(raw_body: &str, detail: &str) -> Error {
    let lower = raw_body.to_lowercase();
    let error = if names_any(&lower, OVERFLOW_PHRASES) {
        let (prompt_tokens, window) = overflow_counts(&lower);
        make_context_overflow_error(prompt_tokens, window, phrase(ErrorCode::ContextOverflow))
    } else {
        let code = if names_any(&lower, QUOTA_WORDS) {
            ErrorCode::QuotaExhausted
        } else if lower.contains("overloaded") {
            ErrorCode::Overloaded
        } else if names_any(&lower, REFUSAL_WORDS) {
            ErrorCode::Refused
        } else {
            ErrorCode::Transport
        };
        Error::phrased(code)
    };
    error.with_detail(detail)
}

/// Classifies an error envelope that arrives inside a 200 response stream.
///
/// Delegates to [`classify_stream_error`] with `body` as both the
/// classification text and the diagnostic detail. `body` must already be
/// bounded and control-escaped.
#[must_use]
pub fn make_classify_stream_error(body: &str) -> Error {
    classify_stream_error(body, body)
}

/// Builds an HTTP failure: `phrase` with the status appended.
fn make_http_error(code: ErrorCode, phrase: &str, status: u16) -> Error {
    Error::from_text(code, format!("{phrase} (status {status})"))
}

fn names_any(lower: &str, words: &[&str]) -> bool {
    words.iter().any(|word| lower.contains(word))
}

/// The prompt and window token counts a context-limit message states, each
/// `None` when the text does not give it. `lower` is the lowercased body.
///
/// Two forms are read: "maximum context length is N tokens ... M tokens"
/// (window N, prompt M), and "N tokens > M maximum" (prompt N, window M).
fn overflow_counts(lower: &str) -> (Option<u32>, Option<u32>) {
    if let Some(counts) = counts_from_maximum(lower) {
        return counts;
    }
    counts_from_greater_than(lower).unwrap_or((None, None))
}

fn counts_from_maximum(lower: &str) -> Option<(Option<u32>, Option<u32>)> {
    const LEAD: &str = "maximum context length is ";
    let start = lower.find(LEAD)? + LEAD.len();
    let (window, rest) = leading_number(&lower[start..])?;
    Some((first_count_before_tokens(rest), window))
}

fn counts_from_greater_than(lower: &str) -> Option<(Option<u32>, Option<u32>)> {
    const MID: &str = " tokens > ";
    let at = lower.find(MID)?;
    let before = &lower[..at];
    let prompt = &before[before.trim_end_matches(|c: char| c.is_ascii_digit()).len()..];
    if prompt.is_empty() {
        return None;
    }
    let (window, rest) = leading_number(&lower[at + MID.len()..])?;
    rest.starts_with(" maximum")
        .then(|| (prompt.parse().ok(), window))
}

/// Splits a leading run of ASCII digits off `text`. The number is `None`
/// when the run does not fit a `u32`; the whole function is `None` when
/// `text` starts with no digit.
fn leading_number(text: &str) -> Option<(Option<u32>, &str)> {
    let end = text
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(text.len());
    if end == 0 {
        return None;
    }
    Some((text[..end].parse().ok(), &text[end..]))
}

/// The first number in `text` that is directly followed by " tokens".
fn first_count_before_tokens(text: &str) -> Option<u32> {
    let mut rest = text;
    while let Some(start) = rest.find(|c: char| c.is_ascii_digit()) {
        let (number, after) = leading_number(&rest[start..])?;
        if after.starts_with(" tokens") {
            return number;
        }
        rest = after;
    }
    None
}

/// A key for one detail of a failure in [`Error::facts`].
///
/// The code that reports the failure pairs each key with a JSON value. For
/// example, on a context overflow, `error.facts.get(&ErrorFact::Count)` gives
/// the prompt token count if the server reported it. `ErrorFact::Limit`
/// identifies the window size. Use the keys to read those values without
/// parsing the message.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum ErrorFact {
    /// A file or store path, or a glob pattern, as a string.
    Path,
    /// The name the failure is about, such as a tool alias, a Pack id, or
    /// rejected input, as a string. See [`Error::is_unsupported_effort`] for
    /// how model selection names an unavailable level.
    Name,
    /// A task id, as a dotted string.
    Task,
    /// Task ids, as an array of dotted strings.
    Tasks,
    /// An edit's anchor text, as a string.
    Anchor,
    /// A count, such as anchor matches or prompt tokens, as an integer.
    Count,
    /// The limit that was hit, such as a context window or a depth cap, as an
    /// integer.
    Limit,
    /// The tag of the rule that was broken, as a string.
    Rule,
    /// The byte length of the valid UTF-8 prefix, as an integer.
    ValidUpTo,
    /// The tag of a sub-reason within the code, as a string.
    Reason,
    /// The model backend's finish reason, as a string.
    FinishReason,
    /// The HTTP status code returned by a backend, as an integer.
    HttpStatus,
    /// The section or prompt region the failure is in, as a string.
    Section,
    /// The chain the failure happened in, as a dotted string.
    Chain,
    /// The run id a recorder issued, as an integer.
    Run,
}

macro_rules! define_error_codes {
    ($(
        $(#[$meta:meta])*
        $variant:ident = $num:literal => $tag:literal, $prose:literal;
    )+) => {
        /// The stable kind of failure recorded in [`Error::code`].
        ///
        /// Match the code instead of parsing diagnostic text. For example,
        /// `RateLimited` may call for a wait, while `QuotaExhausted` means the
        /// quota must be restored first. Each code has a unique text tag and a
        /// number that is never reused. The hundreds digit identifies the
        /// family: parsing, Lua, tasks, models, tools, storage, runs, or
        /// callers, in that order from 1 to 8.
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
        #[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
        #[repr(u16)]
        pub enum ErrorCode {
            $(
                $(#[$meta])*
                #[serde(rename = $tag)]
                $variant = $num,
            )+
        }

        impl ErrorCode {
            /// Returns the code's number.
            #[must_use]
            pub const fn number(self) -> u16 {
                self as u16
            }

            /// Returns the code's stable tag: its name in snake_case, such as
            /// `not_found` or `rate_limited`. No two codes share a tag. Store and
            /// model codes are named after the store and model failure kinds.
            #[must_use]
            pub const fn tag(self) -> &'static str {
                match self {
                    $( ErrorCode::$variant => $tag, )+
                }
            }

            /// Parses a tag from [`ErrorCode::tag`] back into its code, so the two
            /// round-trip. Returns `None` for any other string.
            #[must_use]
            pub fn from_tag(tag: &str) -> Option<ErrorCode> {
                Some(match tag {
                    $( $tag => ErrorCode::$variant, )+
                    _ => return None,
                })
            }

            /// Returns the default text the model reads for this code: what went
            /// wrong and, when the model can act on it, what to do instead. It never
            /// names a file, a line, or an internal cause. A site with specifics
            /// writes its own. The text for a failure in the prompt itself speaks to
            /// a model fixing the prompt, and its site puts what failed in front,
            /// after the location only for a parse failure.
            #[must_use]
            pub const fn prose(self) -> &'static str {
                match self {
                    $( ErrorCode::$variant => $prose, )+
                }
            }
        }
    };
}

define_error_codes! {
    /// The frontmatter is missing, unclosed, not valid YAML, or breaks its
    /// schema.
    FrontmatterInvalid = 101 => "frontmatter_invalid",
        "The frontmatter is invalid. Fix the YAML in the `---` header or trailing ```yaml fence \
         so it matches the frontmatter schema.";
    /// The document structure is invalid, such as a heading that skips a
    /// level or a duplicate sibling section.
    StructureInvalid = 102 => "structure_invalid",
        "The prompt's headings are invalid. Give every section a non-empty name that is \
         unique among its siblings, and put every heading exactly one level below its \
         parent, with no heading above the level of the first one.";
    /// A `lua` fence is unclosed or breaks the strict fence rule.
    FenceInvalid = 103 => "fence_invalid",
        "A Lua code fence is malformed. Open it with exactly ```lua and close it with \
         exactly ```.";
    /// The prompt declares a `runvil:` major this build does not support.
    UnsupportedVersion = 105 => "unsupported_version",
        "The prompt declares a `runvil:` version this build does not support. Declare a \
         version it supports.";
    /// A value is missing, or failed to parse or validate, such as an id, a
    /// tag, a temperature, or a setting.
    InvalidValue = 106 => "invalid_value",
        "A value was missing or not valid. Check it against what the operation expects and \
         try again with a valid one.";

    /// Lua failed at runtime, or a call from Lua was refused.
    LuaRuntime = 201 => "lua_runtime",
        "The Lua code failed at runtime. Fix the code at this location.";
    /// A Lua region did not compile.
    LuaCompile = 202 => "lua_compile",
        "The Lua code does not compile. Fix the syntax at this location.";
    /// A Lua quota ran out, such as the `log()` event or byte budget.
    LuaQuota = 203 => "lua_quota",
        "The section logged more than its budget allows. Log less.";
    /// A `call`, `execute`, `tasks.spawn`, or `tasks.fanout` arm passed the
    /// call-depth cap.
    CallDepthExceeded = 204 => "call_depth_exceeded",
        "Calls nest deeper than the cap allows. Nest `call`, `execute`, `tasks.spawn`, and \
         `tasks.fanout` less deeply.";
    /// A `{{ }}` prose substitution failed.
    Substitution = 205 => "substitution",
        "A placeholder in the section's prose could not be filled. Fix the placeholder, or \
         set the value it reads before the prose is read.";

    /// A chain ended with tasks still live.
    TasksLive = 301 => "tasks_live",
        "The chain ended with tasks still running. Wait on or cancel every task the chain \
         spawns before it ends.";
    /// A task operation named a task the caller does not own.
    TaskNotOwned = 302 => "task_not_owned",
        "The task is not one this chain owns. Wait on, inspect, or cancel only the tasks \
         this chain spawned.";
    /// A wait named a task whose result was already delivered.
    TaskConsumed = 303 => "task_consumed",
        "The task's result was already delivered. Wait on each task only once.";
    /// A wait delivered a task its owner canceled.
    TaskCanceled = 304 => "task_canceled",
        "The task was canceled before it finished, so it has no result. Handle the \
         cancellation where the task is waited on.";

    /// The request exceeds the model's context window.
    ContextOverflow = 401 => "context_overflow",
        "The request is larger than the model's context window. Send less text and try again.";
    /// The model backend is limiting the request rate.
    RateLimited = 402 => "rate_limited",
        "The model backend is limiting the request rate. Wait, then try again.";
    /// The billing or usage quota is spent.
    QuotaExhausted = 403 => "quota_exhausted",
        "The model backend's usage quota is spent, so retrying will not work until it is \
         restored.";
    /// The model backend is temporarily at capacity.
    Overloaded = 404 => "overloaded",
        "The model backend is overloaded. Wait, then try again.";
    /// The provider declined the content on policy grounds.
    Refused = 405 => "refused",
        "The model backend refused the request on content policy grounds. Retrying the same \
         request will not work; change it instead.";
    /// The wait for a reply or the next chunk timed out.
    Timeout = 406 => "timeout",
        "The model backend did not answer in time. Try again.";
    /// The connection to the model backend failed or the stream broke.
    Transport = 407 => "transport",
        "The connection to the model backend failed. Try again.";
    /// The model backend reported a fault of its own.
    ServerError = 408 => "server_error",
        "The model backend reported a fault of its own. Try again.";
    /// The model backend refused the request for any other reason.
    Rejected = 409 => "rejected",
        "The model backend rejected the request. Retrying the same request will not work; \
         change it instead.";
    /// The reply was malformed or over the size limit.
    MalformedResponse = 410 => "malformed_response",
        "The model backend sent a reply that could not be understood. Try again.";
    /// The model's reply had no text and no tool calls.
    EmptyReply = 411 => "empty_reply",
        "The reply had no text and no tool calls. Reply with text or call a tool.";
    /// Model access is turned off or not configured.
    Unavailable = 412 => "unavailable",
        "Model access is turned off or not configured, so model calls will not work.";
    /// A tool call or completion was built from invalid parts.
    InvalidParts = 413 => "invalid_parts",
        "The tool call or completion was built from invalid parts, so it was not sent.";
    /// The context window overflowed and the compactor did not compact.
    ContextExhausted = 414 => "context_exhausted",
        "The conversation no longer fits the model's context window and could not be \
         shortened. Finish with what you have.";
    /// A model round found no current model.
    ModelRequired = 415 => "model_required",
        "The round has no model. Configure a model for the run (such as a default \
         binding), or pass a configured model handle.";

    /// The tool rejected the arguments it was given.
    ToolInvalidArguments = 501 => "tool_invalid_arguments",
        "The tool rejected its arguments. Check the tool's parameters and call it again with \
         valid arguments.";
    /// The tool's backend refused or failed the request.
    ToolBackend = 502 => "tool_backend",
        "The tool's backend failed or refused the request. Try again, or use a different tool.";
    /// The tool call failed at the transport layer.
    ToolTransport = 503 => "tool_transport",
        "The tool could not reach its backend. Try again.";
    /// The tool failed for any other reason.
    ToolOther = 504 => "tool_other",
        "The tool failed.";
    /// The model called a tool outside the section's offered sets.
    OutOfScopeTool = 505 => "out_of_scope_tool",
        "That tool is not offered here. Call only the tools you were offered.";
    /// A script `tools.call` named no tool in the run.
    UnboundTool = 506 => "unbound_tool",
        "No tool in this run has that id. Call a tool id from the run's catalog.";
    /// A script `tools.call` named a tool only a model may call.
    ModelOnlyTool = 507 => "model_only_tool",
        "Only a model may call that tool, so a script call to it will never work. Offer it \
         with `tools.offer` and let the model call it.";
    /// The tool-call loop reached its cap without a final reply.
    ToolLoopExhausted = 508 => "tool_loop_exhausted",
        "The tool-call limit was reached before a final reply. Stop calling tools and reply \
         with what you have.";
    /// A tool's model-facing schema did not build.
    ToolSchemaInvalid = 509 => "tool_schema_invalid",
        "A tool's model-facing schema did not build. Fix the tool's name or its parameter \
         schema.";
    /// A section's tool sets broke a rule of the merge that builds them.
    ToolSetsInvalid = 510 => "tool_sets_invalid",
        "The section's tool sets break a rule of the merge that builds them. Fix the offers, \
         or the render that answered them.";

    /// The path does not exist.
    NotFound = 601 => "not_found",
        "That path does not exist. Check the path, or list its directory to find the right \
         one.";
    /// The path already exists where creation required absence.
    AlreadyExists = 602 => "already_exists",
        "That path already exists. Use a different path, or remove the existing one first.";
    /// A directory operation named a non-directory.
    NotADirectory = 603 => "not_a_directory",
        "That path is not a directory. Use a directory path for this operation.";
    /// A file operation named a directory.
    IsADirectory = 604 => "is_a_directory",
        "That path is a directory. Use a file path for this operation.";
    /// A non-recursive removal named a directory that has entries.
    DirectoryNotEmpty = 605 => "directory_not_empty",
        "That directory is not empty. Remove it recursively, or empty it first.";
    /// Bytes that are not UTF-8 appeared where text was required.
    NotUtf8 = 606 => "not_utf8",
        "That file is not UTF-8 text, so it cannot be read as text.";
    /// The path or glob pattern is malformed or escapes the namespace root.
    InvalidPath = 607 => "invalid_path",
        "That path is not valid. Use a clean path with forward slashes, no empty \
         segments, and no `.` or `..` segments.";
    /// A line range was rejected.
    InvalidRange = 608 => "invalid_range",
        "That line range is not valid. Use 1-based start and end lines with start <= end, \
         and supply a start line when giving an end line.";
    /// An edit's anchor text was empty, absent, or found more than once.
    Anchor = 609 => "anchor",
        "The text to replace was empty, missing, or found more than once. Use text that \
         appears exactly once in the file.";
    /// The policy denied the operation.
    PermissionDenied = 610 => "permission_denied",
        "The policy does not allow that operation, so it will never work here.";
    /// The policy asked for an approval this layer never grants.
    ApprovalRequired = 611 => "approval_required",
        "That operation needs an approval that cannot be given here, so it will never work.";
    /// The run or tool call that owned the access has ended.
    ScopeEnded = 612 => "scope_ended",
        "The access for that operation has ended, so it will never work again.";
    /// The mount or backend that serves the path is read-only.
    ReadOnly = 613 => "read_only",
        "That path is read-only, so writing to it will never work. Write to a different path.";
    /// The path resolves outside its backend's root.
    OutsideRoot = 614 => "outside_root",
        "That path leads outside the allowed directory, so it will never work.";
    /// The operation would remove or replace the mounted root.
    RootProtected = 615 => "root_protected",
        "The root directory cannot be removed or replaced.";
    /// A two-path operation named paths that different mounts serve.
    CrossMount = 617 => "cross_mount",
        "Those paths are on different mounts, so this will never work. Use paths on the same \
         mount.";
    /// An operating-system I/O call failed.
    Io = 618 => "io",
        "The file operation failed. Try again.";
    /// The backend does not implement the operation.
    Unsupported = 619 => "unsupported",
        "That operation is not supported for this path.";
    /// The operation conflicts with another access's claim on the path.
    Conflict = 620 => "conflict",
        "Another operation is using that path at the same time. Try again after it finishes.";
    /// The backend failed for any other reason.
    Backend = 621 => "backend",
        "The file operation failed.";
    /// Two live executions claimed the same store path.
    Determinism = 622 => "determinism",
        "Two concurrent operations used the same store path, so the run stopped.";

    /// The environment falls short of what the prompt needs.
    RequirementsUnmet = 701 => "requirements_unmet",
        "The environment does not provide what the prompt needs. Supply the missing Packs or \
         models, or change what the prompt declares.";
    /// The run was canceled, or the call it waited on was dropped.
    Canceled = 702 => "canceled",
        "The operation was canceled.";
    /// An internal invariant broke; nothing the prompt can fix.
    Internal = 703 => "internal",
        "An internal error occurred. Retrying will not help.";
    /// No chain can move and the main chain is not
    /// waiting on its inbox: the run deadlocked. Wire
    /// name `stalled`; names the tasks waiting on their
    /// inboxes. A run code, beside `Internal`.
    Stalled = 704 => "stalled",
        "No chain can move, so the run stopped. Send each task that waits on its inbox the \
         message it waits for, or stop waiting on that task.";
    /// The arguments a prompt was given, by the run's caller or by the
    /// `execute` that runs it, are not a JSON object or do not match the
    /// prompt's `args:` declaration.
    ArgsInvalid = 705 => "args_invalid",
        "The arguments do not match what the prompt declares. Send one JSON object that \
         matches its declared arguments.";

    /// A task exhausted its event and effect sequence.
    StampLimitExceeded = 706 => "stamp_limit_exceeded",
        "A task reached its event and effect limit, so the run stopped.";

    /// The run recorder failed to store a write.
    RecorderFailed = 801 => "recorder_failed",
        "The run could not be recorded, so it stopped.";
    /// A Plugin entry point did not open or load.
    PluginLoadFailed = 802 => "plugin_load_failed",
        "A plugin could not be loaded, so its tools are not available.";
}
