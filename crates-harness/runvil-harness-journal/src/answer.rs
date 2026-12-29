use std::collections::BTreeMap;
use std::num::NonZeroU32;

use runvil_context::{InferenceResponse, SharedItem};
use runvil_harness::effect::EffectAnswer;
use runvil_harness::harness::make_recorder_error;
use runvil_types::{
    Error, ErrorCode, ErrorFact, InferenceMetrics, InferenceStopReason, ModelDescriptor,
    SourceSpan, ToolOutput, ToolOutputTrust,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub(crate) fn of_chat(
    result: &Result<(Box<InferenceResponse>, Box<ModelDescriptor>), Error>,
) -> Result<Value, Error> {
    let stored = match result {
        Ok((response, dispatch_model)) => Ok(StoredResponse {
            model: response.model().to_owned(),
            dispatch_model: dispatch_model.as_ref().clone(),
            output: response.output().to_vec(),
            stop_reason: response.stop_reason().clone(),
            metrics: response.metrics.clone(),
            metadata_diagnostics: response.metadata_diagnostics.clone(),
        }),
        Err(error) => Err(StoredError::of(error)),
    };
    let encoded = serde_json::to_value(&stored).map_err(make_recorder_error)?;
    // JSON silently changes non-finite floats into null, including optional
    // timings where a subsequent decode could mistake null for missing data.
    if let Ok(response) = &stored
        && let Some(metrics) = &response.metrics
        && InferenceMetrics::deserialize(&encoded["Ok"]["metrics"]).map_err(make_recorder_error)?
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
    let stored =
        Result::<StoredResponse, StoredError>::deserialize(answer).map_err(make_recorder_error)?;
    Ok(EffectAnswer::Chat(match stored {
        Ok(saved) => {
            let mut response = InferenceResponse::new(saved.model, saved.output, saved.stop_reason)
                .map_err(make_recorder_error)?;
            response.metrics = saved.metrics;
            response.metadata_diagnostics = saved.metadata_diagnostics;
            Ok((Box::new(response), Box::new(saved.dispatch_model)))
        }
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

// Replay uses the validated output, including signed blocks. Network debug
// copies supplied by a custom broker belong to that broker.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredResponse {
    model: String,
    dispatch_model: ModelDescriptor,
    output: Vec<SharedItem>,
    stop_reason: InferenceStopReason,
    metrics: Option<InferenceMetrics>,
    metadata_diagnostics: Vec<String>,
}

#[derive(Serialize, Deserialize)]
struct StoredOutput {
    text: String,
    trust: ToolOutputTrust,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct StoredError {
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

impl StoredOutput {
    fn rebuild(self) -> ToolOutput {
        if self.trust == ToolOutputTrust::Trusted {
            ToolOutput::trusted(self.text)
        } else {
            ToolOutput::untrusted(self.text)
        }
    }
}

impl StoredError {
    pub(crate) fn of(error: &Error) -> StoredError {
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

    pub(crate) fn rebuild(self) -> Result<Error, Error> {
        let code = ErrorCode::from_tag(&self.code)
            .ok_or_else(|| make_recorder_error("unknown recorded error code"))?;
        let mut error = Error::new(code, self.message, self.prose);
        if let Some(at) = self.at {
            let at = SourceSpan::new(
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

const FACTS: [ErrorFact; 15] = [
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
    ErrorFact::HttpStatus,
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
        ErrorFact::HttpStatus => "HttpStatus",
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
    use runvil_context::InferenceResponse;
    use runvil_harness::effect::EffectAnswer;
    use runvil_types::{RawProviderExchange, ToolCall};
    use serde_json::json;

    use super::{chat, of_chat};

    fn test_model(name: &str) -> Box<super::ModelDescriptor> {
        Box::new(super::ModelDescriptor::new(
            runvil_types::ModelId::new("test", name).expect("valid id"),
            "test",
            None,
            None,
        ))
    }

    #[test]
    fn chat_answer_omits_even_a_custom_brokers_debug_copy() {
        let raw = RawProviderExchange::new(
            json!({ "model": "gpt-5", "messages": [] }),
            json!({ "id": "resp_1" }),
        );
        let original = InferenceResponse::text("gpt-5", "hi")
            .expect("valid response")
            .with_raw(raw);
        let stored =
            of_chat(&Ok((Box::new(original), test_model("gpt-5")))).expect("completion serializes");
        assert!(stored["Ok"].get("raw").is_none());
        let EffectAnswer::Chat(Ok((rebuilt, _))) = chat(&stored).expect("completion rebuilds")
        else {
            panic!("expected completion");
        };

        assert_eq!(rebuilt.visible_text(), "hi");
        assert!(rebuilt.raw().is_none());
    }

    #[test]
    fn decoding_revalidates_the_entire_batch_before_replay() {
        let first = ToolCall::from_parts(
            "c1",
            "find",
            json!({ "q": "x", "filters": [true, null, {"score": 0.12}] }),
        )
        .expect("call 1");
        let second = ToolCall::from_parts("c2", "bare", json!({})).expect("call 2");
        let original =
            InferenceResponse::tool_calls("gemini-2.5-pro", vec![first, second]).unwrap();
        let stored = of_chat(&Ok((
            Box::new(original.clone()),
            test_model("gemini-2.5-pro"),
        )))
        .expect("serializes");
        let EffectAnswer::Chat(Ok((rebuilt, _))) = chat(&stored).expect("rebuilds") else {
            panic!("expected response");
        };
        assert_eq!(*rebuilt, original);
        for (path, value) in [
            ("/Ok/output/0/blocks/1/id", json!("c1")),
            ("/Ok/output/0/blocks/0/arguments", json!([])),
            ("/Ok/output/0/role", json!("user")),
            ("/Ok/output", json!([])),
            ("/Ok/model", json!(" ")),
            ("/Ok/stop_reason", json!("length")),
            ("/Ok/stop_reason", json!("content_filter")),
        ] {
            let mut corrupt = stored.clone();
            *corrupt.pointer_mut(path).unwrap() = value;
            assert_eq!(
                chat(&corrupt).unwrap_err().code,
                runvil_types::ErrorCode::RecorderFailed,
                "{path}"
            );
        }
    }
}
