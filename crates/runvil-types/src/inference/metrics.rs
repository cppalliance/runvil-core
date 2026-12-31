//! Canonical model-call metrics vocabulary.
//!
//! Everything measured about one model call - token accounting, backend
//! timings, and the calling client's own clock. The caller fills these values
//! from the backend's response and from its own clock; they cross every
//! boundary as plain serde data.
//!
//! # Serialized form
//! Every type here serializes with serde; absent optional fields are
//! omitted and deserialize back as `None`.

use serde::{Deserialize, Serialize};

/// Measurements for one model call, grouped by who measured them.
///
/// Read these on the completed response. The model server can report token
/// counts and its own timings. The calling client measures elapsed time
/// separately. Compare the two to investigate delays. A missing section means
/// its source did not report it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct InferenceMetrics {
    /// Token accounting, when the backend reported usage.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<TokenUsage>,
    /// llama.cpp server timings, when that backend served the call.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub llama: Option<LlamaCppMetrics>,
    /// vLLM request metrics, when that backend served the call.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vllm: Option<VllmMetrics>,
    /// Timing measured by the calling client itself.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client: Option<ClientTimings>,
}

impl InferenceMetrics {
    /// Builds metrics with every section absent.
    #[must_use]
    pub fn new() -> InferenceMetrics {
        InferenceMetrics::default()
    }

    /// Sets the backend's token accounting.
    #[must_use]
    pub fn with_usage(mut self, usage: Option<TokenUsage>) -> InferenceMetrics {
        self.usage = usage;
        self
    }

    /// Sets the llama.cpp server timings.
    #[must_use]
    pub fn with_llama(mut self, llama: Option<LlamaCppMetrics>) -> InferenceMetrics {
        self.llama = llama;
        self
    }

    /// Sets the vLLM request metrics.
    #[must_use]
    pub fn with_vllm(mut self, vllm: Option<VllmMetrics>) -> InferenceMetrics {
        self.vllm = vllm;
        self
    }

    /// Sets the timing the calling client measured.
    #[must_use]
    pub fn with_client(mut self, client: Option<ClientTimings>) -> InferenceMetrics {
        self.client = client;
        self
    }
}

/// The model server's count of tokens it read and generated for one call.
///
/// Use the prompt, completion, and total counts for accounting. Cached prompt
/// tokens and reasoning tokens are optional details of those counts. Adding the
/// details to the total would count them twice.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct TokenUsage {
    /// Tokens in the prompt.
    pub prompt_tokens: u32,
    /// Tokens generated in the completion.
    pub completion_tokens: u32,
    /// Prompt plus completion tokens.
    pub total_tokens: u32,
    /// Prompt tokens served from a prefix cache, when the backend reports
    /// the detail.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cached_tokens: Option<u32>,
    /// Tokens spent on reasoning, when the backend reports the detail.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<u32>,
}

impl TokenUsage {
    /// Builds the accounting from the prompt, completion, and total token
    /// counts, with neither detail reported.
    #[must_use]
    pub fn new(prompt_tokens: u32, completion_tokens: u32, total_tokens: u32) -> TokenUsage {
        TokenUsage {
            prompt_tokens,
            completion_tokens,
            total_tokens,
            cached_tokens: None,
            reasoning_tokens: None,
        }
    }

    /// Sets the prompt tokens served from a prefix cache.
    #[must_use]
    pub fn with_cached_tokens(mut self, cached_tokens: Option<u32>) -> TokenUsage {
        self.cached_tokens = cached_tokens;
        self
    }

    /// Sets the tokens spent on reasoning.
    #[must_use]
    pub fn with_reasoning_tokens(mut self, reasoning_tokens: Option<u32>) -> TokenUsage {
        self.reasoning_tokens = reasoning_tokens;
        self
    }
}

/// The timings and token counts a llama.cpp server reports for one model call.
///
/// Use them to compare time spent reading the prompt with time spent generating
/// the answer. The server reports durations in milliseconds and rates in tokens
/// per second. Draft counters show how many proposed tokens the model accepted.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct LlamaCppMetrics {
    /// Prompt tokens processed.
    pub prompt_n: u32,
    /// Wall-clock milliseconds spent processing the prompt.
    pub prompt_ms: f64,
    /// Prompt processing rate in tokens per second.
    pub prompt_per_second: f64,
    /// Tokens predicted.
    pub predicted_n: u32,
    /// Wall-clock milliseconds spent predicting.
    pub predicted_ms: f64,
    /// Prediction rate in tokens per second.
    pub predicted_per_second: f64,
    /// Draft tokens proposed by speculative decoding.
    #[serde(default)]
    pub draft_n: u32,
    /// Draft tokens the target model accepted.
    #[serde(default)]
    pub draft_n_accepted: u32,
}

impl LlamaCppMetrics {
    /// Builds the timings from the prompt and prediction measurements, with
    /// both draft counters at zero, as when no draft model ran.
    #[must_use]
    pub fn new(
        prompt_n: u32,
        prompt_ms: f64,
        prompt_per_second: f64,
        predicted_n: u32,
        predicted_ms: f64,
        predicted_per_second: f64,
    ) -> LlamaCppMetrics {
        LlamaCppMetrics {
            prompt_n,
            prompt_ms,
            prompt_per_second,
            predicted_n,
            predicted_ms,
            predicted_per_second,
            draft_n: 0,
            draft_n_accepted: 0,
        }
    }

    /// Sets the draft tokens speculative decoding proposed.
    #[must_use]
    pub fn with_draft_n(mut self, draft_n: u32) -> LlamaCppMetrics {
        self.draft_n = draft_n;
        self
    }

    /// Sets the draft tokens the target model accepted.
    #[must_use]
    pub fn with_draft_n_accepted(mut self, draft_n_accepted: u32) -> LlamaCppMetrics {
        self.draft_n_accepted = draft_n_accepted;
        self
    }
}

/// Measurements a vLLM server reports for one request.
///
/// Use the queue time, time to first token, and generation time to see where
/// the server spent time. Durations are in milliseconds and the generation rate
/// is in tokens per second. Each measurement is optional. The client measures
/// its own wait separately.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct VllmMetrics {
    /// Milliseconds from request start to the first generated token.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub time_to_first_token_ms: Option<f64>,
    /// Milliseconds spent generating.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub generation_time_ms: Option<f64>,
    /// Milliseconds the request waited in the scheduler queue.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub queue_time_ms: Option<f64>,
    /// Mean inter-token latency in milliseconds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mean_itl_ms: Option<f64>,
    /// Generation rate in tokens per second.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tokens_per_second: Option<f64>,
}

impl VllmMetrics {
    /// Builds metrics with every measurement absent.
    #[must_use]
    pub fn new() -> VllmMetrics {
        VllmMetrics::default()
    }

    /// Sets the milliseconds to the first generated token.
    #[must_use]
    pub fn with_time_to_first_token_ms(mut self, ms: Option<f64>) -> VllmMetrics {
        self.time_to_first_token_ms = ms;
        self
    }

    /// Sets the milliseconds spent generating.
    #[must_use]
    pub fn with_generation_time_ms(mut self, ms: Option<f64>) -> VllmMetrics {
        self.generation_time_ms = ms;
        self
    }

    /// Sets the milliseconds the request waited in the scheduler queue.
    #[must_use]
    pub fn with_queue_time_ms(mut self, ms: Option<f64>) -> VllmMetrics {
        self.queue_time_ms = ms;
        self
    }

    /// Sets the mean inter-token latency in milliseconds.
    #[must_use]
    pub fn with_mean_itl_ms(mut self, ms: Option<f64>) -> VllmMetrics {
        self.mean_itl_ms = ms;
        self
    }

    /// Sets the generation rate in tokens per second.
    #[must_use]
    pub fn with_tokens_per_second(mut self, rate: Option<f64>) -> VllmMetrics {
        self.tokens_per_second = rate;
        self
    }
}

/// How long one model call took on the calling client's clock, in milliseconds.
///
/// Use `e2e_ms` for the full wait from sending the request to receiving the
/// completed response. For streams, the client can also time the first fragment
/// and the average gap between fragments. A fragment may contain several
/// tokens, so these times can differ from the server's token timings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ClientTimings {
    /// Milliseconds from sending the request to the first streamed fragment.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ttft_ms: Option<f64>,
    /// Mean gap in milliseconds between at least two streamed fragments.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mean_itl_ms: Option<f64>,
    /// Milliseconds from sending the request to the completed response.
    pub e2e_ms: f64,
}

impl ClientTimings {
    /// Builds the timing of a call that took `e2e_ms` milliseconds, with no
    /// streamed-token timings.
    #[must_use]
    pub fn new(e2e_ms: f64) -> ClientTimings {
        ClientTimings {
            ttft_ms: None,
            mean_itl_ms: None,
            e2e_ms,
        }
    }

    /// Sets the milliseconds to the first streamed fragment.
    #[must_use]
    pub fn with_ttft_ms(mut self, ttft_ms: Option<f64>) -> ClientTimings {
        self.ttft_ms = ttft_ms;
        self
    }

    /// Sets the mean inter-token latency in milliseconds.
    #[must_use]
    pub fn with_mean_itl_ms(mut self, mean_itl_ms: Option<f64>) -> ClientTimings {
        self.mean_itl_ms = mean_itl_ms;
        self
    }
}

#[cfg(test)]
mod tests {
    //! Tests for the metrics vocabulary: constructors, serde round trips, and the
    //! persisted line shape.

    use serde::de::DeserializeOwned;
    use serde_json::json;

    use super::*;

    fn round_trip<T>(value: &T) -> T
    where
        T: Serialize + DeserializeOwned,
    {
        let json = serde_json::to_string(value).expect("value serializes");
        serde_json::from_str(&json).expect("value deserializes")
    }

    fn assert_wire<T: Serialize>(value: &T, expected: &str) {
        let actual = serde_json::to_string(value).expect("value serializes");
        assert_eq!(actual, expected);
    }

    fn full_metrics() -> InferenceMetrics {
        InferenceMetrics::new()
            .with_usage(Some(
                TokenUsage::new(7, 3, 10)
                    .with_cached_tokens(Some(2))
                    .with_reasoning_tokens(Some(1)),
            ))
            .with_llama(Some(
                LlamaCppMetrics::new(7, 12.5, 560.0, 3, 30.5, 98.5)
                    .with_draft_n(4)
                    .with_draft_n_accepted(2),
            ))
            .with_vllm(Some(
                VllmMetrics::new()
                    .with_time_to_first_token_ms(Some(8.5))
                    .with_generation_time_ms(Some(22.5))
                    .with_queue_time_ms(Some(1.5))
                    .with_mean_itl_ms(Some(7.5))
                    .with_tokens_per_second(Some(133.5)),
            ))
            .with_client(Some(
                ClientTimings::new(41.5)
                    .with_ttft_ms(Some(9.5))
                    .with_mean_itl_ms(Some(8.25)),
            ))
    }

    #[test]
    fn a_constructor_leaves_every_optional_field_at_its_default() {
        assert_eq!(InferenceMetrics::new(), InferenceMetrics::default());
        assert_eq!(InferenceMetrics::new().usage, None);
        let usage = TokenUsage::new(7, 3, 10);
        assert_eq!((usage.cached_tokens, usage.reasoning_tokens), (None, None));
        let llama = LlamaCppMetrics::new(7, 12.5, 560.0, 3, 30.5, 98.5);
        assert_eq!(
            (llama.draft_n, llama.draft_n_accepted),
            (0, 0),
            "an absent draft counter means no drafted tokens"
        );
        assert_eq!(VllmMetrics::new(), VllmMetrics::default());
        let client = ClientTimings::new(41.5);
        assert_eq!((client.ttft_ms, client.mean_itl_ms), (None, None));
    }

    #[test]
    fn every_vocabulary_type_round_trips_through_serde() {
        let metrics = full_metrics();
        let usage = metrics.usage.as_ref().expect("usage is populated");
        assert_eq!(&round_trip(usage), usage);
        let llama = metrics.llama.as_ref().expect("llama is populated");
        assert_eq!(&round_trip(llama), llama);
        let vllm = metrics.vllm.as_ref().expect("vllm is populated");
        assert_eq!(&round_trip(vllm), vllm);
        let client = metrics.client.as_ref().expect("client is populated");
        assert_eq!(&round_trip(client), client);
        assert_eq!(round_trip(&metrics), metrics);
    }

    #[test]
    fn metrics_line_shape_is_stable() {
        // The pinned line is the serialized form of a call's metrics: each
        // field's name, the field order, and which absent sections are left
        // out.
        let line = concat!(
            r#"{"usage":{"prompt_tokens":7,"completion_tokens":3,"#,
            r#""total_tokens":10,"cached_tokens":2,"reasoning_tokens":1},"#,
            r#""llama":{"prompt_n":7,"prompt_ms":12.5,"prompt_per_second":560.0,"#,
            r#""predicted_n":3,"predicted_ms":30.5,"predicted_per_second":98.5,"#,
            r#""draft_n":4,"draft_n_accepted":2},"#,
            r#""vllm":{"time_to_first_token_ms":8.5,"generation_time_ms":22.5,"#,
            r#""queue_time_ms":1.5,"mean_itl_ms":7.5,"tokens_per_second":133.5},"#,
            r#""client":{"ttft_ms":9.5,"mean_itl_ms":8.25,"e2e_ms":41.5}}"#,
        );
        assert_wire(&full_metrics(), line);
        // Absent sections are omitted from the line.
        assert_wire(&InferenceMetrics::new(), "{}");
    }

    /// A non-finite `f64` has no JSON number form, so `serde_json` writes it
    /// as `null`; it would read back as a null or absent field, not the value
    /// that went in. Replay comparison needs bit-for-bit equality, so the
    /// producers reject non-finite values at the source instead of letting
    /// the serializer erase them: a request temperature through
    /// `SamplingTemperature::new`, and a timer's seconds through the task timeout
    /// parse, which hands on a `Duration`.
    #[test]
    fn a_non_finite_f64_serializes_to_null() {
        for non_finite in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert_eq!(
                serde_json::to_string(&non_finite).expect("a non-finite float must serialize"),
                "null",
                "a non-finite float has no JSON number form"
            );
        }
        let metrics = VllmMetrics::new().with_mean_itl_ms(Some(f64::NAN));
        assert_eq!(
            serde_json::to_string(&metrics).expect("metrics must serialize"),
            r#"{"mean_itl_ms":null}"#,
            "a non-finite timing reaches the log as null"
        );
    }

    /// `Value::Object` is a `BTreeMap`, so serialization emits keys in sorted
    /// order no matter the order they were inserted. No crate enables
    /// `serde_json`'s `preserve_order`; were one to, insertion order would
    /// leak into the log line and two equal payloads could print differently.
    #[test]
    fn object_keys_serialize_in_canonical_order() {
        // Object keys must be sorted, not held in insertion order.
        assert_wire(&json!({ "z": 1, "a": 2, "m": 3 }), r#"{"a":2,"m":3,"z":1}"#);
    }
}
