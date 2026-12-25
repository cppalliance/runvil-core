//! Context-window precheck, usage anchoring, and the built-in Rust
//! conversation compactor.
//!
//! A model request can trigger compaction before dispatch (when [`precheck`]
//! or [`near_limit`] sees the conversation past its window budget) or after
//! the broker reports `ContextOverflow`. Compaction runs a stepped
//! deterministic ladder first (`meta.compact = "discard"` removal, completed
//! tool-argument elision, and old tool-output clipping) and returns
//! `CompactionPlan::Rewrite` without an `infer` round whenever a
//! deterministic step frees enough room; otherwise it dispatches
//! `compact_small_window` (`<= 32,768` tokens) or `compact_large_window`
//! (`> 32,768` tokens) to summarize older turns through an `infer` round into
//! one user record marked `meta.summary = true`.

mod prompt;
mod prune;

use std::io;
use std::num::NonZeroU32;
use std::sync::Arc;

use runvil_engine_types::metrics::Usage;
use runvil_types::{BlockKind, Message, ModelBinding, ResultPart, Role};
use serde_json::json;

#[cfg(test)]
pub(crate) use self::prompt::{
    ShrinkLevel, SummaryProfile, build_handover_prompt, encode_record_at_level,
    encode_summary_record, extract_file_activity, extract_standing_instructions, partition_window,
    sanitize_summary, select_cut_point, serialize_for_summary, summary_prompt_budget,
};
#[cfg(test)]
pub(crate) use self::prune::{
    CLIP_OUTPUT_HEAD_BYTES, CLIP_OUTPUT_MIN_BYTES, CLIP_OUTPUT_TAIL_BYTES, ELIDE_ARG_MIN_BYTES,
};
pub(crate) use self::prune::{
    RecordUnit, clip_old_tool_outputs, elide_completed_tool_args, flatten_units, group_units,
    prune_discard, split_leading_system,
};
use crate::messages::MessageList;
use crate::projection::project_messages;
use crate::protocol::{ContentPart, MessageContent, MessageRecord};

/// The most bytes a compaction prompt may take in total, `SUMMARY_PROMPT_PREFIX`
/// and newline separators included.
pub(crate) const SUMMARY_ROOM_BYTES: usize = 48_000;

/// The most bytes of a single record's JSON-encoded summary representation
/// included in a compaction prompt, cut back to a UTF-8 character boundary.
pub(crate) const SUMMARY_RECORD_MAX_BYTES: usize = 1_500;

/// The prefix of the summarization prompt sent to `infer`.
pub(crate) const SUMMARY_PROMPT_PREFIX: &str = "Summarize this conversation:\n";

/// The prefix of the replacement user record a summary produces.
pub(crate) const SUMMARY_RECORD_PREFIX: &str = "Summary of the earlier conversation: ";

/// Rough characters-per-token divisor for the pre-dispatch estimate.
pub(crate) const CHARS_PER_TOKEN: u64 = 4;

/// Per-message framing overhead, in tokens: the role, separators, and
/// tool-call envelope a serialized message adds beyond its text.
pub(crate) const MESSAGE_OVERHEAD_TOKENS: u64 = 4;

/// The default output reserve never exceeds this many tokens when
/// `max_output` is unknown.
const DEFAULT_RESERVE_CAP: u32 = 8192;

/// The default output reserve when `max_output` is known on the model catalog
/// entry never exceeds this many tokens.
const MAX_OUTPUT_RESERVE_CAP: u32 = 20_000;

/// Context windows at or below this token count use the small-window tier.
const SMALL_WINDOW_MAX_TOKENS: u32 = 32_768;

/// Soft proactive compaction threshold as a percentage of usable input
/// (`context - reserve`).
const NEAR_LIMIT_PERCENT: u64 = 85;

/// Target post-rewrite usage as a percentage of usable input for a
/// deterministic step to skip `infer`.
const REWRITE_TARGET_PERCENT: u64 = 75;

/// Minimum savings as a percentage of usable input for a deterministic
/// rewrite to skip `infer`.
const REWRITE_MIN_SAVINGS_PERCENT: u64 = 15;

/// Minimum estimated tokens in the summarizable window before a soft
/// [`near_limit`] check triggers an `infer` summary.
const MIN_PROACTIVE_SUMMARIZE_TOKENS: u64 = 512;

/// Maximum kept-recent token budget on large context windows.
const LARGE_KEEP_RECENT_CAP: u64 = 20_000;

/// Why a request cannot fit the model's context window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverflowReason {
    /// The pre-dispatch estimate exceeds the model's context window; the
    /// check ran before any request was sent.
    Precheck,
    /// The provider rejected the request as too large for the model's
    /// context window.
    Provider,
}

impl OverflowReason {
    /// Parses an overflow reason tag.
    #[must_use]
    pub(crate) fn from_tag(tag: &str) -> Option<OverflowReason> {
        match tag {
            "precheck" => Some(OverflowReason::Precheck),
            "provider" => Some(OverflowReason::Provider),
            _ => None,
        }
    }

    /// The `reason` field of a `make_context_exhausted_error` error table.
    #[must_use]
    pub(crate) const fn tag(self) -> &'static str {
        match self {
            OverflowReason::Precheck => "precheck",
            OverflowReason::Provider => "provider",
        }
    }

    /// The human-readable detail for this overflow reason.
    #[must_use]
    pub(crate) const fn detail(self) -> &'static str {
        match self {
            OverflowReason::Precheck => {
                "the request precheck overflowed the model's context window"
            }
            OverflowReason::Provider => {
                "the provider rejected the request as exceeding the model's context window"
            }
        }
    }
}

impl std::fmt::Display for OverflowReason {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.detail())
    }
}

/// An overflow tag's description, or any other reason as given.
#[must_use]
pub(crate) fn exhaustion_detail(reason: &str) -> &str {
    match OverflowReason::from_tag(reason) {
        Some(overflow) => overflow.detail(),
        None => reason,
    }
}

/// The tokens the precheck keeps free in the window for the model's reply.
///
/// This is the binding's `max_tokens` when it sets one, otherwise one
/// eighth of the window capped at 8,192 tokens. Either way it never
/// exceeds half the window: nothing checks `max_tokens` against the
/// window, so without the cap a `max_tokens` at or above the window would
/// refuse every request, an empty one included. The provider's own
/// overflow reply is the backstop for a request the cap lets through.
#[must_use]
pub fn output_reserve(context: NonZeroU32, max_tokens: Option<NonZeroU32>) -> u32 {
    binding_output_reserve(context, max_tokens, None)
}

/// The tokens kept free in `context` for the model's reply when the catalog's
/// `max_output` limit is also known.
///
/// When `max_tokens` is set on the binding, it is clamped to `max_output`
/// when `max_output` is present. When `max_tokens` is absent and `max_output`
/// is present, the reserve is `max_output` capped at `20,000` tokens (and at
/// `max(window / 4, 8_192)`). In every case the reserve never exceeds half
/// the window.
#[must_use]
pub fn binding_output_reserve(
    context: NonZeroU32,
    max_tokens: Option<NonZeroU32>,
    max_output: Option<NonZeroU32>,
) -> u32 {
    let window = context.get();
    let wanted = match (max_tokens, max_output) {
        (Some(cap), Some(limit)) => cap.get().min(limit.get()),
        (Some(cap), None) => cap.get(),
        (None, Some(limit)) => limit
            .get()
            .min((window / 4).max(DEFAULT_RESERVE_CAP))
            .min(MAX_OUTPUT_RESERVE_CAP),
        (None, None) => (window / 8).min(DEFAULT_RESERVE_CAP),
    };
    wanted.min(window / 2)
}

/// Context-window tier for selecting compaction parameters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WindowTier {
    /// Small context windows (`<= 32,768` tokens).
    Small,
    /// Large context windows (`> 32,768` tokens) or bindings without a window.
    Large,
}

/// Token budget parameters derived from the active model binding.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct CompactionBudget {
    /// The model's context window in tokens, when known.
    pub(crate) context: Option<NonZeroU32>,
    /// Tokens reserved for the model's output reply.
    pub(crate) reserve: u32,
}

impl CompactionBudget {
    /// Builds a budget from an optional `context` window and output `reserve`.
    #[must_use]
    pub(crate) const fn new(context: Option<NonZeroU32>, reserve: u32) -> Self {
        Self { context, reserve }
    }

    /// Resolves a compaction budget from an optional [`ModelBinding`].
    #[must_use]
    pub(crate) fn from_binding(binding: Option<&ModelBinding>) -> Self {
        let Some(binding) = binding else {
            return Self::default();
        };
        let Some(context) = binding.context() else {
            return Self::default();
        };
        let reserve = binding_output_reserve(
            context,
            binding.invocation().max_tokens,
            binding.max_output(),
        );
        Self {
            context: Some(context),
            reserve,
        }
    }

    /// The usable input token capacity (`context - reserve`), when `context`
    /// is known.
    #[must_use]
    pub(crate) fn usable_input(self) -> Option<u64> {
        self.context
            .map(|ctx| u64::from(ctx.get()).saturating_sub(u64::from(self.reserve)))
    }

    /// Returns the window tier (`Small` for `<= 32,768` tokens, `Large`
    /// otherwise).
    #[must_use]
    pub(crate) const fn tier(self) -> WindowTier {
        match self.context {
            Some(ctx) if ctx.get() <= SMALL_WINDOW_MAX_TOKENS => WindowTier::Small,
            _ => WindowTier::Large,
        }
    }

    /// How many recent tool-call batches deterministic pruning and mid-turn
    /// cutting leave untouched.
    #[must_use]
    pub(crate) const fn keep_recent_batches(self) -> usize {
        match self.tier() {
            WindowTier::Small => 2,
            WindowTier::Large => 5,
        }
    }
}

/// What a served round taught the precheck about its conversation: the
/// projected messages the round sent, and the tokens the provider counted
/// for them plus the reply.
#[derive(Debug, Clone)]
pub struct UsageAnchor {
    prefix: Vec<Message>,
    tokens: u64,
}

impl UsageAnchor {
    /// Anchors on `sent`, every original output item, and the `usage` the provider
    /// reported for that round.
    #[must_use]
    pub fn new(mut sent: Vec<Message>, reply: &[Message], usage: &Usage) -> UsageAnchor {
        let replayed_reasoning = reply
            .iter()
            .flat_map(|item| &item.blocks)
            .any(|block| matches!(block.kind, BlockKind::Reasoning { .. }));
        let mut completion = u64::from(usage.completion_tokens);
        if !replayed_reasoning {
            completion = completion.saturating_sub(u64::from(usage.reasoning_tokens.unwrap_or(0)));
        }
        let tokens = u64::from(usage.prompt_tokens) + completion;
        sent.extend_from_slice(reply);
        UsageAnchor {
            prefix: sent,
            tokens,
        }
    }

    /// The anchored token count: the request's prompt plus its reply.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn tokens(&self) -> u64 {
        self.tokens
    }

    /// The request's token count measured from this anchor, or `None` when
    /// the request does not extend the sent messages with the exact anchored
    /// assistant reply.
    fn count(&self, messages: &[Message]) -> Option<u64> {
        let suffix = messages.strip_prefix(self.prefix.as_slice())?;
        Some(self.tokens + estimate_tokens(suffix))
    }
}

/// The pre-dispatch context precheck: count the request's prompt tokens
/// from the projected wire messages and refuse the dispatch when the count
/// plus the `reserve` kept for the reply exceeds the model's context
/// window. A count plus reserve equal to the window passes.
///
/// # Errors
/// Returns [`OverflowReason::Precheck`] when the count plus the reserve
/// exceeds the window.
pub fn precheck(
    messages: &[Message],
    context: NonZeroU32,
    reserve: u32,
    anchor: Option<&UsageAnchor>,
) -> std::result::Result<(), OverflowReason> {
    let count = anchor
        .and_then(|anchor| anchor.count(messages))
        .unwrap_or_else(|| estimate_tokens(messages));
    if count.saturating_add(u64::from(reserve)) > u64::from(context.get()) {
        return Err(OverflowReason::Precheck);
    }
    Ok(())
}

/// Checks whether a request that passed [`precheck`] has crossed the soft
/// `85%` threshold of usable input (`context - reserve`) and holds
/// compactable history (either a deterministic `CompactionPlan::Rewrite` or
/// at least `512` estimated tokens of summarizable records).
#[must_use]
pub fn near_limit(
    list: &MessageList,
    messages: &[Message],
    context: NonZeroU32,
    reserve: u32,
    anchor: Option<&UsageAnchor>,
) -> bool {
    near_limit_records(&list.records_shared(), messages, context, reserve, anchor)
}

#[must_use]
pub(crate) fn near_limit_records(
    records: &[Arc<MessageRecord>],
    messages: &[Message],
    context: NonZeroU32,
    reserve: u32,
    anchor: Option<&UsageAnchor>,
) -> bool {
    let usable = u64::from(context.get()).saturating_sub(u64::from(reserve));
    let count = anchor
        .and_then(|anchor| anchor.count(messages))
        .unwrap_or_else(|| estimate_tokens(messages));
    if count.saturating_mul(100) <= usable.saturating_mul(NEAR_LIMIT_PERCENT) {
        return false;
    }
    let budget = CompactionBudget::new(Some(context), reserve);
    match plan_compaction_with_budget(records, budget) {
        CompactionPlan::Unchanged => false,
        CompactionPlan::Rewrite(_) => true,
        CompactionPlan::Summarize(plan) => {
            plan.summarizable_tokens >= MIN_PROACTIVE_SUMMARIZE_TOKENS
        }
    }
}

/// The request's estimated prompt tokens: text characters over
/// [`CHARS_PER_TOKEN`], plus per-message framing overhead. A compaction
/// after an overflow must bring this below the estimate it started from.
#[must_use]
pub(crate) fn estimate_tokens(messages: &[Message]) -> u64 {
    let chars: u64 = messages.iter().map(message_chars).sum();
    chars / CHARS_PER_TOKEN + MESSAGE_OVERHEAD_TOKENS * messages.len() as u64
}

/// Estimates the projected token count of `records` via [`project_messages`],
/// falling back to a direct record character sum when projection fails.
#[must_use]
pub(crate) fn estimate_records_tokens(records: &[Arc<MessageRecord>]) -> u64 {
    if let Ok(projected) = project_messages(records) {
        return estimate_tokens(&projected);
    }
    let chars: u64 = records.iter().map(|record| record_chars(record)).sum();
    chars / CHARS_PER_TOKEN + MESSAGE_OVERHEAD_TOKENS * records.len() as u64
}

/// Counting sink for estimating serialized JSON byte length without allocating
/// an intermediate `String`.
pub(crate) struct ByteCounter(pub(crate) u64);

impl io::Write for ByteCounter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0 += buf.len() as u64;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Count visible and reasoning text, tool payloads and private replay
/// data. Image and document token costs are provider dependent.
fn message_chars(message: &Message) -> u64 {
    let mut counter = ByteCounter(0);
    if let Some(data) = &message.replay {
        let _ = serde_json::to_writer(&mut counter, data);
    }
    for block in &message.blocks {
        if let Some(data) = &block.replay {
            let _ = serde_json::to_writer(&mut counter, data);
        }
        match &block.kind {
            BlockKind::Text { text, .. }
            | BlockKind::Refusal { text }
            | BlockKind::Reasoning { text: Some(text) } => counter.0 += text.len() as u64,
            BlockKind::ToolResult(result) => {
                for part in &result.content {
                    if let ResultPart::Text { text } = part {
                        counter.0 += text.len() as u64;
                    }
                }
            }
            BlockKind::ToolCall(_) | BlockKind::Opaque(_) => {
                let _ = serde_json::to_writer(&mut counter, &block.kind);
            }
            BlockKind::Reasoning { text: None } | BlockKind::Image(_) | BlockKind::Document(_) => {}
        }
    }
    counter.0
}

/// One [`MessageRecord`]'s estimated character weight.
pub(crate) fn record_chars(record: &MessageRecord) -> u64 {
    if !record.output.is_empty() {
        return record.output.iter().map(message_chars).sum();
    }
    let content = match &record.content {
        MessageContent::Text(text) => text.len() as u64,
        MessageContent::Parts(parts) => parts
            .iter()
            .filter_map(|part| match part {
                ContentPart::Text(text) => Some(text.len() as u64),
                ContentPart::ImageUrl(_) => None,
            })
            .sum(),
    };
    let calls = if record.tool_calls.is_empty() {
        0
    } else {
        let mut counter = ByteCounter(0);
        for call in &record.tool_calls {
            let _ = serde_json::to_writer(&mut counter, &call.arguments);
            counter.0 += (call.id.len() + call.name.len() + 45) as u64;
        }
        counter.0
    };
    content + calls
}

/// What the built-in compactor plans for a `MessageList`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CompactionPlan {
    /// Nothing can be discarded, pruned, or summarized.
    Unchanged,
    /// Deterministic pruning (`discard` removal, completed tool-argument
    /// elision, or old tool-output clipping) shortened the conversation
    /// without needing an `infer` summarization round.
    Rewrite(Vec<Arc<MessageRecord>>),
    /// Older records need summarization through an `infer` round.
    Summarize(SummaryPlan),
}

/// A planned summarization round and the records that surround the summary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SummaryPlan {
    /// The prompt text to send to `infer`.
    pub(crate) prompt: String,
    /// Estimated token weight of the records summarized by this plan.
    pub(crate) summarizable_tokens: u64,
    /// Leading `Role::System` records kept at the start of the list.
    leading_system: Vec<Arc<MessageRecord>>,
    /// Records in the compaction window marked `meta.compact = "pin"`,
    /// preserved in order immediately after the summary record.
    pinned: Vec<Arc<MessageRecord>>,
    /// The recent turns kept intact at the tail of the list.
    tail: Vec<Arc<MessageRecord>>,
}

impl SummaryPlan {
    /// Sanitizes `summary` (stripping `<think>` and `<analysis>` blocks) and
    /// assembles the compacted record list, returning `None` when nothing
    /// non-blank remains after sanitization.
    #[must_use]
    pub(crate) fn try_into_records(self, summary: &str) -> Option<Vec<Arc<MessageRecord>>> {
        let cleaned = prompt::sanitize_summary(summary)?;
        Some(self.build_records(&cleaned))
    }

    /// Assembles the compacted record list with `summary` (used directly in
    /// unit tests after sanitization).
    #[cfg(test)]
    #[must_use]
    pub(crate) fn into_records(self, summary: &str) -> Vec<Arc<MessageRecord>> {
        let cleaned = prompt::sanitize_summary(summary).unwrap_or_else(|| summary.to_owned());
        self.build_records(&cleaned)
    }

    fn build_records(self, summary: &str) -> Vec<Arc<MessageRecord>> {
        let mut out =
            Vec::with_capacity(self.leading_system.len() + 1 + self.pinned.len() + self.tail.len());
        out.extend(self.leading_system);
        out.push(Arc::new(MessageRecord {
            role: Role::User,
            content: MessageContent::Text(format!("{SUMMARY_RECORD_PREFIX}{summary}")),
            tool_calls: Vec::new(),
            tool_call_id: None,
            meta: Some(json!({ "summary": true })),
            output: Vec::new(),
            is_error: false,
        }));
        out.extend(self.pinned);
        out.extend(self.tail);
        out
    }
}

/// Plans one compaction pass over `records` with the default budget.
#[cfg(test)]
#[must_use]
pub(crate) fn plan_compaction(records: &[Arc<MessageRecord>]) -> CompactionPlan {
    plan_compaction_with_budget(records, CompactionBudget::default())
}

/// Plans one compaction pass over `records` under `budget`.
///
/// Climbs the deterministic pruning ladder first (`prune_discard`, then
/// `elide_completed_tool_args`, then `clip_old_tool_outputs`). Returns
/// [`CompactionPlan::Rewrite`] without an `infer` round whenever a step
/// reduces the projected token estimate and either leaves no summarizable
/// records before the kept tail or frees at least `15%` of `usable_input`
/// while bringing estimated tokens to or below `75%` of `usable_input`.
/// Otherwise dispatches [`compact_small_window`] or [`compact_large_window`].
#[must_use]
pub(crate) fn plan_compaction_with_budget(
    records: &[Arc<MessageRecord>],
    budget: CompactionBudget,
) -> CompactionPlan {
    let before_tokens = estimate_records_tokens(records);
    let (leading_system, body) = split_leading_system(records);

    let after_discard = prune_discard(body);
    let mut units = group_units(&after_discard);
    if units.len() < group_units(body).len() {
        let candidate = combine_records(&leading_system, &after_discard);
        if rewrite_suffices(&candidate, before_tokens, budget) {
            return CompactionPlan::Rewrite(candidate);
        }
    }

    let keep_batches = budget.keep_recent_batches();
    let (elided_units, args_elided) = elide_completed_tool_args(&units, keep_batches);
    if args_elided {
        units = elided_units;
        let flat = flatten_units(units.clone());
        let candidate = combine_records(&leading_system, &flat);
        if rewrite_suffices(&candidate, before_tokens, budget) {
            return CompactionPlan::Rewrite(candidate);
        }
    }

    let (clipped_units, outputs_clipped) = clip_old_tool_outputs(&units, keep_batches);
    if outputs_clipped {
        units = clipped_units;
        let flat = flatten_units(units.clone());
        let candidate = combine_records(&leading_system, &flat);
        if rewrite_suffices(&candidate, before_tokens, budget) {
            return CompactionPlan::Rewrite(candidate);
        }
    }

    match budget.tier() {
        WindowTier::Small => compact_small_window(leading_system, units, before_tokens, budget),
        WindowTier::Large => compact_large_window(leading_system, units, before_tokens, budget),
    }
}

/// Compaction driver for small context windows (`<= 32,768` tokens).
///
/// Uses a `20%` kept-recent token budget, `2` kept tool batches for mid-turn
/// cuts, standing-instruction carry-forward, a window-scaled summary prompt
/// budget, and [`prompt::SummaryProfile::Compact`].
#[must_use]
pub(crate) fn compact_small_window(
    leading_system: Vec<Arc<MessageRecord>>,
    units: Vec<RecordUnit>,
    before_tokens: u64,
    budget: CompactionBudget,
) -> CompactionPlan {
    let keep_recent_tokens = budget.usable_input().map(|usable| (usable / 5).max(256));
    let cut_unit = prompt::select_cut_point(
        &units,
        budget,
        keep_recent_tokens,
        budget.keep_recent_batches(),
    );
    let partitioned = prompt::partition_window(&units[..cut_unit]);
    if partitioned.summarizable.is_empty() {
        let flat = flatten_units(units);
        let candidate = combine_records(&leading_system, &flat);
        if estimate_records_tokens(&candidate) < before_tokens {
            return CompactionPlan::Rewrite(candidate);
        }
        return CompactionPlan::Unchanged;
    }

    let tail = flatten_units(units[cut_unit..].iter().cloned());
    if is_tail_futile(&leading_system, &partitioned.pinned, &tail, budget) {
        return CompactionPlan::Unchanged;
    }

    let summarizable_tokens: u64 = partitioned
        .summarizable
        .iter()
        .map(RecordUnit::estimate_tokens)
        .sum();
    let standing = prompt::extract_standing_instructions(&partitioned.summarizable, 600);
    let prompt_budget = prompt::summary_prompt_budget(budget);
    let prompt = prompt::build_handover_prompt(
        &partitioned.summarizable,
        prompt_budget,
        Some(prompt::SummaryProfile::Compact),
        partitioned.previous_summary.as_deref(),
        standing.as_deref(),
        None,
    );
    CompactionPlan::Summarize(SummaryPlan {
        prompt,
        summarizable_tokens,
        leading_system,
        pinned: partitioned.pinned,
        tail,
    })
}

/// Compaction driver for large context windows (`> 32,768` tokens) or
/// bindings without a window.
///
/// Uses a `min(25% of usable_input, 20,000)` kept-recent token budget, `5`
/// kept tool batches for mid-turn cuts, cumulative `<file_activity>`
/// extraction, and [`prompt::SummaryProfile::Detailed`].
#[must_use]
pub(crate) fn compact_large_window(
    leading_system: Vec<Arc<MessageRecord>>,
    units: Vec<RecordUnit>,
    before_tokens: u64,
    budget: CompactionBudget,
) -> CompactionPlan {
    let keep_recent_tokens = budget
        .usable_input()
        .map(|usable| (usable / 4).min(LARGE_KEEP_RECENT_CAP));
    let cut_unit = prompt::select_cut_point(
        &units,
        budget,
        keep_recent_tokens,
        budget.keep_recent_batches(),
    );
    let partitioned = prompt::partition_window(&units[..cut_unit]);
    if partitioned.summarizable.is_empty() {
        let flat = flatten_units(units);
        let candidate = combine_records(&leading_system, &flat);
        if estimate_records_tokens(&candidate) < before_tokens {
            return CompactionPlan::Rewrite(candidate);
        }
        return CompactionPlan::Unchanged;
    }

    let tail = flatten_units(units[cut_unit..].iter().cloned());
    if is_tail_futile(&leading_system, &partitioned.pinned, &tail, budget) {
        return CompactionPlan::Unchanged;
    }

    let summarizable_tokens: u64 = partitioned
        .summarizable
        .iter()
        .map(RecordUnit::estimate_tokens)
        .sum();
    let files = prompt::extract_file_activity(&partitioned.summarizable);
    let prompt_budget = prompt::summary_prompt_budget(budget);
    let profile = budget.context.map(|_| prompt::SummaryProfile::Detailed);
    let prompt = prompt::build_handover_prompt(
        &partitioned.summarizable,
        prompt_budget,
        profile,
        partitioned.previous_summary.as_deref(),
        None,
        files.as_deref(),
    );
    CompactionPlan::Summarize(SummaryPlan {
        prompt,
        summarizable_tokens,
        leading_system,
        pinned: partitioned.pinned,
        tail,
    })
}

/// Checks whether the non-summarizable records (`leading_system + pinned +
/// tail`) alone exceed `usable_input`, making an `infer` summary futile.
fn is_tail_futile(
    leading_system: &[Arc<MessageRecord>],
    pinned: &[Arc<MessageRecord>],
    tail: &[Arc<MessageRecord>],
    budget: CompactionBudget,
) -> bool {
    let Some(usable) = budget.usable_input() else {
        return false;
    };
    let mut fixed = Vec::with_capacity(leading_system.len() + pinned.len() + tail.len());
    fixed.extend(leading_system.iter().map(Arc::clone));
    fixed.extend(pinned.iter().map(Arc::clone));
    fixed.extend(tail.iter().map(Arc::clone));
    estimate_records_tokens(&fixed) > usable
}

/// Combines `leading_system` and `body` into a single record vector.
fn combine_records(
    leading_system: &[Arc<MessageRecord>],
    body: &[Arc<MessageRecord>],
) -> Vec<Arc<MessageRecord>> {
    let mut out = Vec::with_capacity(leading_system.len() + body.len());
    out.extend(leading_system.iter().map(Arc::clone));
    out.extend(body.iter().map(Arc::clone));
    out
}

/// Whether `candidate` shrinks `before_tokens` enough to return
/// [`CompactionPlan::Rewrite`] without an `infer` round: only when
/// `usable_input` is known and `candidate` freed at least `15%` of
/// `usable_input` while landing at or below `75%` of `usable_input`.
fn rewrite_suffices(
    candidate: &[Arc<MessageRecord>],
    before_tokens: u64,
    budget: CompactionBudget,
) -> bool {
    let after_tokens = estimate_records_tokens(candidate);
    if after_tokens >= before_tokens {
        return false;
    }
    let Some(usable) = budget.usable_input() else {
        return false;
    };
    let target = usable.saturating_mul(REWRITE_TARGET_PERCENT) / 100;
    let min_savings = (usable.saturating_mul(REWRITE_MIN_SAVINGS_PERCENT) / 100).max(64);
    after_tokens <= target && before_tokens.saturating_sub(after_tokens) >= min_savings
}

#[cfg(test)]
#[path = "compactors-tests.rs"]
mod tests;
