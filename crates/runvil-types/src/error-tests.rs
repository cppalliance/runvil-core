//! Tests for `ErrorCode` numbering, `SourceSpan` ranges, the cause chain
//! `with_cause` appends, the text of `Error::canceled` and the errors
//! `is_canceled` holds for, the location `located_message` ends with,
//! how `place` locates an error and `coordinates` formats its location,
//! and the HTTP and stream failure classifiers.

use std::collections::BTreeSet;
use std::fmt;
use std::num::NonZeroU32;

use serde_json::Value;

use super::ErrorCode::{
    ContextOverflow, Overloaded, QuotaExhausted, RateLimited, Refused, Rejected, ServerError,
    Transport, Unavailable,
};
use super::{
    Error, ErrorCode, ErrorFact, SourceSpan, classify_http_failure, classify_stream_error,
    coordinates, escape_controls, make_classify_http_failure_error, make_classify_stream_error,
    make_context_overflow_error, make_failure_error, make_invalid_parts_error, phrase, place,
    with_fact,
};

/// A cause with an optional cause of its own.
#[derive(Debug)]
struct Layer(&'static str, Option<Box<Layer>>);

impl fmt::Display for Layer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for Layer {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.1
            .as_deref()
            .map(|layer| layer as &(dyn std::error::Error + 'static))
    }
}

#[test]
fn with_cause_appends_the_chain_to_the_message_and_keeps_the_prose() {
    let cause = Layer("disk gone", Some(Box::new(Layer("sector 9", None))));
    let error = Error::new(ErrorCode::Io, "read failed", "Try again.").with_cause(&cause);
    assert_eq!(error.message, "read failed: disk gone: sector 9");
    assert_eq!(error.prose, "Try again.");
}

#[test]
fn with_cause_skips_text_the_message_already_holds() {
    let cause = Layer("disk gone", Some(Box::new(Layer("", None))));
    let error =
        Error::new(ErrorCode::Io, "read failed: disk gone", "Try again.").with_cause(&cause);
    assert_eq!(error.message, "read failed: disk gone");
}

#[test]
fn with_cause_adds_only_what_follows_text_the_message_ends_with() {
    let inner = Error::new(ErrorCode::ToolTransport, "request failed", "request failed")
        .with_cause(&Layer("refused", None));
    let error = Error::new(
        ErrorCode::ToolTransport,
        "search: request failed",
        "Try again.",
    )
    .with_cause(&inner);
    assert_eq!(error.message, "search: request failed: refused");

    let unrelated = Error::new(ErrorCode::Io, "read failed", "Try again.")
        .with_cause(&Layer("disk gone: sector 9", None));
    assert_eq!(unrelated.message, "read failed: disk gone: sector 9");

    // A cause that starts with the separator has no text before it for the
    // message to end with, so it is appended whole.
    let leading = Error::new(ErrorCode::Io, "read failed", "Try again.")
        .with_cause(&Layer(": sector 9", None));
    assert_eq!(leading.message, "read failed: : sector 9");
}

#[test]
fn a_canceled_failure_keeps_its_message_and_the_default_prose() {
    let error = Error::canceled();
    assert_eq!(error.code, ErrorCode::Canceled);
    assert_eq!(
        error.message,
        "canceled: the run was canceled or this call was stopped"
    );
    assert_eq!(error.prose, ErrorCode::Canceled.prose());
    assert!(error.at.is_none() && error.facts.is_empty(), "{error:?}");
}

#[test]
fn an_error_is_a_cancel_exactly_when_its_code_is_canceled() {
    assert!(Error::canceled().is_canceled());
    assert!(
        Error::new(ErrorCode::Canceled, "stopped", "Stopped.").is_canceled(),
        "the code decides, not the text"
    );
    for code in ALL.into_iter().filter(|&code| code != ErrorCode::Canceled) {
        assert!(
            !make_failure_error(code, "canceled: the run was canceled").is_canceled(),
            "{code:?} is a failure"
        );
    }
}

/// Every code, in declaration order.
const ALL: [ErrorCode; 68] = [
    ErrorCode::FrontmatterInvalid,
    ErrorCode::StructureInvalid,
    ErrorCode::FenceInvalid,
    ErrorCode::UnsupportedVersion,
    ErrorCode::InvalidValue,
    ErrorCode::LuaRuntime,
    ErrorCode::LuaCompile,
    ErrorCode::LuaQuota,
    ErrorCode::CallDepthExceeded,
    ErrorCode::Substitution,
    ErrorCode::TasksLive,
    ErrorCode::TaskNotOwned,
    ErrorCode::TaskConsumed,
    ErrorCode::TaskCanceled,
    ErrorCode::ContextOverflow,
    ErrorCode::RateLimited,
    ErrorCode::QuotaExhausted,
    ErrorCode::Overloaded,
    ErrorCode::Refused,
    ErrorCode::Timeout,
    ErrorCode::Transport,
    ErrorCode::ServerError,
    ErrorCode::Rejected,
    ErrorCode::MalformedResponse,
    ErrorCode::EmptyReply,
    ErrorCode::Unavailable,
    ErrorCode::InvalidParts,
    ErrorCode::ContextExhausted,
    ErrorCode::ModelRequired,
    ErrorCode::ToolInvalidArguments,
    ErrorCode::ToolBackend,
    ErrorCode::ToolTransport,
    ErrorCode::ToolOther,
    ErrorCode::OutOfScopeTool,
    ErrorCode::UnboundTool,
    ErrorCode::ModelOnlyTool,
    ErrorCode::ToolLoopExhausted,
    ErrorCode::ToolSchemaInvalid,
    ErrorCode::ToolSetsInvalid,
    ErrorCode::NotFound,
    ErrorCode::AlreadyExists,
    ErrorCode::NotADirectory,
    ErrorCode::IsADirectory,
    ErrorCode::DirectoryNotEmpty,
    ErrorCode::NotUtf8,
    ErrorCode::InvalidPath,
    ErrorCode::InvalidRange,
    ErrorCode::Anchor,
    ErrorCode::PermissionDenied,
    ErrorCode::ApprovalRequired,
    ErrorCode::ScopeEnded,
    ErrorCode::ReadOnly,
    ErrorCode::OutsideRoot,
    ErrorCode::RootProtected,
    ErrorCode::CrossMount,
    ErrorCode::Io,
    ErrorCode::Unsupported,
    ErrorCode::Conflict,
    ErrorCode::Backend,
    ErrorCode::Determinism,
    ErrorCode::RequirementsUnmet,
    ErrorCode::Canceled,
    ErrorCode::Internal,
    ErrorCode::Stalled,
    ErrorCode::ArgsInvalid,
    ErrorCode::StampLimitExceeded,
    ErrorCode::RecorderFailed,
    ErrorCode::PluginLoadFailed,
];

/// The family hundred of each code. The match is exhaustive, so a new code
/// fails to build here until it is placed in a family; add it to `ALL` too.
fn family(code: ErrorCode) -> u16 {
    match code {
        ErrorCode::FrontmatterInvalid
        | ErrorCode::StructureInvalid
        | ErrorCode::FenceInvalid
        | ErrorCode::UnsupportedVersion
        | ErrorCode::InvalidValue => 1,
        ErrorCode::LuaRuntime
        | ErrorCode::LuaCompile
        | ErrorCode::LuaQuota
        | ErrorCode::CallDepthExceeded
        | ErrorCode::Substitution => 2,
        ErrorCode::TasksLive
        | ErrorCode::TaskNotOwned
        | ErrorCode::TaskConsumed
        | ErrorCode::TaskCanceled => 3,
        ErrorCode::ContextOverflow
        | ErrorCode::RateLimited
        | ErrorCode::QuotaExhausted
        | ErrorCode::Overloaded
        | ErrorCode::Refused
        | ErrorCode::Timeout
        | ErrorCode::Transport
        | ErrorCode::ServerError
        | ErrorCode::Rejected
        | ErrorCode::MalformedResponse
        | ErrorCode::EmptyReply
        | ErrorCode::Unavailable
        | ErrorCode::InvalidParts
        | ErrorCode::ContextExhausted
        | ErrorCode::ModelRequired => 4,
        ErrorCode::ToolInvalidArguments
        | ErrorCode::ToolBackend
        | ErrorCode::ToolTransport
        | ErrorCode::ToolOther
        | ErrorCode::OutOfScopeTool
        | ErrorCode::UnboundTool
        | ErrorCode::ModelOnlyTool
        | ErrorCode::ToolLoopExhausted
        | ErrorCode::ToolSchemaInvalid
        | ErrorCode::ToolSetsInvalid => 5,
        ErrorCode::NotFound
        | ErrorCode::AlreadyExists
        | ErrorCode::NotADirectory
        | ErrorCode::IsADirectory
        | ErrorCode::DirectoryNotEmpty
        | ErrorCode::NotUtf8
        | ErrorCode::InvalidPath
        | ErrorCode::InvalidRange
        | ErrorCode::Anchor
        | ErrorCode::PermissionDenied
        | ErrorCode::ApprovalRequired
        | ErrorCode::ScopeEnded
        | ErrorCode::ReadOnly
        | ErrorCode::OutsideRoot
        | ErrorCode::RootProtected
        | ErrorCode::CrossMount
        | ErrorCode::Io
        | ErrorCode::Unsupported
        | ErrorCode::Conflict
        | ErrorCode::Backend
        | ErrorCode::Determinism => 6,
        ErrorCode::RequirementsUnmet
        | ErrorCode::Canceled
        | ErrorCode::Internal
        | ErrorCode::Stalled
        | ErrorCode::ArgsInvalid
        | ErrorCode::StampLimitExceeded => 7,
        ErrorCode::RecorderFailed | ErrorCode::PluginLoadFailed => 8,
    }
}

fn nonzero(n: u32) -> NonZeroU32 {
    NonZeroU32::new(n).expect("tests pass non-zero numbers")
}

#[test]
fn every_code_is_listed_once() {
    let numbers: BTreeSet<u16> = ALL.into_iter().map(ErrorCode::number).collect();
    assert_eq!(numbers.len(), ALL.len());
}

#[test]
fn every_code_number_falls_in_its_family_hundred() {
    for code in ALL {
        assert_eq!(code.number() / 100, family(code), "{code:?}");
    }
}

#[test]
fn every_code_has_its_own_snake_case_tag() {
    let tags: BTreeSet<&str> = ALL.into_iter().map(ErrorCode::tag).collect();
    assert_eq!(tags.len(), ALL.len(), "no two codes share a tag");
    for tag in tags {
        assert!(
            tag.bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_'),
            "{tag}"
        );
    }
}

#[test]
fn every_tag_parses_back_to_its_code_and_no_other_text_parses() {
    for code in ALL {
        assert_eq!(ErrorCode::from_tag(code.tag()), Some(code), "{code:?}");
    }
    for tag in ["", "Not_Found", "not_found ", "tool", "store"] {
        assert_eq!(ErrorCode::from_tag(tag), None, "{tag:?}");
    }
}

#[test]
fn store_and_model_codes_are_tagged_with_their_failure_kinds() {
    for (code, tag) in [
        (ErrorCode::NotFound, "not_found"),
        (ErrorCode::AlreadyExists, "already_exists"),
        (ErrorCode::NotADirectory, "not_a_directory"),
        (ErrorCode::IsADirectory, "is_a_directory"),
        (ErrorCode::DirectoryNotEmpty, "directory_not_empty"),
        (ErrorCode::NotUtf8, "not_utf8"),
        (ErrorCode::InvalidPath, "invalid_path"),
        (ErrorCode::InvalidRange, "invalid_range"),
        (ErrorCode::Anchor, "anchor"),
        (ErrorCode::PermissionDenied, "permission_denied"),
        (ErrorCode::ApprovalRequired, "approval_required"),
        (ErrorCode::ScopeEnded, "scope_ended"),
        (ErrorCode::ReadOnly, "read_only"),
        (ErrorCode::OutsideRoot, "outside_root"),
        (ErrorCode::RootProtected, "root_protected"),
        (ErrorCode::CrossMount, "cross_mount"),
        (ErrorCode::Io, "io"),
        (ErrorCode::Unsupported, "unsupported"),
        (ErrorCode::Conflict, "conflict"),
        (ErrorCode::Backend, "backend"),
        (ErrorCode::ContextOverflow, "context_overflow"),
        (ErrorCode::RateLimited, "rate_limited"),
        (ErrorCode::QuotaExhausted, "quota_exhausted"),
        (ErrorCode::Overloaded, "overloaded"),
        (ErrorCode::Refused, "refused"),
        (ErrorCode::Timeout, "timeout"),
        (ErrorCode::Transport, "transport"),
        (ErrorCode::ServerError, "server_error"),
        (ErrorCode::Rejected, "rejected"),
        (ErrorCode::MalformedResponse, "malformed_response"),
        (ErrorCode::EmptyReply, "empty_reply"),
        (ErrorCode::Unavailable, "unavailable"),
        (ErrorCode::InvalidParts, "invalid_parts"),
    ] {
        assert_eq!(code.tag(), tag);
    }
}

#[test]
fn every_code_has_default_prose_in_whole_sentences() {
    for code in ALL {
        let prose = code.prose();
        assert!(!prose.is_empty(), "{code:?}");
        assert!(prose.ends_with('.'), "{code:?}: {prose}");
    }
}

#[test]
fn a_location_cannot_end_before_it_starts() {
    let at = |sl, sc, el, ec| {
        SourceSpan::new("a.md", nonzero(sl), nonzero(sc), nonzero(el), nonzero(ec))
    };
    assert!(at(2, 5, 2, 4).is_none());
    assert!(at(2, 5, 1, 9).is_none());
    assert!(at(2, 5, 2, 5).is_some());
    assert!(at(1, 9, 2, 1).is_some());
}

#[test]
fn a_line_location_covers_the_whole_line() {
    let line = SourceSpan::line("a.md", nonzero(7));
    assert_eq!(
        (line.start_line, line.start_column),
        (nonzero(7), nonzero(1))
    );
    assert_eq!((line.end_line, line.end_column), (nonzero(8), nonzero(1)));
    let last = SourceSpan::line("a.md", NonZeroU32::MAX);
    assert_eq!(
        (last.end_line, last.end_column),
        (NonZeroU32::MAX, nonzero(1))
    );
}

/// A runtime failure with no location.
fn runtime() -> Error {
    Error::new(ErrorCode::LuaRuntime, "boom", "Fix the code.")
}

/// The range in `file` from line 2, column 5, up to line 4, column 7.
fn span(file: &str) -> SourceSpan {
    SourceSpan::new(file, nonzero(2), nonzero(5), nonzero(4), nonzero(7))
        .expect("the range ends after it starts")
}

#[test]
fn place_keeps_an_existing_location() {
    let mut error = runtime();
    error.at = Some(span("a.md"));
    assert_eq!(place(error.clone(), "b.md", Some(nonzero(9))), error);
}

#[test]
fn place_fills_an_empty_file_and_keeps_the_lines_and_columns() {
    let mut error = runtime();
    error.at = Some(span(""));
    let placed = place(error, "a.md", Some(nonzero(9)));
    assert_eq!(placed.at, Some(span("a.md")));
}

#[test]
fn place_sets_a_line_location_when_there_is_none() {
    let placed = place(runtime(), "a.md", Some(nonzero(7)));
    assert_eq!(placed.at, Some(SourceSpan::line("a.md", nonzero(7))));
}

#[test]
fn place_with_no_line_and_no_location_changes_nothing() {
    assert_eq!(place(runtime(), "a.md", None), runtime());
}

#[test]
fn place_leaves_an_internal_error_unchanged() {
    let code = ErrorCode::Internal;
    let unlocated = Error::new(code, "internal invariant violated: x", code.prose());
    let mut in_rust = unlocated.clone();
    in_rust.at = Some(SourceSpan::line("src/a.rs", nonzero(12)));
    let mut unfiled = unlocated.clone();
    unfiled.at = Some(span(""));
    for error in [unlocated, in_rust, unfiled] {
        assert_eq!(place(error.clone(), "a.md", Some(nonzero(7))), error);
    }
}

#[test]
fn coordinates_formats_the_file_and_start_line() {
    assert_eq!(coordinates(&span("a.md")), "a.md:2");
    assert_eq!(
        coordinates(&SourceSpan::line("src/a.rs", nonzero(12))),
        "src/a.rs:12"
    );
}

#[test]
fn a_parse_failures_located_message_ends_with_the_prompt_name_and_the_start_position() {
    let mut error = make_failure_error(ErrorCode::StructureInvalid, "duplicate section");
    assert_eq!(error.located_message(), "duplicate section");
    error.facts.insert(ErrorFact::Name, "greeter".into());
    assert_eq!(
        error.located_message(),
        "duplicate section (prompt greeter)"
    );
    error.at = SourceSpan::new(
        "agents/greeter.md",
        nonzero(3),
        nonzero(7),
        nonzero(4),
        nonzero(1),
    );
    assert_eq!(
        error.located_message(),
        "duplicate section (prompt greeter, agents/greeter.md, line 3, column 7)",
        "the location names the file and start line and column, not the end"
    );
    error.facts.clear();
    assert_eq!(
        error.located_message(),
        "duplicate section (agents/greeter.md, line 3, column 7)"
    );
}

#[test]
fn an_internal_failures_located_message_ends_with_its_rust_file_and_line() {
    let mut error = make_failure_error(ErrorCode::Internal, "internal invariant violated: x");
    assert_eq!(
        error.located_message(),
        "internal invariant violated: x",
        "an internal failure with no location ends with its own text"
    );
    error.at = Some(SourceSpan::line("src/a.rs", nonzero(12)));
    assert_eq!(
        error.located_message(),
        "internal invariant violated: x (at src/a.rs:12)"
    );
    error.facts.insert(ErrorFact::Name, "ignored".into());
    assert_eq!(
        error.located_message(),
        "internal invariant violated: x (at src/a.rs:12)",
        "an internal failure names no prompt"
    );
}

#[test]
fn any_other_located_failure_ends_with_its_file_and_line() {
    let mut error = make_failure_error(
        ErrorCode::LuaCompile,
        "lua compilation error at x (line 2): y",
    );
    error.at = Some(SourceSpan::line("agents/a.md", nonzero(2)));
    error.facts.insert(ErrorFact::Name, "p".into());
    assert_eq!(
        error.located_message(),
        "lua compilation error at x (line 2): y (at agents/a.md:2)",
        "the suffix adds the file to the line the message names"
    );
    let canceled = Error::canceled();
    assert_eq!(
        canceled.located_message(),
        canceled.message,
        "a failure with no location ends with its own text"
    );
}

#[test]
fn a_run_time_invalid_value_takes_the_located_form_not_the_parse_form() {
    let mut error = make_failure_error(ErrorCode::InvalidValue, "unknown model role `bogus`");
    error.facts.insert(ErrorFact::Name, "bogus".into());
    assert_eq!(
        error.located_message(),
        "unknown model role `bogus`",
        "the value its `Name` fact holds is no prompt name"
    );
    error.at = Some(SourceSpan::line("agents/a.md", nonzero(9)));
    assert_eq!(
        error.located_message(),
        "unknown model role `bogus` (at agents/a.md:9)"
    );
}

#[test]
fn with_detail_appends_server_text_to_the_message_and_keeps_the_prose() {
    let error = Error::phrased(ErrorCode::Rejected).with_detail("secret server text");
    assert_eq!(error.prose, phrase(ErrorCode::Rejected));
    assert!(error.message.ends_with(": secret server text"));
    assert!(!error.prose.contains("secret"));
}

#[test]
fn a_setup_error_names_its_reason_and_keeps_two_texts_when_asked() {
    let error = Error::setup("empty_secret", "secret must not be empty")
        .with_prose("The secret is empty. Supply a non-empty secret.");
    assert_eq!(error.code, ErrorCode::InvalidValue);
    assert_eq!(
        error.facts.get(&ErrorFact::Reason),
        Some(&Value::from("empty_secret"))
    );
    assert_eq!(error.message, "secret must not be empty");
    assert_eq!(
        error.prose,
        "The secret is empty. Supply a non-empty secret."
    );
}

#[test]
fn convenience_constructors_set_the_fixed_phrase_and_facts() {
    let disabled = Error::unavailable();
    assert_eq!(disabled.code, ErrorCode::Unavailable);
    assert_eq!(
        disabled.to_string(),
        "model access is turned off or not configured"
    );

    let unreadable = Error::malformed("model list body exceeds the 8-byte limit");
    assert_eq!(unreadable.code, ErrorCode::MalformedResponse);
    assert_eq!(
        unreadable.to_string(),
        "the model backend sent a reply that could not be understood: \
         model list body exceeds the 8-byte limit"
    );
    assert_eq!(unreadable.message, unreadable.prose);

    let bad_req = Error::invalid_request("message 0 has no string `role`");
    assert_eq!(bad_req.code, ErrorCode::InvalidValue);
    assert_eq!(
        bad_req.prose,
        "the request messages could not be sent as chat messages: message 0 has no string `role`"
    );

    let fact_added = with_fact(Error::empty_reply(false), ErrorFact::FinishReason, "stop");
    assert_eq!(
        fact_added.facts.get(&ErrorFact::FinishReason),
        Some(&Value::from("stop"))
    );

    let _ = Error::from_text(ErrorCode::Timeout, phrase(ErrorCode::Timeout));
    let _ = make_context_overflow_error(Some(10), Some(8), "too big");
    let _ = Error::empty_reply(true);
    let _ = make_invalid_parts_error("tool call id was blank");
}

#[test]
fn escape_controls_neutralizes_control_bytes_and_bounds_length() {
    let escaped = escape_controls("line1\nline2\r\u{7}end", 2000);
    assert!(!escaped.contains('\n'), "raw newline must be escaped");
    assert!(
        !escaped.contains('\r'),
        "raw carriage return must be escaped"
    );
    assert!(
        escaped.contains("\\n"),
        "escaped newline expected, got {escaped}"
    );
    assert_eq!(escape_controls("", 2000), "(empty body)");
    assert_eq!(escape_controls("abcdef", 3), "abc");
}

type OverflowCounts = (Option<u32>, Option<u32>);

const TEST_OVERFLOW_PHRASES: &[&str] = &[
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

const HTTP_KIND_CASES: &[(&str, u16, &str, ErrorCode)] = &[
    (
        "400 upper overflow",
        400,
        "CONTEXT WINDOW exceeded",
        ContextOverflow,
    ),
    (
        "413 title overflow",
        413,
        "Prompt Is Too Long",
        ContextOverflow,
    ),
    (
        "500 not overflow",
        500,
        "maximum context length is 4096 tokens",
        ServerError,
    ),
    ("401 beats overflow", 401, "context length", Unavailable),
    ("422 not overflow", 422, "context length exceeded", Rejected),
    ("429 not overflow", 429, "context length", RateLimited),
    ("429 quota", 429, "your quota has run out", QuotaExhausted),
    (
        "429 billing",
        429,
        "your billing has run out",
        QuotaExhausted,
    ),
    (
        "429 insufficient_quota",
        429,
        "insufficient_quota",
        QuotaExhausted,
    ),
    ("429 credit", 429, "your credit has run out", QuotaExhausted),
    (
        "429 upper QUOTA",
        429,
        "your QUOTA has run out",
        QuotaExhausted,
    ),
    (
        "429 rate prose",
        429,
        "slow down: too many requests",
        RateLimited,
    ),
    ("429 empty body", 429, "(empty body)", RateLimited),
    ("503 overloaded", 503, "service unavailable", Overloaded),
    ("529 overloaded", 529, "busy", Overloaded),
    (
        "500 overloaded json",
        500,
        "{\"type\":\"overloaded_error\"}",
        Overloaded,
    ),
    (
        "502 upper OVERLOADED",
        502,
        "The server is OVERLOADED",
        Overloaded,
    ),
    ("500 server error", 500, "internal failure", ServerError),
    ("501 server error", 501, "internal failure", ServerError),
    ("502 server error", 502, "internal failure", ServerError),
    ("504 server error", 504, "internal failure", ServerError),
    ("599 server error", 599, "internal failure", ServerError),
    (
        "400 content_filter",
        400,
        "blocked by content_filter",
        Refused,
    ),
    (
        "400 content policy",
        400,
        "blocked by content policy",
        Refused,
    ),
    ("400 safety", 400, "blocked by safety rules", Refused),
    ("400 refus", 400, "blocked by refus rules", Refused),
    (
        "400 overflow beats safety",
        400,
        "context length exceeded; safety",
        ContextOverflow,
    ),
    ("422 not refused", 422, "content_filter", Rejected),
    (
        "400 plain rejected",
        400,
        "invalid request: unknown field",
        Rejected,
    ),
    ("404 rejected", 404, "no such model", Rejected),
    ("422 rejected", 422, "unprocessable", Rejected),
    ("418 rejected", 418, "(empty body)", Rejected),
    ("302 rejected", 302, "moved", Rejected),
    ("200 rejected", 200, "ok", Rejected),
];

const OVERFLOW_COUNT_CASES: &[(&str, &str, OverflowCounts)] = &[
    (
        "openai both counts",
        "This model's maximum context length is 4096 tokens. However, your messages \
         resulted in 5120 tokens. Please reduce the length of the messages.",
        (Some(5120), Some(4096)),
    ),
    (
        "gt maximum both",
        "prompt is too long: 205000 tokens > 200000 maximum",
        (Some(205_000), Some(200_000)),
    ),
    ("no counts", "context_length_exceeded", (None, None)),
    (
        "max window > u32",
        "maximum context length is 99999999999 tokens, however you sent 5 tokens",
        (Some(5), None),
    ),
    (
        "gt prompt > u32",
        "prompt is too long: 99999999999 tokens > 200000 maximum",
        (None, Some(200_000)),
    ),
    (
        "gt maximum > u32",
        "prompt is too long: 205000 tokens > 99999999999 maximum",
        (Some(205_000), None),
    ),
    (
        "max without prompt",
        "This model's maximum context length is 4096 tokens.",
        (None, Some(4096)),
    ),
];

const HTTP_PHRASE_CASES: &[(&str, u16, &str, &str)] = &[
    (
        "context overflow",
        400,
        "upstream: context length",
        "the request is larger than the model's context window (status 400)",
    ),
    (
        "rate limited",
        429,
        "upstream: slow down",
        "the model backend is limiting the request rate (status 429)",
    ),
    (
        "quota exhausted",
        429,
        "upstream: quota",
        "the model backend says the usage quota is spent (status 429)",
    ),
    (
        "overloaded",
        503,
        "upstream <busy>",
        "the model backend is overloaded (status 503)",
    ),
    (
        "refused",
        400,
        "upstream: content_filter",
        "the model backend refused the request on content policy grounds (status 400)",
    ),
    (
        "server error",
        500,
        "upstream: boom",
        "the model backend reported a fault of its own (status 500)",
    ),
    (
        "rejected",
        404,
        "upstream: no model",
        "the model backend rejected the request (status 404)",
    ),
    (
        "credentials unavailable",
        401,
        "upstream: no key",
        "the model backend did not accept the credentials (status 401)",
    ),
];

const STREAM_ERROR_CASES: &[(&str, &str, ErrorCode, OverflowCounts)] = &[
    (
        "context limit",
        "This model's maximum context length is 4096 tokens, however you sent 5000 tokens",
        ContextOverflow,
        (Some(5000), Some(4096)),
    ),
    (
        "overloaded_error",
        "overloaded_error: try again",
        Overloaded,
        (None, None),
    ),
    (
        "upper OVERLOADED",
        "Server is OVERLOADED",
        Overloaded,
        (None, None),
    ),
    ("quota", "insufficient_quota", QuotaExhausted, (None, None)),
    (
        "content_filter",
        "blocked by content_filter",
        Refused,
        (None, None),
    ),
    (
        "upper SAFETY",
        "blocked by SAFETY rules",
        Refused,
        (None, None),
    ),
    (
        "fallback transport",
        "upstream\\ndied",
        Transport,
        (None, None),
    ),
];

fn code_of(status: u16, body: &str) -> ErrorCode {
    make_classify_http_failure_error(status, body).code
}

/// The `(prompt_tokens, window)` counts an overflow names as its
/// `Count` and `Limit` facts.
fn overflow(error: &Error) -> OverflowCounts {
    let u32_fact = |fact: ErrorFact| {
        error
            .facts
            .get(&fact)
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok())
    };
    (u32_fact(ErrorFact::Count), u32_fact(ErrorFact::Limit))
}

#[test]
fn every_overflow_phrase_classifies_a_400_as_context_overflow() {
    assert_eq!(
        TEST_OVERFLOW_PHRASES.len(),
        12,
        "the plan lists twelve phrases"
    );
    for &phrase_text in TEST_OVERFLOW_PHRASES {
        let body = format!("{{\"error\":\"the request hit a limit: {phrase_text} reached\"}}");
        assert_eq!(
            code_of(400, &body),
            ContextOverflow,
            "400 with {phrase_text:?}"
        );
        assert_eq!(
            code_of(413, &body),
            ContextOverflow,
            "413 with {phrase_text:?}"
        );
    }
}

#[test]
fn http_status_and_body_classify_to_expected_error_code() {
    for &(label, status, body, expected) in HTTP_KIND_CASES {
        assert_eq!(code_of(status, body), expected, "{label}");
    }
}

#[test]
fn overflow_token_counts_are_parsed_from_known_forms() {
    for &(label, body, expected) in OVERFLOW_COUNT_CASES {
        let error = make_classify_http_failure_error(400, body);
        assert_eq!(error.code, ContextOverflow, "{label}");
        assert_eq!(overflow(&error), expected, "{label}");
    }
}

#[test]
fn a_401_or_403_is_unavailable_with_the_credentials_phrase() {
    for status in [401, 403] {
        let error = make_classify_http_failure_error(status, "bad key");
        assert_eq!(error.code, Unavailable, "status {status}");
        assert_eq!(
            error.prose,
            format!("the model backend did not accept the credentials (status {status})"),
            "status {status}"
        );
        assert_eq!(error.provider_rejection_status(), None);
    }
}

#[test]
fn provider_rejection_status_requires_exact_code_reason_and_numeric_status() {
    use serde_json::json;

    for status in [401_u16, 403_u16] {
        let mut error = Error::new(Unavailable, "custom wording", "rewritten prose");
        error
            .facts
            .insert(ErrorFact::Reason, json!("provider_rejected_key"));
        error.facts.insert(ErrorFact::HttpStatus, json!(status));
        assert_eq!(error.provider_rejection_status(), Some(status));
    }

    let mut wrong_code = Error::new(ErrorCode::Rejected, "m", "p");
    wrong_code
        .facts
        .insert(ErrorFact::Reason, json!("provider_rejected_key"));
    wrong_code.facts.insert(ErrorFact::HttpStatus, json!(403));
    assert_eq!(wrong_code.provider_rejection_status(), None);

    let mut wrong_reason = Error::new(Unavailable, "m", "p");
    wrong_reason
        .facts
        .insert(ErrorFact::Reason, json!("provider_auth"));
    wrong_reason.facts.insert(ErrorFact::HttpStatus, json!(401));
    assert_eq!(wrong_reason.provider_rejection_status(), None);

    for bad in [
        json!("403"),
        json!(403.0),
        json!(404),
        json!(500),
        json!(null),
    ] {
        let mut error = Error::new(Unavailable, "m", "p");
        error
            .facts
            .insert(ErrorFact::Reason, json!("provider_rejected_key"));
        error.facts.insert(ErrorFact::HttpStatus, bad.clone());
        assert_eq!(error.provider_rejection_status(), None, "bad={bad}");
    }

    let missing_creds = Error::setup("provider_auth", "missing key");
    assert_eq!(missing_creds.provider_rejection_status(), None);
}

#[test]
fn each_http_code_carries_its_fixed_phrase_and_the_status_suffix() {
    for &(label, status, body, expected_prose) in HTTP_PHRASE_CASES {
        let error = make_classify_http_failure_error(status, body);
        assert_eq!(error.prose, expected_prose, "{label}");
        assert_eq!(
            error.message,
            format!("{expected_prose}: {body}"),
            "{label}"
        );
        assert!(
            !error.prose.contains(body),
            "{label}: provider text must stay out of the prose"
        );
        if !matches!(status, 401 | 403) {
            assert!(
                error.prose.starts_with(phrase(error.code)),
                "{label}: prose starts with code phrase"
            );
        }
    }
}

#[test]
fn the_classifier_keeps_only_the_body_it_was_given() {
    let body = "x".repeat(2000);
    let error = make_classify_http_failure_error(400, &body);
    assert_eq!(error.message, format!("{}: {body}", error.prose));
}

#[test]
fn in_stream_error_envelopes_apply_body_rules_without_a_status() {
    for &(label, body, expected_code, expected_counts) in STREAM_ERROR_CASES {
        let error = make_classify_stream_error(body);
        assert_eq!(error.code, expected_code, "{label}: {error:?}");
        assert_eq!(overflow(&error), expected_counts, "{label}");
        assert_eq!(error.prose, phrase(expected_code), "{label}");
        assert!(
            !error.prose.contains("status"),
            "{label}: an in-stream envelope carries no status"
        );
        assert_eq!(error.message, format!("{}: {body}", error.prose), "{label}");
    }
}

#[test]
fn classify_stream_error_reads_raw_body_and_attaches_separate_detail() {
    let raw = format!(
        "{} maximum context length is 8192 tokens, however you requested 9000 tokens",
        "x".repeat(2500)
    );
    let detail = "truncated preview";
    let error = classify_stream_error(&raw, detail);
    assert_eq!(error.code, ContextOverflow);
    assert_eq!(overflow(&error), (Some(9000), Some(8192)));
    assert_eq!(error.message, format!("{}: {detail}", error.prose));
}

#[test]
fn quota_prose_requires_a_valid_hint_within_five_minutes() {
    for (hint, expected) in [
        ("Retry in 2 seconds.", RateLimited),
        ("Try again in 5 minutes.", RateLimited),
        ("Please retry in 5 minutes 1 second.", QuotaExhausted),
        ("Try again in 2 secondsx.", QuotaExhausted),
    ] {
        let body = format!("Quota reached. {hint}");
        assert_eq!(
            classify_http_failure(429, &body, "", false).code,
            expected,
            "{hint}"
        );
    }
}

#[test]
fn three_tier_429_distinguishes_hard_quota_from_transient_tpm_and_fallback_quota() {
    // Tier 1: hard or long-horizon quota stays QuotaExhausted even with retry hints or Retry-After.
    let gemini_free_tier = concat!(
        r#"{"error":{"code":429,"message":"You exceeded your current quota, please check your plan "#,
        r#"and billing details.\n* Quota exceeded for metric: "#,
        r#"generativelanguage.googleapis.com/generate_content_free_tier_requests, limit: 0\n"#,
        r#"Please retry in 41.2s.","details":[{"@type":"type.googleapis.com/google.rpc.RetryInfo","#,
        r#""retryDelay":"41s"}]}}"#,
    );
    let gemini_daily = concat!(
        r#"{"error":{"code":429,"message":"Quota exceeded. Please retry in 12s.","#,
        r#""details":[{"quotaId":"GenerateRequestsPerDayPerProjectPerModel-FreeTier"}]}}"#,
    );
    for (label, body) in [
        ("gemini free tier limit: 0", gemini_free_tier),
        ("gemini per-day quotaId", gemini_daily),
        (
            "quotaValue zero compact",
            r#"{"quotaValue":"0","retryDelay":"5s"}"#,
        ),
        (
            "quotaValue zero spaced",
            r#"{"quotaValue": "0", "retryDelay": "5s"}"#,
        ),
        (
            "openai insufficient_quota with try again",
            r#"{"error":{"code":"insufficient_quota","message":"Please try again in 5s"}}"#,
        ),
        ("daily quota phrase", "Daily quota exceeded, retry in 10s"),
        ("per_month phrase", "rate_limit_error: per_month cap hit"),
        ("monthly quota phrase", "monthly quota reached"),
        (
            "credit balance",
            "Your credit balance is too low; please retry in 5s",
        ),
        ("out of credit", "account is out of credit"),
        ("billing hard limit", "billing hard limit reached"),
    ] {
        assert_eq!(
            classify_http_failure(429, body, body, false).code,
            QuotaExhausted,
            "{label} without header"
        );
        assert_eq!(
            classify_http_failure(429, body, body, true).code,
            QuotaExhausted,
            "{label} even with Retry-After header"
        );
    }

    // Tier 2: transient per-minute / per-second / short retry hints classify as RateLimited
    // even when the provider calls the bucket "quota" or mentions "billing details".
    let gemini_paid_tpm = concat!(
        r#"{"error":{"code":429,"message":"You exceeded your current quota, please check your plan "#,
        r#"and billing details.\n* Quota exceeded for metric: "#,
        r#"generativelanguage.googleapis.com/generate_content_paid_tier_2_input_token_count, "#,
        r#"limit: 2000000, model: gemini-2.5-pro\nPlease retry in 32.28149281s.","#,
        r#""status":"RESOURCE_EXHAUSTED","details":[{"@type":"type.googleapis.com/google.rpc.QuotaFailure","#,
        r#""violations":[{"quotaId":"GenerateContentPaidTier2InputTokenCountPerModelPerMinute"}]},"#,
        r#"{"@type":"type.googleapis.com/google.rpc.RetryInfo","retryDelay":"32s"}]}}"#,
    );
    for (label, body, has_retry_after) in [
        ("gemini paid tier 2 TPM", gemini_paid_tpm, false),
        (
            "fractional limit 0.5 is not hard zero",
            "quota limit: 0.5 requests per second, please retry in 2s",
            false,
        ),
        (
            "openai TPM rate_limit_exceeded",
            r#"{"error":{"code":"rate_limit_exceeded","message":"Rate limit reached for tokens per min. Please try again in 650ms."}}"#,
            false,
        ),
        (
            "anthropic rate_limit_error",
            r#"{"type":"error","error":{"type":"rate_limit_error","message":"This request would exceed your organization's quota of 400,000 input tokens per minute."}}"#,
            false,
        ),
        ("per100seconds", "Quota exceeded per100seconds", false),
        (
            "quota word with Retry-After header",
            "You exceeded your current quota",
            true,
        ),
    ] {
        assert_eq!(
            classify_http_failure(429, body, body, has_retry_after).code,
            RateLimited,
            "{label}"
        );
    }

    // Body retry delay > 300s disqualifies Tier 2 and falls through to Tier 3 QuotaExhausted.
    for (label, body) in [
        (
            "retry in 3600s",
            "You exceeded your current quota. Please retry in 3600s.",
        ),
        (
            "retryDelay 600s",
            r#"{"error":{"message":"Quota exceeded","details":[{"retryDelay":"600s"}]}}"#,
        ),
        (
            "try again in 10m",
            "Quota exceeded, please try again in 10m.",
        ),
    ] {
        assert_eq!(
            classify_http_failure(429, body, body, false).code,
            QuotaExhausted,
            "{label}"
        );
    }

    // Raw body markers past a shorter truncated detail still govern classification,
    // while `error.message` attaches only `detail`.
    let filler = "x".repeat(2600);
    let long_raw = format!(
        "You exceeded your current quota, please check your plan and billing details ({filler}). \
         Please retry in 15s."
    );
    let truncated_detail = escape_controls(&long_raw, 2000);
    let classified = classify_http_failure(429, &long_raw, &truncated_detail, false);
    assert_eq!(classified.code, RateLimited);
    assert_eq!(
        classified.message,
        format!("{}: {truncated_detail}", classified.prose)
    );
}

const MODEL_CODES: &[(ErrorCode, &str, &str)] = &[
    (
        ErrorCode::ContextOverflow,
        "context_overflow",
        "the request is larger than the model's context window",
    ),
    (
        ErrorCode::RateLimited,
        "rate_limited",
        "the model backend is limiting the request rate",
    ),
    (
        ErrorCode::QuotaExhausted,
        "quota_exhausted",
        "the model backend says the usage quota is spent",
    ),
    (
        ErrorCode::Overloaded,
        "overloaded",
        "the model backend is overloaded",
    ),
    (
        ErrorCode::Refused,
        "refused",
        "the model backend refused the request on content policy grounds",
    ),
    (
        ErrorCode::Timeout,
        "timeout",
        "the model backend did not answer in time",
    ),
    (
        ErrorCode::Transport,
        "transport",
        "the connection to the model backend failed",
    ),
    (
        ErrorCode::ServerError,
        "server_error",
        "the model backend reported a fault of its own",
    ),
    (
        ErrorCode::Rejected,
        "rejected",
        "the model backend rejected the request",
    ),
    (
        ErrorCode::MalformedResponse,
        "malformed_response",
        "the model backend sent a reply that could not be understood",
    ),
    (
        ErrorCode::EmptyReply,
        "empty_reply",
        "the model replied with no text and no tool calls",
    ),
    (
        ErrorCode::Unavailable,
        "unavailable",
        "model access is turned off or not configured",
    ),
    (
        ErrorCode::InvalidParts,
        "invalid_parts",
        "the completion was built from invalid parts",
    ),
];

#[test]
fn each_model_code_has_its_tag_fixed_phrase_and_phrased_failure() {
    for &(code, tag, text) in MODEL_CODES {
        assert_eq!(code.tag(), tag, "tag of {code:?}");
        assert_eq!(phrase(code), text, "phrase of {code:?}");
        let error = Error::phrased(code);
        assert_eq!(error.code, code);
        assert_eq!(error.message, text);
        assert_eq!(error.prose, text);
        assert_eq!(error.to_string(), text);
        assert_eq!(error.at, None);
        assert!(error.facts.is_empty());
    }
    for code in [
        ErrorCode::NotFound,
        ErrorCode::ContextExhausted,
        ErrorCode::LuaRuntime,
    ] {
        assert_eq!(phrase(code), code.prose(), "phrase of {code:?}");
    }
}

#[test]
fn completion_error_builders_set_phrases_specifics_causes_and_facts() {
    for (tokens, limit) in [
        (Some(10), Some(8)),
        (Some(10), None),
        (None, Some(8)),
        (None, None),
    ] {
        let err = make_context_overflow_error(tokens, limit, "too big");
        assert_eq!(err.code, ErrorCode::ContextOverflow);
        assert_eq!(
            (err.message.as_str(), err.prose.as_str()),
            ("too big", "too big")
        );
        assert_eq!(
            err.facts.get(&ErrorFact::Count),
            tokens.map(Value::from).as_ref()
        );
        assert_eq!(
            err.facts.get(&ErrorFact::Limit),
            limit.map(Value::from).as_ref()
        );
    }

    for (code, cause_text) in [
        (ErrorCode::Timeout, "deadline"),
        (ErrorCode::Transport, "connection refused"),
    ] {
        let base = phrase(code);
        let err = Error::from_text(code, base).with_cause(&std::io::Error::other(cause_text));
        assert_eq!(err.code, code);
        assert_eq!(err.message, format!("{base}: {cause_text}"));
        assert_eq!(err.prose, base);
    }

    let invalid = make_invalid_parts_error("tool call id was blank");
    assert_eq!(invalid.code, ErrorCode::InvalidParts);
    assert_eq!(
        invalid.prose,
        "the completion was built from invalid parts: tool call id was blank"
    );

    let plain = Error::empty_reply(false);
    assert_eq!(plain.code, ErrorCode::EmptyReply);
    assert_eq!(plain.to_string(), phrase(ErrorCode::EmptyReply));
    assert_eq!(plain.prose, phrase(ErrorCode::EmptyReply));
    assert!(plain.facts.is_empty());

    let reasoned = Error::empty_reply(true);
    let expected = format!(
        "{}: reasoning content was present but ignored",
        phrase(ErrorCode::EmptyReply)
    );
    assert_eq!(reasoned.code, ErrorCode::EmptyReply);
    assert_eq!(
        (reasoned.message.as_str(), reasoned.prose.as_str()),
        (expected.as_str(), expected.as_str())
    );
    assert!(reasoned.facts.is_empty());

    let exhausted = Error::empty_reply_for(true, Some("length"));
    let expected_exhausted = format!(
        "{}: hit max_tokens during reasoning; raise max_tokens or lower the reasoning effort or budget",
        phrase(ErrorCode::EmptyReply)
    );
    assert_eq!(exhausted.code, ErrorCode::EmptyReply);
    assert_eq!(
        (exhausted.message.as_str(), exhausted.prose.as_str()),
        (expected_exhausted.as_str(), expected_exhausted.as_str())
    );
    assert_eq!(
        exhausted.facts.get(&ErrorFact::FinishReason),
        Some(&Value::from("length"))
    );

    let plain_length = Error::empty_reply_for(false, Some("length"));
    assert_eq!(plain_length.message, phrase(ErrorCode::EmptyReply));
    assert_eq!(
        plain_length.facts.get(&ErrorFact::FinishReason),
        Some(&Value::from("length"))
    );
}

#[test]
fn error_round_trips_through_json_and_validates_spans_and_unknown_fields() {
    use serde_json::json;

    let line = NonZeroU32::new(4).expect("4 is non-zero");
    let col = NonZeroU32::new(2).expect("2 is non-zero");
    let mut err = Error::new(
        ErrorCode::RateLimited,
        "rate limited: upstream detail",
        phrase(ErrorCode::RateLimited),
    );
    err.at = SourceSpan::new("prompt.md", line, col, line, NonZeroU32::new(9).expect("9"));
    err.facts
        .insert(ErrorFact::Reason, Value::from("provider_429"));
    err.facts.insert(ErrorFact::HttpStatus, Value::from(429));

    let wire = serde_json::to_value(&err).expect("error serializes");
    assert_eq!(wire["code"], "rate_limited");
    assert_eq!(wire["facts"]["http_status"], 429);
    let restored: Error = serde_json::from_value(wire).expect("error deserializes");
    assert_eq!(restored, err);

    let minimal = Error::unavailable();
    let minimal_wire = serde_json::to_value(&minimal).expect("minimal error serializes");
    assert!(minimal_wire.get("at").is_none());
    assert!(minimal_wire.get("facts").is_none());
    assert_eq!(
        serde_json::from_value::<Error>(minimal_wire).expect("minimal error deserializes"),
        minimal
    );

    let inverted_span = json!({
        "file": "a.md",
        "start_line": 5,
        "start_column": 1,
        "end_line": 4,
        "end_column": 1
    });
    assert!(serde_json::from_value::<SourceSpan>(inverted_span).is_err());

    let extra_field = json!({
        "code": "unavailable",
        "message": "m",
        "prose": "p",
        "extra": true
    });
    assert!(serde_json::from_value::<Error>(extra_field).is_err());
}

#[cfg(feature = "schema")]
#[test]
fn error_and_vocabulary_json_schemas_generate() {
    let err_schema = serde_json::to_value(schemars::schema_for!(Error)).expect("error schema");
    assert_eq!(err_schema["title"], "Error");
    assert_eq!(err_schema["additionalProperties"], false);
    let span_schema = serde_json::to_value(schemars::schema_for!(SourceSpan)).expect("span schema");
    assert_eq!(span_schema["title"], "SourceSpan");
    assert_eq!(span_schema["additionalProperties"], false);
    let model_id_schema =
        serde_json::to_value(schemars::schema_for!(crate::ModelId)).expect("model id schema");
    assert_eq!(model_id_schema["title"], "ModelId");
    assert_eq!(model_id_schema["additionalProperties"], false);
    let effort_schema =
        serde_json::to_value(schemars::schema_for!(crate::ThinkingEffort)).expect("effort schema");
    assert_eq!(effort_schema["type"], "string");
    let temp_schema = serde_json::to_value(schemars::schema_for!(crate::SamplingTemperature))
        .expect("temperature schema");
    assert_eq!(temp_schema["type"], "number");
    let model_schema = serde_json::to_value(schemars::schema_for!(crate::ModelDescriptor))
        .expect("descriptor schema");
    assert_eq!(model_schema["title"], "ModelDescriptor");
    let sel_schema = serde_json::to_value(schemars::schema_for!(crate::ModelSelection))
        .expect("selection schema");
    assert_eq!(sel_schema["title"], "ModelSelection");
}
