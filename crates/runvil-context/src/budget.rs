//! Context capacity, tool result allowances, request pacing and usage reporting.

use std::num::NonZeroU32;

use runvil_types::{ContextWindowLayout, ModelDescriptor, TokenUsage};

use crate::{InferenceResponse, Projection, estimate_tokens};

const BYTES_PER_TOKEN: u64 = 4;

/// The input allowance and reply reserve for one model invocation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TokenBudget {
    input_limit: Option<u32>,
    output_reserve: u32,
}

impl TokenBudget {
    /// Reserves generation once, then applies the separate input ceiling.
    #[must_use]
    pub fn new(model: &ModelDescriptor, max_tokens: Option<NonZeroU32>) -> Self {
        let output_reserve = output_reserve(model, max_tokens);
        let window = model
            .context
            .map(|n| n.get().saturating_sub(output_reserve));
        let input_limit = match (window, model.controls.max_input.map(NonZeroU32::get)) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        Self {
            input_limit,
            output_reserve,
        }
    }

    /// Restores a recorded usable allowance. Replay reserves zero additional tokens.
    #[must_use]
    pub const fn from_input_limit(input_limit: Option<u32>) -> Self {
        Self {
            input_limit,
            output_reserve: 0,
        }
    }

    /// Tokens set aside for generation in the shared window.
    #[must_use]
    pub const fn output_reserve(self) -> u32 {
        self.output_reserve
    }

    /// Usable input tokens. `None` means unknown and `Some(0)` means exhausted.
    #[must_use]
    pub const fn input_limit(self) -> Option<u32> {
        self.input_limit
    }

    /// Input tokens left after counting `used`, including cached input.
    #[must_use]
    pub fn remaining(self, used: u64) -> Option<u64> {
        self.input_limit
            .map(|limit| u64::from(limit).saturating_sub(used))
    }

    /// Suggested byte limit for each pending client result, or zero for a final reply.
    ///
    /// The minimum leaves room for a notice even when the window is full.
    /// Check the next projection again after appending results.
    #[must_use]
    pub fn tool_reply_bytes(self, sent: &Projection, reply: &InferenceResponse) -> usize {
        let calls = reply.iter_pending_calls().count();
        if calls == 0 {
            return 0;
        }
        let Some(limit) = self.input_limit.map(u64::from) else {
            return 10_000;
        };
        let used = reply
            .usage()
            .filter(|usage| usage.total_tokens > 0)
            .map_or_else(
                || estimate_tokens(sent).saturating_add(estimate_tokens(reply.output())),
                |usage| u64::from(usage.total_tokens),
            );
        // Limit a single result to an eighth of the input and share half
        // the remaining space across the batch.
        let single = limit * BYTES_PER_TOKEN / 8;
        let batch = limit.saturating_sub(used) * BYTES_PER_TOKEN / 2;
        let bytes = single.min(batch / calls as u64);
        usize::try_from(bytes)
            .unwrap_or(usize::MAX)
            .clamp(256, 40_000)
    }
}

/// Usable input after reserving generation and applying the input-only ceiling.
#[must_use]
pub fn input_limit(model: &ModelDescriptor, max_tokens: Option<NonZeroU32>) -> Option<u32> {
    TokenBudget::new(model, max_tokens).input_limit()
}

/// Shared windows reserve the explicit or required transport cap. When the
/// provider chooses the cap, estimate a reserve of at most half the window.
/// Independent windows charge generation separately.
#[must_use]
pub fn output_reserve(model: &ModelDescriptor, max_tokens: Option<NonZeroU32>) -> u32 {
    if model.controls.context_kind == ContextWindowLayout::Independent {
        return 0;
    }
    if let Some(cap) = max_tokens.or(model.controls.default_max_tokens) {
        return cap.get();
    }
    let Some(window) = model.context.map(NonZeroU32::get) else {
        return 0;
    };
    let estimate = match model.max_output {
        Some(limit) => limit.get().min((window / 4).clamp(8192, 20_000)),
        None => (window / 8).min(8192),
    };
    estimate.min(window / 2)
}

/// Estimates a pacing reservation from the serialized request, including
/// framing and schemas. Every request reserves at least one token.
#[must_use]
pub fn estimate_wire_tokens(body_bytes: usize) -> u64 {
    (u64::try_from(body_bytes).unwrap_or(u64::MAX) / BYTES_PER_TOKEN).max(1)
}

/// Prompt tokens charged outside the prefix cache for one call.
#[must_use]
pub fn uncached_prompt_tokens(usage: &TokenUsage) -> u32 {
    usage
        .prompt_tokens
        .saturating_sub(usage.cached_tokens.unwrap_or(0))
}

/// Cumulative usage across completed calls, distinct from context occupancy.
#[derive(Default, Debug)]
pub struct TokenTotals {
    prompt: u64,
    cached: u64,
    uncached_prompt: u64,
    completion: u64,
    reasoning: u64,
    total: u64,
}

impl TokenTotals {
    /// Adds one provider report. Excess cached tokens in one call cannot
    /// reduce the uncached count in another.
    pub fn record(&mut self, usage: &TokenUsage) {
        self.prompt = self.prompt.saturating_add(u64::from(usage.prompt_tokens));
        self.cached = self
            .cached
            .saturating_add(u64::from(usage.cached_tokens.unwrap_or(0)));
        self.uncached_prompt = self
            .uncached_prompt
            .saturating_add(u64::from(uncached_prompt_tokens(usage)));
        self.completion = self
            .completion
            .saturating_add(u64::from(usage.completion_tokens));
        self.reasoning = self
            .reasoning
            .saturating_add(u64::from(usage.reasoning_tokens.unwrap_or(0)));
        self.total = self.total.saturating_add(u64::from(usage.total_tokens));
    }

    /// Prompt tokens including cache hits.
    #[must_use]
    pub const fn prompt_tokens(&self) -> u64 {
        self.prompt
    }

    /// Reported cached tokens, even when a provider reports more than its prompt count.
    #[must_use]
    pub const fn cached_tokens(&self) -> u64 {
        self.cached
    }

    /// Sum of the per-call uncached prompt counts.
    #[must_use]
    pub const fn uncached_prompt_tokens(&self) -> u64 {
        self.uncached_prompt
    }

    /// Generated tokens including reasoning counted by the provider.
    #[must_use]
    pub const fn completion_tokens(&self) -> u64 {
        self.completion
    }

    /// Reasoning tokens reported by providers.
    #[must_use]
    pub const fn reasoning_tokens(&self) -> u64 {
        self.reasoning
    }

    /// Sum of provider totals, independent of the individual counts.
    #[must_use]
    pub const fn total_tokens(&self) -> u64 {
        self.total
    }

    /// Percentage of prompt tokens served from cache, bounded to 0 through 100.
    #[must_use]
    pub fn cached_percent(&self) -> f64 {
        cached_percent(self.prompt, self.cached)
    }
}

/// Cache hit percentage for reported totals, zero when the prompt count is zero.
#[must_use]
#[expect(
    clippy::cast_precision_loss,
    reason = "percentage display needs only the leading digits of large token totals"
)]
pub fn cached_percent(prompt_tokens: u64, cached_tokens: u64) -> f64 {
    if prompt_tokens == 0 {
        0.0
    } else {
        (cached_tokens.min(prompt_tokens) as f64 / prompt_tokens as f64) * 100.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Conversation, Record};
    use runvil_types::{InferenceMetrics, ModelControls, ModelId, ToolCall, ToolExecutor};

    fn model(window: u32) -> ModelDescriptor {
        ModelDescriptor::new(
            ModelId::new("test", "model").unwrap(),
            "test",
            NonZeroU32::new(window),
            None,
        )
    }

    #[test]
    fn reserve_once_then_apply_the_input_ceiling() {
        let mut info = model(32_768).with_controls(ModelControls {
            default_max_tokens: NonZeroU32::new(4096),
            ..ModelControls::default()
        });
        assert_eq!(input_limit(&info, None), Some(28_672));
        info.controls.max_input = NonZeroU32::new(16_384);
        assert_eq!(input_limit(&info, None), Some(16_384));
        let budget = TokenBudget::new(&info, NonZeroU32::new(24_576));
        assert_eq!(budget.output_reserve(), 24_576);
        assert_eq!(budget.input_limit(), Some(8192));
        assert_eq!(budget.remaining(8191), Some(1));
        assert_eq!(budget.remaining(8192), Some(0));
        assert_eq!(budget.remaining(u64::MAX), Some(0));

        let restored = TokenBudget::from_input_limit(budget.input_limit());
        assert_eq!(restored.remaining(8191), Some(1));
        assert_eq!(restored.output_reserve(), 0);

        let cap = NonZeroU32::new(32_768);
        assert_eq!(input_limit(&info, cap), Some(0));
        assert_eq!(input_limit(&info, NonZeroU32::MAX.into()), Some(0));
        info.controls.context_kind = ContextWindowLayout::Independent;
        assert_eq!(input_limit(&info, cap), Some(16_384));
        assert_eq!(output_reserve(&info, cap), 0);
        info.controls.max_input = None;
        assert_eq!(input_limit(&info, cap), Some(32_768));
        assert_eq!(input_limit(&info, None), Some(32_768));
    }

    #[test]
    fn provider_managed_generation_uses_a_bounded_estimate() {
        for (window, max_output, expected) in [
            (117, None, 14),
            (32_768, None, 4096),
            (131_072, None, 8192),
            (4096, NonZeroU32::new(4096), 2048),
            (32_768, NonZeroU32::new(10_000), 8192),
            (65_536, NonZeroU32::new(24_000), 16_384),
            (131_072, NonZeroU32::new(32_768), 20_000),
            (131_072, NonZeroU32::new(17_000), 17_000),
        ] {
            let info = model(window).with_max_output(max_output);
            assert_eq!(output_reserve(&info, None), expected);
        }
    }

    #[test]
    fn unknown_window_still_honors_a_separate_input_cap() {
        let mut info = model(0);
        let budget = TokenBudget::new(&info, None);
        assert_eq!(budget.output_reserve(), 0);
        assert_eq!(budget.input_limit(), None);
        assert_eq!(budget.remaining(u64::MAX), None);
        info.controls.max_input = NonZeroU32::new(9999);
        assert_eq!(input_limit(&info, NonZeroU32::new(8192)), Some(9999));
    }

    fn requests(count: u32) -> InferenceResponse {
        let calls = (0..count)
            .map(|i| ToolCall {
                id: format!("call-{i}"),
                name: "FixtureTool".into(),
                arguments: [("command".to_owned(), "pwd".into())].into_iter().collect(),
                executor: ToolExecutor::Client,
            })
            .collect();
        InferenceResponse::tool_calls("test", calls).unwrap()
    }

    fn sent(text: String) -> Projection {
        let mut conversation = Conversation::default();
        conversation.push(Record::user(text)).unwrap();
        conversation.project().unwrap()
    }

    #[test]
    fn parallel_results_share_the_remaining_space_using_reported_totals() {
        let sent = sent("Start".into());
        let usage = TokenUsage::new(6000, 40, 7000).with_cached_tokens(Some(5000));
        let reply = requests(2).with_metrics(InferenceMetrics::new().with_usage(Some(usage)));
        let allowance =
            |limit| TokenBudget::from_input_limit(limit).tool_reply_bytes(&sent, &reply);
        assert_eq!(allowance(Some(8000)), 1000);
        assert_eq!(allowance(Some(16_000)), 8000);
        assert_eq!(allowance(Some(6000)), 256);
        assert_eq!(allowance(Some(u32::MAX)), 40_000);
        assert_eq!(allowance(None), 10_000);
        let done = InferenceResponse::text("test", "Done").unwrap();
        assert_eq!(
            TokenBudget::from_input_limit(None).tool_reply_bytes(&sent, &done),
            0
        );
    }

    #[test]
    fn missing_or_zero_total_estimates_sent_input_and_original_output() {
        let sent = sent("x".repeat(24_000));
        let reply = requests(1);
        let used = estimate_tokens(&sent) + estimate_tokens(reply.output());
        let limit = u32::try_from(used + 500).unwrap();
        let budget = TokenBudget::from_input_limit(Some(limit));
        assert_eq!(budget.tool_reply_bytes(&sent, &reply), 1000);
        let zero = reply
            .with_metrics(InferenceMetrics::new().with_usage(Some(TokenUsage::new(100, 1, 0))));
        assert_eq!(budget.tool_reply_bytes(&sent, &zero), 1000);
    }

    #[test]
    fn wire_reservation_rounds_down_but_never_to_zero() {
        for (bytes, tokens) in [(0, 1), (3, 1), (4, 1), (7, 1), (8, 2), (11, 2)] {
            assert_eq!(estimate_wire_tokens(bytes), tokens);
        }
    }

    #[test]
    fn totals_preserve_provider_counts_and_subtract_cache_per_call() {
        let mut totals = TokenTotals::default();
        assert!(totals.cached_percent().abs() < f64::EPSILON);
        totals.record(
            &TokenUsage::new(100, 20, 121)
                .with_cached_tokens(Some(150))
                .with_reasoning_tokens(Some(9)),
        );
        assert!((totals.cached_percent() - 100.0).abs() < f64::EPSILON);
        totals.record(&TokenUsage::new(100, 10, 110));
        assert_eq!(totals.prompt_tokens(), 200);
        assert_eq!(totals.cached_tokens(), 150);
        assert_eq!(totals.uncached_prompt_tokens(), 100);
        assert_eq!(totals.completion_tokens(), 30);
        assert_eq!(totals.reasoning_tokens(), 9);
        assert_eq!(totals.total_tokens(), 231);
        assert!((totals.cached_percent() - 75.0).abs() < f64::EPSILON);
    }
}
