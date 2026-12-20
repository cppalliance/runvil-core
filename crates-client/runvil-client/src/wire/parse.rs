//! Parse OpenAI-shaped chat-completions JSON into a turn outcome and call
//! metadata.
//!
//! The wire canonicalization and the empty-response invariant live here so the
//! rest of the crate can stay protocol-agnostic. A normalized turn must yield
//! either non-empty tool calls or non-empty text; anything else is an
//! `EmptyReply` failure, holding the choice's `finish_reason` under
//! [`ErrorFact::FinishReason`] so the caller can classify the empty turn.
//! Reasoning fields are a side channel only and are never promoted into the
//! answer.
//!
//! Each parsed call is built with [`ToolCall::from_parts`], so the neutral
//! checks (blank id, blank name, non-object arguments) run on every decoded
//! call, and [`parse_openai_tool_calls`] checks that no two calls in the batch
//! share an id. Either refusal of decoded parts is reported as a
//! `MalformedResponse`.
//!
//! Beside the strict turn parse, [`response_metadata`] leniently parses the
//! body's call metadata - the serving `model`, `usage`, llama.cpp `timings`,
//! and vLLM `metrics`. Metadata never fails a reply: a malformed section
//! degrades to `None` with a bounded, control-escaped diagnostic naming it.

use std::collections::HashSet;

use runvil_types::{
    CompletionResult, Error, ErrorCode, ErrorFact, LlamaTimings, ToolCall, Usage, VllmMetrics,
    phrase,
};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

/// Maximum Unicode scalar count kept for one metadata diagnostic line.
const MAX_DIAGNOSTIC_CHARS: usize = 2000;

/// A parsed assistant turn: outcome plus payload-free metadata.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct NormalizedTurn {
    /// The text or tool-call product the caller consumes.
    pub(super) outcome: CompletionResult,
    /// The choice's `finish_reason`, when the backend supplied one.
    pub(super) finish_reason: Option<String>,
    /// Reasoning text from the wire, never used as the answer.
    pub(super) reasoning_content: Option<String>,
}

/// Converts a validating constructor's `InvalidParts` refusal of decoded wire
/// parts into the `MalformedResponse` a bad reply earns, keeping its specific.
pub(super) fn decoded_parts(error: Error) -> Error {
    let code = ErrorCode::InvalidParts;
    if error.code != code {
        return error;
    }
    let prose = error.prose.as_str();
    let specific = prose
        .strip_prefix(phrase(code))
        .and_then(|rest| rest.strip_prefix(": "))
        .unwrap_or(prose);
    Error::malformed(specific)
}

/// Bounds and control-escapes one metadata diagnostic line without
/// allocating proportional to an oversized backend payload.
pub(super) fn bound_diagnostic(text: &str) -> String {
    let mut out = String::with_capacity(text.len().min(MAX_DIAGNOSTIC_CHARS));
    let mut count = 0_usize;
    for ch in text.chars() {
        if ch.is_control() {
            let escaped_len = ch.escape_default().count();
            if count + escaped_len > MAX_DIAGNOSTIC_CHARS {
                break;
            }
            for esc in ch.escape_default() {
                out.push(esc);
            }
            count += escaped_len;
        } else {
            if count + 1 > MAX_DIAGNOSTIC_CHARS {
                break;
            }
            out.push(ch);
            count += 1;
        }
    }
    out
}

/// Parses one top-level JSON-object metadata section leniently.
///
/// Absent or JSON-null is `None` silently - a frontier body has no `timings`
/// and that is not a defect. A present section that is not a JSON object or
/// fails to deserialize degrades to `None` with a bounded, control-escaped
/// diagnostic naming the section and the parse failure.
pub(super) fn parse_section<T: DeserializeOwned>(
    body: &Value,
    key: &str,
    diagnostics: &mut Vec<String>,
) -> Option<T> {
    let value = match body.get(key) {
        None | Some(Value::Null) => return None,
        Some(value) => value,
    };
    let parsed = if value.is_object() {
        T::deserialize(value)
    } else {
        Err(serde::de::Error::custom("expected a JSON object"))
    };
    match parsed {
        Ok(section) => Some(section),
        Err(error) => {
            diagnostics.push(bound_diagnostic(&format!(
                "malformed `{key}` in completion response ignored: {error}"
            )));
            None
        }
    }
}

/// Turns a chat-completions response body into a [`NormalizedTurn`].
///
/// # Errors
/// Returns a `MalformedResponse` failure when the body has no usable choice
/// shape, and an `EmptyReply` failure when the choice has neither non-empty
/// tool calls nor non-empty text.
pub(super) fn normalize(body: &Value) -> Result<NormalizedTurn, Error> {
    let choices = match body.get("choices") {
        None => return Err(Error::malformed("no choices in response")),
        Some(Value::Array(choices)) => choices,
        Some(_) => {
            return Err(Error::malformed("`choices` was present but not an array"));
        }
    };
    let choice = choices
        .first()
        .ok_or_else(|| Error::malformed("response had zero choices"))?;
    if !choice.is_object() {
        return Err(Error::malformed("`choices[0]` was not an object"));
    }
    let finish_reason = match choice.get("finish_reason") {
        None | Some(Value::Null) => None,
        Some(Value::String(reason)) => Some(reason.clone()),
        Some(_) => {
            return Err(Error::malformed(
                "`finish_reason` was present but not a string",
            ));
        }
    };
    if let Some(reason @ ("malformed_function_call" | "unexpected_tool_call")) =
        finish_reason.as_deref()
    {
        return Err(Error::malformed(format!(
            "model turn aborted with finish_reason {reason:?}"
        )));
    }
    let message = choice
        .get("message")
        .ok_or_else(|| Error::malformed("choice had no message"))?;
    if !message.is_object() {
        return Err(Error::malformed("`message` was present but not an object"));
    }
    let reasoning_content = extract_reasoning(message)?;

    // `tool_calls`, when present, must be an array; a present non-array is a
    // malformed shape, not an absence.
    let tool_calls = match message.get("tool_calls") {
        None | Some(Value::Null) => None,
        Some(Value::Array(calls)) => Some(calls),
        Some(_) => {
            return Err(Error::malformed(
                "`tool_calls` was present but not an array",
            ));
        }
    };
    if let Some(raw_calls) = tool_calls.filter(|calls| !calls.is_empty()) {
        let calls = parse_openai_tool_calls(raw_calls)?;
        return Ok(NormalizedTurn {
            outcome: CompletionResult::ToolCalls(calls),
            finish_reason,
            reasoning_content,
        });
    }

    // `content`, when present, must be a string or JSON null; a present
    // value of any other type is a malformed shape.
    let content = match message.get("content") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => Some(text.as_str()),
        Some(_) => {
            return Err(Error::malformed("`content` was present but not a string"));
        }
    };
    // Whitespace-only content is not a product; classify with `trim`, but
    // preserve the original nonblank payload verbatim.
    if let Some(text) = content.filter(|text| !text.trim().is_empty()) {
        return Ok(NormalizedTurn {
            outcome: CompletionResult::Text(text.to_owned()),
            finish_reason,
            reasoning_content,
        });
    }

    let mut error = Error::empty_reply(reasoning_content.is_some());
    if let Some(reason) = finish_reason {
        error
            .facts
            .insert(ErrorFact::FinishReason, Value::from(reason));
    }
    Err(error)
}

/// Parses the OpenAI `message.tool_calls` array into [`ToolCall`]s.
///
/// Each call must be an object with `"type": "function"`, a string `id`,
/// and an object `function` containing a string `name` and an `arguments`
/// field that is present, a JSON-encoded string, and valid JSON. Missing or
/// null arguments are rejected rather than coerced. [`ToolCall::from_parts`]
/// then refuses a blank id, a blank name, and arguments that do not decode
/// to an object.
fn parse_openai_tool_calls(raw_calls: &[Value]) -> Result<Vec<ToolCall>, Error> {
    let mut calls = Vec::with_capacity(raw_calls.len());
    for raw in raw_calls {
        if !raw.is_object() {
            return Err(Error::malformed("tool call was not an object"));
        }
        // `type` must be present and name a function call: the OpenAI protocol
        // invariant requires `"type": "function"`, so a missing, null,
        // non-string, or other value is a malformed shape, not an absence.
        match raw.get("type") {
            Some(Value::String(kind)) if kind == "function" => {}
            _ => {
                return Err(Error::malformed(
                    "tool call `type` must be the string \"function\"",
                ));
            }
        }
        let id = raw
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| Error::malformed("tool call had no string id"))?;
        let function = raw
            .get("function")
            .ok_or_else(|| Error::malformed("tool call had no function"))?;
        if !function.is_object() {
            return Err(Error::malformed("tool call `function` was not an object"));
        }
        let name = function
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| Error::malformed("tool call had no string name"))?;
        // OpenAI encodes `function.arguments` as a JSON string. It must be
        // present, a string, and valid JSON; missing, null, non-string, and
        // invalid-JSON values are all rejected rather than coerced.
        let arguments = match function.get("arguments") {
            Some(Value::String(raw_args)) => {
                serde_json::from_str::<Value>(raw_args).map_err(|error| {
                    Error::malformed("tool call arguments were not valid JSON").with_cause(&error)
                })?
            }
            None | Some(Value::Null) => {
                return Err(Error::malformed("tool call arguments were missing"));
            }
            Some(_) => {
                return Err(Error::malformed(
                    "tool call arguments were not a JSON-encoded string",
                ));
            }
        };
        let thought_signature = match raw.get("thought_signature") {
            None | Some(Value::Null) => raw
                .pointer("/extra_content/google/thought_signature")
                .and_then(Value::as_str)
                .filter(|sig| !sig.is_empty())
                .map(str::to_owned),
            Some(Value::String(sig)) => (!sig.is_empty()).then(|| sig.clone()),
            Some(_) => {
                return Err(Error::malformed(
                    "tool call `thought_signature` was not a string",
                ));
            }
        };
        let mut call = ToolCall::from_parts(id, name, arguments).map_err(decoded_parts)?;
        if let Some(sig) = thought_signature {
            call = call.with_thought_signature(sig);
        }
        calls.push(call);
    }
    let mut seen = HashSet::with_capacity(calls.len());
    for call in &calls {
        if !seen.insert(call.id.as_str()) {
            return Err(Error::malformed("duplicate tool call id within one turn"));
        }
    }
    Ok(calls)
}

/// First nonblank string among the known reasoning field synonyms.
///
/// A reasoning synonym that is present but neither a string nor JSON null is a
/// malformed shape; whitespace-only strings are treated as absent.
///
/// # Errors
/// Returns a `MalformedResponse` failure when a present reasoning field is not
/// a string or null.
fn extract_reasoning(message: &Value) -> Result<Option<String>, Error> {
    for key in ["reasoning_content", "reasoning", "thinking"] {
        match message.get(key) {
            None | Some(Value::Null) => {}
            Some(Value::String(text)) => {
                if !text.trim().is_empty() {
                    return Ok(Some(text.clone()));
                }
            }
            Some(_) => {
                return Err(Error::malformed(format!(
                    "`{key}` reasoning field was present but not a string"
                )));
            }
        }
    }
    Ok(None)
}

/// Call metadata parsed from a chat-completions body: the serving model,
/// token usage, llama.cpp timings, and vLLM metrics.
///
/// Parsing is infallible by design. The turn outcome has its own strict
/// parser ([`normalize`]); metadata must never fail a reply whose turn
/// was usable, so each part degrades to `None` independently.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct ResponseMetadata {
    /// The model that served the call, or empty when the body named none.
    pub(super) model: String,
    /// What the backend reported under `usage`.
    pub(super) usage: Option<Usage>,
    /// What the backend reported under `timings` (llama.cpp).
    pub(super) llama: Option<LlamaTimings>,
    /// What the backend reported under `metrics` (vLLM).
    pub(super) vllm: Option<VllmMetrics>,
    /// One line per section that was present but malformed and so
    /// degraded to `None`, and one for a body naming no string `model`. The
    /// crate reaches no logger, so the caller decides what to do with them.
    pub(super) diagnostics: Vec<String>,
}

/// Parses the serving model, usage, llama.cpp timings, and vLLM metrics from a
/// response body.
///
/// An absent or JSON-null section is `None` with no complaint; a present
/// section that does not parse degrades to `None` with a diagnostic naming
/// the section, so a backend with a broken metadata section still completes the
/// call. Every backend that speaks this protocol names the model in its
/// response, so a missing or non-string `model` records an empty string and a
/// diagnostic without failing the call.
pub(super) fn response_metadata(body: &Value) -> ResponseMetadata {
    let mut diagnostics = Vec::new();
    let model = if let Some(Value::String(model)) = body.get("model") {
        model.clone()
    } else {
        diagnostics.push(
            "completion response named no string `model`; labeled with the requested model"
                .to_owned(),
        );
        String::new()
    };
    let usage = parse_section::<WireUsage>(body, "usage", &mut diagnostics).map(|wire| {
        Usage::new(
            wire.prompt_tokens,
            wire.completion_tokens,
            wire.total_tokens,
        )
        .with_cached_tokens(
            wire.prompt_tokens_details
                .and_then(|details| details.cached_tokens),
        )
        .with_reasoning_tokens(
            wire.completion_tokens_details
                .and_then(|details| details.reasoning_tokens),
        )
    });
    let llama = parse_section::<LlamaTimings>(body, "timings", &mut diagnostics);
    let vllm = parse_section::<VllmMetrics>(body, "metrics", &mut diagnostics);
    ResponseMetadata {
        model,
        usage,
        llama,
        vllm,
        diagnostics,
    }
}

/// The wire shape of the `usage` object: the flat core every backend sends,
/// plus the nested detail objects frontier backends and vLLM add.
#[derive(Deserialize)]
struct WireUsage {
    prompt_tokens: u32,
    completion_tokens: u32,
    total_tokens: u32,
    #[serde(default)]
    prompt_tokens_details: Option<WirePromptTokensDetails>,
    #[serde(default)]
    completion_tokens_details: Option<WireCompletionTokensDetails>,
}

/// The nested `prompt_tokens_details` object holding the cache detail.
#[derive(Deserialize)]
struct WirePromptTokensDetails {
    #[serde(default)]
    cached_tokens: Option<u32>,
}

/// The nested `completion_tokens_details` object holding the reasoning
/// detail.
#[derive(Deserialize)]
struct WireCompletionTokensDetails {
    #[serde(default)]
    reasoning_tokens: Option<u32>,
}

#[cfg(test)]
mod tests {
    //! Tests for the strict turn parse and the lenient call-metadata parse:
    //! tool calls, empty replies, the reasoning side channel, and the metadata
    //! degrade policy.

    use serde_json::json;

    use super::*;

    const EMPTY_REPLY_PHRASE: &str = "the model replied with no text and no tool calls";
    const EMPTY_REPLY_IGNORED_REASONING: &str = "the model replied with no text and no tool calls: \
        reasoning content was present but ignored";

    const MALFORMED_TOOL_CALL_CASES: &[(&str, &str)] = &[
        (
            "invalid-JSON arguments",
            r#"{"id":"call_bad","type":"function","function":{"name":"web_fetch","arguments":"not json"}}"#,
        ),
        (
            "non-string arguments",
            r#"{"id":"call_obj","type":"function","function":{"name":"web_fetch","arguments":{"url":"x"}}}"#,
        ),
        (
            "absent arguments",
            r#"{"id":"call_none","type":"function","function":{"name":"ping"}}"#,
        ),
        (
            "non-object decoded arguments",
            r#"{"id":"call_arr","type":"function","function":{"name":"ping","arguments":"[1,2,3]"}}"#,
        ),
        (
            "blank id",
            r#"{"id":"   ","type":"function","function":{"name":"ping","arguments":"{}"}}"#,
        ),
        (
            "wrong type field",
            r#"{"id":"call_x","type":"not_function","function":{"name":"ping","arguments":"{}"}}"#,
        ),
        (
            "missing type field",
            r#"{"id":"call_x","function":{"name":"ping","arguments":"{}"}}"#,
        ),
        (
            "null type field",
            r#"{"id":"call_x","type":null,"function":{"name":"ping","arguments":"{}"}}"#,
        ),
        (
            "blank function name",
            r#"{"id":"call_x","type":"function","function":{"name":"   ","arguments":"{}"}}"#,
        ),
        (
            "non-object function",
            r#"{"id":"call_x","type":"function","function":"ping"}"#,
        ),
        ("non-object tool-call element", "7"),
        (
            "missing id",
            r#"{"type":"function","function":{"name":"ping","arguments":"{}"}}"#,
        ),
        (
            "non-string thought_signature",
            r#"{"id":"call_x","type":"function","thought_signature":42,"function":{"name":"ping","arguments":"{}"}}"#,
        ),
    ];

    const MALFORMED_ENVELOPE_CASES: &[(&str, &str)] = &[
        ("choices not an array", r#"{"choices":{}}"#),
        ("zero choices", r#"{"choices":[]}"#),
        ("message not an object", r#"{"choices":[{"message":7}]}"#),
        (
            "finish_reason not a string",
            r#"{"choices":[{"message":{"content":"hi"},"finish_reason":3}]}"#,
        ),
        (
            "content wrong type",
            r#"{"choices":[{"message":{"content":[]}}]}"#,
        ),
        (
            "tool_calls wrong type",
            r#"{"choices":[{"message":{"content":null,"tool_calls":{}}}]}"#,
        ),
        (
            "reasoning wrong type",
            r#"{"choices":[{"message":{"content":"hi","reasoning_content":5}}]}"#,
        ),
    ];

    const EMPTY_REPLY_CASES: &[(&str, &str, Option<&str>, &str)] = &[
        (
            "whitespace",
            r#"{"content":"   \n\t "}"#,
            None,
            EMPTY_REPLY_PHRASE,
        ),
        (
            "empty with reasoning",
            r#"{"role":"assistant","content":"","reasoning_content":"only thinking"}"#,
            Some("stop"),
            EMPTY_REPLY_IGNORED_REASONING,
        ),
        (
            "empty string",
            r#"{"role":"assistant","content":""}"#,
            None,
            EMPTY_REPLY_PHRASE,
        ),
        (
            "null content",
            r#"{"role":"assistant","content":null}"#,
            None,
            EMPTY_REPLY_PHRASE,
        ),
        (
            "missing content",
            r#"{"role":"assistant"}"#,
            None,
            EMPTY_REPLY_PHRASE,
        ),
        (
            "empty tool_calls + empty",
            r#"{"role":"assistant","content":"","tool_calls":[]}"#,
            None,
            EMPTY_REPLY_PHRASE,
        ),
        (
            "empty tool_calls + null",
            r#"{"role":"assistant","content":null,"tool_calls":[]}"#,
            None,
            EMPTY_REPLY_PHRASE,
        ),
    ];

    const CODE_FENCE_CASES: &[(&str, &str)] = &[
        (
            "tool_code fence",
            "```tool_code\nsearch(query=\"C++ Alliance founder\")\n```",
        ),
        (
            "fenced json tool_calls",
            "```json\n{\"tool_calls\":[{\"id\":\"1\",\"type\":\"function\",\"function\":{\"name\":\"fetch\",\"arguments\":\"{\\\"url\\\":\\\"https://example.com\\\"}\"}}]}\n```",
        ),
    ];

    /// The backend's finish reason an empty reply names, when it names one.
    fn finish_reason(error: &Error) -> Option<&str> {
        error
            .facts
            .get(&ErrorFact::FinishReason)
            .and_then(Value::as_str)
    }

    /// Wraps one assistant message in the gateway's one-choice envelope.
    fn one_choice(message: impl Into<Value>) -> Value {
        let message = message.into();
        json!({ "choices": [{ "message": message }] })
    }

    /// Wraps one raw tool call in a null-content assistant message.
    fn one_tool_call(call: impl Into<Value>) -> Value {
        let call = call.into();
        one_choice(json!({
            "role": "assistant",
            "content": null,
            "tool_calls": [call]
        }))
    }

    #[test]
    fn answer_and_reasoning_keeps_side_channel() {
        let body = json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "answer",
                    "reasoning_content": "scratch work"
                },
                "finish_reason": "stop"
            }]
        });

        let turn = normalize(&body).unwrap();
        assert_eq!(turn.finish_reason.as_deref(), Some("stop"));
        assert_eq!(turn.reasoning_content.as_deref(), Some("scratch work"));
        match turn.outcome {
            CompletionResult::Text(text) => assert_eq!(text, "answer"),
            other @ CompletionResult::ToolCalls(_) => panic!("expected text, got {other:?}"),
        }
    }

    #[test]
    fn tools_with_empty_content_succeed() {
        let body = json!({
            "choices": [{
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": "",
                    "tool_calls": [{
                        "id": "call_1",
                        "type": "function",
                        "function": {
                            "name": "web_search",
                            "arguments": "{\"query\":\"rust\",\"count\":3}"
                        }
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        });

        let turn = normalize(&body).unwrap();
        assert_eq!(turn.finish_reason.as_deref(), Some("tool_calls"));
        match turn.outcome {
            CompletionResult::ToolCalls(calls) => {
                assert_eq!(calls.len(), 1);
                assert_eq!(calls[0].id, "call_1");
                assert_eq!(calls[0].name, "web_search");
                assert_eq!(
                    serde_json::to_string(&calls[0].arguments).unwrap(),
                    json!({ "query": "rust", "count": 3 }).to_string()
                );
            }
            other @ CompletionResult::Text(_) => panic!("expected tool calls, got {other:?}"),
        }
    }

    #[test]
    fn tools_with_null_content_succeed() {
        let body = one_tool_call(json!({
            "id": "call_2",
            "type": "function",
            "function": { "name": "web_fetch", "arguments": "{\"url\":\"https://example.com\"}" }
        }));

        let turn = normalize(&body).unwrap();
        match turn.outcome {
            CompletionResult::ToolCalls(calls) => {
                assert_eq!(
                    serde_json::to_string(&calls[0].arguments).unwrap(),
                    json!({ "url": "https://example.com" }).to_string()
                );
            }
            other @ CompletionResult::Text(_) => panic!("expected tool calls, got {other:?}"),
        }
    }

    #[test]
    fn malformed_tool_calls_are_rejected_not_coerced() {
        for &(label, raw_call) in MALFORMED_TOOL_CALL_CASES {
            let call: Value = serde_json::from_str(raw_call).expect(label);
            let error = normalize(&one_tool_call(call)).expect_err(label);
            assert_eq!(
                error.code,
                ErrorCode::MalformedResponse,
                "{label}: {error:?}"
            );
        }
    }

    #[test]
    fn duplicate_tool_call_ids_are_malformed() {
        let body = one_choice(json!({
            "role": "assistant",
            "content": null,
            "tool_calls": [
                { "id": "dup_id_99", "type": "function", "function": { "name": "a", "arguments": "{}" } },
                { "id": "dup_id_99", "type": "function", "function": { "name": "b", "arguments": "{}" } }
            ]
        }));
        let error = normalize(&body).expect_err("a duplicate id");
        assert_eq!(error.code, ErrorCode::MalformedResponse);
        assert!(
            error
                .prose
                .ends_with("duplicate tool call id within one turn"),
            "{error:?}"
        );
        assert!(!error.prose.contains("dup_id_99"));
    }

    #[test]
    fn wrong_typed_top_level_fields_are_malformed() {
        for &(label, raw_body) in MALFORMED_ENVELOPE_CASES {
            let body: Value = serde_json::from_str(raw_body).expect(label);
            let error = normalize(&body).expect_err(label);
            assert_eq!(
                error.code,
                ErrorCode::MalformedResponse,
                "{label}: {error:?}"
            );
        }
    }

    #[test]
    fn empty_replies_fail_with_expected_prose_and_finish_reason() {
        for &(label, raw_message, expected_finish, expected_prose) in EMPTY_REPLY_CASES {
            let message: Value = serde_json::from_str(raw_message).expect(label);
            let body = match expected_finish {
                Some(reason) => json!({
                    "choices": [{ "message": message, "finish_reason": reason }]
                }),
                None => one_choice(message),
            };
            let error = normalize(&body).expect_err(label);
            assert_eq!(error.code, ErrorCode::EmptyReply, "{label}: {error:?}");
            assert_eq!(error.to_string(), expected_prose, "{label}");
            assert_eq!(finish_reason(&error), expected_finish, "{label}");
        }
    }

    #[test]
    fn synonym_reasoning_field_is_side_channel() {
        let body = one_choice(json!({
            "role": "assistant",
            "content": "answer",
            "reasoning": "via synonym"
        }));

        let turn = normalize(&body).unwrap();
        assert_eq!(turn.reasoning_content.as_deref(), Some("via synonym"));
        match turn.outcome {
            CompletionResult::Text(text) => assert_eq!(text, "answer"),
            other @ CompletionResult::ToolCalls(_) => panic!("expected text, got {other:?}"),
        }
    }

    #[test]
    fn empty_reasoning_synonym_falls_through() {
        let body = one_choice(json!({
            "role": "assistant",
            "content": "answer",
            "reasoning_content": "",
            "thinking": "from thinking"
        }));

        let turn = normalize(&body).unwrap();
        assert_eq!(turn.reasoning_content.as_deref(), Some("from thinking"));
    }

    #[test]
    fn code_fences_stay_text_in_openai_normalizer() {
        for &(label, content) in CODE_FENCE_CASES {
            let body = json!({
                "choices": [{
                    "message": { "role": "assistant", "content": content },
                    "finish_reason": "stop"
                }]
            });
            let turn = normalize(&body).unwrap_or_else(|error| panic!("{label}: {error:?}"));
            match turn.outcome {
                CompletionResult::Text(text) => assert_eq!(text, content, "{label}"),
                other @ CompletionResult::ToolCalls(_) => {
                    panic!("{label}: OpenAI normalizer must not parse content fences: {other:?}")
                }
            }
        }
    }

    /// Parses the metadata and counts its diagnostics, so the tests can pin
    /// both halves of the degrade policy: malformed sections report, and
    /// well-formed or absent sections stay silent.
    fn with_warn_count(body: &Value) -> (ResponseMetadata, usize) {
        let metadata = response_metadata(body);
        let warnings = metadata.diagnostics.len();
        (metadata, warnings)
    }

    /// One assistant text choice, shared by the metadata fixture bodies.
    fn reply_choice() -> Value {
        json!([{
            "index": 0,
            "message": { "role": "assistant", "content": "hi" },
            "finish_reason": "stop"
        }])
    }

    #[test]
    fn frontier_body_parses_usage_detail_fields() {
        let body = json!({
            "id": "chatcmpl-frontier",
            "object": "chat.completion",
            "model": "gpt-5.2",
            "choices": reply_choice(),
            "usage": {
                "prompt_tokens": 100,
                "completion_tokens": 40,
                "total_tokens": 140,
                "prompt_tokens_details": { "cached_tokens": 64, "audio_tokens": 0 },
                "completion_tokens_details": {
                    "reasoning_tokens": 25,
                    "audio_tokens": 0,
                    "accepted_prediction_tokens": 0,
                    "rejected_prediction_tokens": 0
                }
            }
        });

        let (metadata, warnings) = with_warn_count(&body);
        assert_eq!(warnings, 0, "a well-formed body must not warn");
        assert_eq!(metadata.model, "gpt-5.2");
        assert_eq!(
            metadata.usage,
            Some(
                Usage::new(100, 40, 140)
                    .with_cached_tokens(Some(64))
                    .with_reasoning_tokens(Some(25))
            )
        );
    }

    #[test]
    fn llama_and_vllm_bodies_parse_valid_sections_and_ignore_absent_or_null() {
        let llama_full = response_metadata(&json!({
            "model": "qwen3-30b",
            "choices": reply_choice(),
            "timings": {
                "prompt_n": 7, "prompt_ms": 12.5, "prompt_per_token_ms": 1.75, "prompt_per_second": 560.0,
                "predicted_n": 3, "predicted_ms": 30.5, "predicted_per_token_ms": 10.25, "predicted_per_second": 98.5,
                "draft_n": 4, "draft_n_accepted": 2
            }
        }));
        assert!(llama_full.diagnostics.is_empty());
        assert_eq!(
            llama_full.llama,
            Some(
                LlamaTimings::new(7, 12.5, 560.0, 3, 30.5, 98.5)
                    .with_draft_n(4)
                    .with_draft_n_accepted(2)
            )
        );
        assert_eq!(llama_full.vllm, None);

        let llama_no_draft = response_metadata(&json!({
            "model": "qwen3-30b",
            "choices": reply_choice(),
            "timings": {
                "prompt_n": 7, "prompt_ms": 12.5, "prompt_per_second": 560.0,
                "predicted_n": 3, "predicted_ms": 30.5, "predicted_per_second": 98.5
            }
        }));
        assert!(llama_no_draft.diagnostics.is_empty());
        let timings = llama_no_draft.llama.unwrap();
        assert_eq!((timings.draft_n, timings.draft_n_accepted), (0, 0));

        let vllm_full = response_metadata(&json!({
            "model": "meta-llama/Llama-3.1-8B-Instruct",
            "choices": reply_choice(),
            "metrics": {
                "time_to_first_token_ms": 8.5, "generation_time_ms": 22.5,
                "queue_time_ms": 1.5, "mean_itl_ms": 7.5, "tokens_per_second": 133.5
            }
        }));
        assert!(vllm_full.diagnostics.is_empty());
        assert_eq!(
            vllm_full.vllm,
            Some(
                VllmMetrics::new()
                    .with_time_to_first_token_ms(Some(8.5))
                    .with_generation_time_ms(Some(22.5))
                    .with_queue_time_ms(Some(1.5))
                    .with_mean_itl_ms(Some(7.5))
                    .with_tokens_per_second(Some(133.5))
            )
        );

        let vllm_partial = response_metadata(&json!({
            "model": "m",
            "choices": reply_choice(),
            "metrics": { "time_to_first_token_ms": 8.5 }
        }));
        assert!(vllm_partial.diagnostics.is_empty());
        assert_eq!(
            vllm_partial.vllm,
            Some(VllmMetrics::new().with_time_to_first_token_ms(Some(8.5)))
        );

        for body in [
            json!({ "model": "m", "choices": reply_choice() }),
            json!({ "model": "m", "choices": reply_choice(), "usage": null, "timings": null, "metrics": null }),
        ] {
            let (metadata, warnings) = with_warn_count(&body);
            assert_eq!(warnings, 0, "absence is normal, never a warning: {body}");
            assert_eq!(metadata.model, "m");
            assert_eq!(metadata.usage, None);
            assert_eq!(metadata.llama, None);
            assert_eq!(metadata.vllm, None);
        }
    }

    #[test]
    fn malformed_metadata_degrades_to_none_with_bounded_escaped_diagnostics() {
        let body = json!({
            "model": 7,
            "choices": reply_choice(),
            "usage": { "prompt_tokens": "seven" },
            "timings": { "prompt_n": 7 },
            "metrics": ["not", "an", "object"]
        });

        let (metadata, warnings) = with_warn_count(&body);
        assert_eq!(metadata.model, "", "a non-string model records as empty");
        assert_eq!(metadata.usage, None, "non-numeric token counts degrade");
        assert_eq!(metadata.llama, None, "incomplete timings degrade");
        assert_eq!(metadata.vllm, None, "array metrics degrade");
        assert_eq!(warnings, 4, "each malformed section warns exactly once");

        for section in ["usage", "timings", "metrics"] {
            for payload in ["x".repeat(100_000), "\u{0007}".repeat(10_000)] {
                let mut body = json!({ "model": "m", "choices": reply_choice() });
                body[section] = Value::String(payload);
                let meta = response_metadata(&body);
                assert_eq!(meta.diagnostics.len(), 1, "{section}");
                let line = &meta.diagnostics[0];
                assert!(line.chars().count() <= 2000);
                assert!(!line.chars().any(char::is_control));
            }
        }
    }

    #[test]
    fn missing_model_records_empty_and_warns() {
        let body = json!({ "choices": reply_choice() });

        let (metadata, warnings) = with_warn_count(&body);
        assert_eq!(metadata.model, "");
        assert_eq!(warnings, 1, "an OpenAI-shaped body without a model warns");
    }
}
