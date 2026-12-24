use std::collections::BTreeMap;
use std::num::NonZeroU32;

use runvil::effect::EffectAnswer;
use runvil::harness::make_recorder_error;
use runvil::metrics::CallMetrics;
use runvil::model::{Completion, CompletionResult, RawExchange, ToolCall};
use runvil::{Error, ErrorCode, ErrorFact, OutputTrust, SourceLoc, ToolOutput};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub(crate) fn of_chat(result: &Result<Box<Completion>, Error>) -> Result<Value, Error> {
    let stored = match result {
        Ok(completion) => Ok(StoredCompletion::of(completion)),
        Err(error) => Err(StoredError::of(error)),
    };
    let encoded = serde_json::to_value(&stored).map_err(make_recorder_error)?;
    // JSON silently changes non-finite floats into null, including optional
    // timings where a subsequent decode could mistake null for missing data.
    if let Ok(completion) = &stored
        && let Some(metrics) = &completion.metrics
        && CallMetrics::deserialize(&encoded["Ok"]["metrics"]).map_err(make_recorder_error)?
            != *metrics
    {
        return Err(make_recorder_error(
            "model timings cannot round trip through JSON",
        ));
    }
    Ok(encoded)
}

// A recorded performer failure is an answer. Only a malformed recording
// returns an outer error, which must stop the driver before resume.
pub(crate) fn chat(answer: &Value) -> Result<EffectAnswer, Error> {
    let stored = Result::<StoredCompletion, StoredError>::deserialize(answer)
        .map_err(make_recorder_error)?;
    Ok(EffectAnswer::Chat(match stored {
        Ok(completion) => Ok(Box::new(completion.rebuild().map_err(make_recorder_error)?)),
        Err(error) => Err(error.rebuild()?),
    }))
}

pub(crate) fn of_tool(result: &Result<ToolOutput, Error>) -> Result<Value, Error> {
    let stored = match result {
        Ok(output) => Ok(StoredOutput {
            text: output.text().to_owned(),
            trust: output.trust(),
        }),
        Err(error) => Err(StoredError::of(error)),
    };
    serde_json::to_value(stored).map_err(make_recorder_error)
}

pub(crate) fn tool(answer: &Value) -> Result<EffectAnswer, Error> {
    let stored =
        Result::<StoredOutput, StoredError>::deserialize(answer).map_err(make_recorder_error)?;
    Ok(EffectAnswer::ToolCall(match stored {
        Ok(output) => Ok(output.rebuild()),
        Err(error) => Err(error.rebuild()?),
    }))
}

#[derive(Serialize, Deserialize)]
struct StoredCompletion {
    model: String,
    finish_reason: Option<String>,
    reasoning_content: Option<String>,
    reply: Option<String>,
    tool_calls: Vec<StoredCall>,
    metrics: Option<CallMetrics>,
    metadata_diagnostics: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    raw: Option<StoredRawExchange>,
}

#[derive(Serialize, Deserialize)]
struct StoredRawExchange {
    request: Value,
    response: Value,
}

#[derive(Serialize, Deserialize)]
struct StoredCall {
    id: String,
    name: String,
    arguments: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    thought_signature: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct StoredOutput {
    text: String,
    trust: OutputTrust,
}

#[derive(Serialize, Deserialize)]
struct StoredError {
    code: String,
    message: String,
    prose: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    at: Option<StoredLoc>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    facts: BTreeMap<String, Value>,
}

#[derive(Serialize, Deserialize)]
struct StoredLoc {
    file: String,
    start_line: NonZeroU32,
    start_column: NonZeroU32,
    end_line: NonZeroU32,
    end_column: NonZeroU32,
}

impl StoredCompletion {
    fn of(completion: &Completion) -> StoredCompletion {
        let (reply, tool_calls) = match completion.result() {
            CompletionResult::Text(text) => (Some(text.clone()), Vec::new()),
            CompletionResult::ToolCalls(calls) => {
                (None, calls.iter().map(StoredCall::of).collect())
            }
        };
        StoredCompletion {
            model: completion.model().to_owned(),
            finish_reason: completion.finish_reason().map(str::to_owned),
            reasoning_content: completion.reasoning_content().map(str::to_owned),
            reply,
            tool_calls,
            metrics: completion.metrics().cloned(),
            metadata_diagnostics: completion.metadata_diagnostics().to_vec(),
            raw: completion.raw().map(|raw| StoredRawExchange {
                request: raw.request().clone(),
                response: raw.response().clone(),
            }),
        }
    }

    fn rebuild(self) -> Result<Completion, Error> {
        let result = match self.reply {
            Some(reply) if self.tool_calls.is_empty() => CompletionResult::Text(reply),
            Some(_) => {
                return Err(make_recorder_error(
                    "model answer has both text and tool calls",
                ));
            }
            None => CompletionResult::ToolCalls(
                self.tool_calls
                    .into_iter()
                    .map(|call| {
                        let mut built = ToolCall::from_parts(call.id, call.name, call.arguments)?;
                        if let Some(sig) = call.thought_signature {
                            built = built.with_thought_signature(sig);
                        }
                        Ok(built)
                    })
                    .collect::<Result<Vec<_>, _>>()?,
            ),
        };
        let mut completion = Completion::from_result(result, self.model)?
            .with_metadata_diagnostics(self.metadata_diagnostics);
        if let Some(finish_reason) = self.finish_reason {
            completion = completion.with_finish_reason(finish_reason);
        }
        if let Some(reasoning_content) = self.reasoning_content {
            completion = completion.with_reasoning_content(reasoning_content);
        }
        if let Some(metrics) = self.metrics {
            completion = completion.with_metrics(metrics);
        }
        if let Some(raw) = self.raw {
            completion = completion.with_raw(RawExchange::new(raw.request, raw.response));
        }
        Ok(completion)
    }
}

impl StoredCall {
    fn of(call: &ToolCall) -> StoredCall {
        StoredCall {
            id: call.id().to_owned(),
            name: call.name().to_owned(),
            arguments: Value::Object(call.arguments.clone()),
            thought_signature: call.thought_signature().map(str::to_owned),
        }
    }
}

impl StoredOutput {
    fn rebuild(self) -> ToolOutput {
        if self.trust == OutputTrust::Trusted {
            ToolOutput::trusted(self.text)
        } else {
            ToolOutput::untrusted(self.text)
        }
    }
}

impl StoredError {
    fn of(error: &Error) -> StoredError {
        StoredError {
            code: error.code.tag().to_owned(),
            message: error.message.clone(),
            prose: error.prose.clone(),
            at: error.at.as_ref().map(|at| StoredLoc {
                file: at.file.clone(),
                start_line: at.start_line,
                start_column: at.start_column,
                end_line: at.end_line,
                end_column: at.end_column,
            }),
            facts: error
                .facts
                .iter()
                .map(|(fact, value)| (fact_name(*fact).to_owned(), value.clone()))
                .collect::<BTreeMap<_, _>>(),
        }
    }

    fn rebuild(self) -> Result<Error, Error> {
        let code = ErrorCode::from_tag(&self.code)
            .ok_or_else(|| make_recorder_error("unknown recorded error code"))?;
        let mut error = Error::new(code, self.message, self.prose);
        if let Some(at) = self.at {
            let at = SourceLoc::new(
                at.file,
                at.start_line,
                at.start_column,
                at.end_line,
                at.end_column,
            )
            .ok_or_else(|| make_recorder_error("invalid recorded source location"))?;
            error.at = Some(at);
        }
        for (name, value) in self.facts {
            let key =
                fact(&name).ok_or_else(|| make_recorder_error("unknown recorded error fact"))?;
            error.facts.insert(key, value);
        }
        Ok(error)
    }
}

const FACTS: [ErrorFact; 14] = [
    ErrorFact::Path,
    ErrorFact::Name,
    ErrorFact::Task,
    ErrorFact::Tasks,
    ErrorFact::Anchor,
    ErrorFact::Count,
    ErrorFact::Limit,
    ErrorFact::Rule,
    ErrorFact::ValidUpTo,
    ErrorFact::Reason,
    ErrorFact::FinishReason,
    ErrorFact::Section,
    ErrorFact::Chain,
    ErrorFact::Run,
];

fn fact_name(fact: ErrorFact) -> &'static str {
    match fact {
        ErrorFact::Path => "Path",
        ErrorFact::Name => "Name",
        ErrorFact::Task => "Task",
        ErrorFact::Tasks => "Tasks",
        ErrorFact::Anchor => "Anchor",
        ErrorFact::Count => "Count",
        ErrorFact::Limit => "Limit",
        ErrorFact::Rule => "Rule",
        ErrorFact::ValidUpTo => "ValidUpTo",
        ErrorFact::Reason => "Reason",
        ErrorFact::FinishReason => "FinishReason",
        ErrorFact::Section => "Section",
        ErrorFact::Chain => "Chain",
        ErrorFact::Run => "Run",
    }
}

fn fact(name: &str) -> Option<ErrorFact> {
    FACTS.into_iter().find(|fact| fact_name(*fact) == name)
}

#[cfg(test)]
mod tests {
    use runvil::effect::EffectAnswer;
    use runvil::model::{Completion, CompletionResult, RawExchange, ToolCall};
    use serde_json::json;

    use super::{chat, of_chat};

    #[test]
    fn chat_answer_round_trips_raw_exchange() {
        let raw = RawExchange::new(
            json!({ "model": "gpt-5", "messages": [] }),
            json!({ "id": "resp_1" }),
        );
        let original = Completion::from_result(CompletionResult::Text(String::from("hi")), "gpt-5")
            .expect("valid completion")
            .with_raw(raw.clone());
        let stored = of_chat(&Ok(Box::new(original))).expect("completion serializes");
        let EffectAnswer::Chat(Ok(rebuilt)) = chat(&stored).expect("completion rebuilds") else {
            panic!("expected completion");
        };

        assert_eq!(rebuilt.raw(), Some(&raw));
    }

    #[test]
    fn chat_answer_round_trips_tool_call_thought_signature_and_omits_when_none() {
        let first = ToolCall::from_parts(
            "c1",
            "find",
            json!({ "q": "x", "filters": [true, null, {"score": 0.12}] }),
        )
        .expect("call 1")
        .with_thought_signature("sig_first");
        let second = ToolCall::from_parts("c2", "bare", json!({})).expect("call 2");
        let original = Completion::from_result(
            CompletionResult::ToolCalls(vec![first, second]),
            "gemini-2.5-pro",
        )
        .expect("completion");
        let stored = of_chat(&Ok(Box::new(original.clone()))).expect("serializes");
        assert_eq!(
            stored["Ok"]["tool_calls"][0]["thought_signature"],
            "sig_first"
        );
        assert!(
            stored["Ok"]["tool_calls"][1]
                .get("thought_signature")
                .is_none()
        );

        let EffectAnswer::Chat(Ok(rebuilt)) = chat(&stored).expect("rebuilds") else {
            panic!("expected completion");
        };
        assert_eq!(rebuilt.result(), original.result());
    }
}
