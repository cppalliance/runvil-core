//! Context-window precheck, usage anchoring, and the built-in Rust
//! conversation compactor.
//!
//! A model request can trigger compaction before dispatch (when
//! [`context_admission`] calls for it) or after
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

use runvil_types::{
    BlockContent, Message, MessageRole, ModelBinding, ModelDescriptor, TokenUsage, ToolExecutor,
    ToolReplyPart,
};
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
    group_units,
};
pub(crate) use self::prune::{
    RecordUnit, clip_old_tool_outputs, elide_completed_tool_args, flatten_units, prune_discard,
    split_leading_system,
};
use crate::messages::MessageList;
use crate::projection::{Turn, turns};
use crate::protocol::{ContentPart, MessageContent, MessageRecord, ToolCallRecord};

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

/// Input allowances at or below this token count use the small-window tier.
const SMALL_WINDOW_MAX_TOKENS: u32 = 32_768;

/// Soft proactive compaction threshold as a percentage of usable input.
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

/// The reply reserve for this deployment, estimated only when the provider
/// chooses the output cap. Use [`ModelDescriptor::input_limit`] for the precheck.
#[must_use]
pub fn output_reserve(info: &ModelDescriptor, max_tokens: Option<NonZeroU32>) -> u32 {
    info.output_reserve(max_tokens)
}

/// The reply reserve for the selected handle.
#[must_use]
pub fn binding_output_reserve(binding: &ModelBinding) -> u32 {
    output_reserve(&binding.render_info(), binding.invocation().max_tokens)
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
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CompactionBudget {
    /// Net of any shared reply reserve and separate input cap.
    input_limit: Option<u32>,
}

impl CompactionBudget {
    /// Builds a budget from the deployment's usable input allowance.
    #[must_use]
    pub(crate) const fn new(input_limit: Option<u32>) -> Self {
        Self { input_limit }
    }

    /// Resolves a compaction budget from an optional [`ModelBinding`].
    #[must_use]
    pub(crate) fn from_binding(binding: Option<&ModelBinding>) -> Self {
        Self::new(binding.and_then(|model| {
            model
                .render_info()
                .input_limit(model.invocation().max_tokens)
        }))
    }

    /// The usable input token capacity, when known.
    #[must_use]
    pub(crate) fn usable_input(self) -> Option<u64> {
        self.input_limit.map(u64::from)
    }

    /// Returns the window tier (`Small` for `<= 32,768` tokens, `Large`
    /// otherwise).
    #[must_use]
    pub(crate) const fn tier(self) -> WindowTier {
        match self.input_limit {
            Some(limit) if limit <= SMALL_WINDOW_MAX_TOKENS => WindowTier::Small,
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

#[cfg(test)]
std::thread_local! {
    static ANCHOR_CHECKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl UsageAnchor {
    /// Anchors on `sent`, every original output item, and the `usage` the provider
    /// reported for that round.
    #[must_use]
    pub fn new(mut sent: Vec<Message>, reply: &[Message], usage: &TokenUsage) -> UsageAnchor {
        let replayed_reasoning = reply
            .iter()
            .flat_map(|item| &item.blocks)
            .any(|block| matches!(block.kind, BlockContent::Reasoning { .. }));
        let mut completion = u64::from(usage.completion_tokens);
        if !replayed_reasoning {
            completion = completion.saturating_sub(u64::from(usage.reasoning_tokens.unwrap_or(0)));
        }
        // Prompt usage already includes cache reads. They save billing or
        // rate-limit capacity, not space in the conversation.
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
        #[cfg(test)]
        ANCHOR_CHECKS.set(ANCHOR_CHECKS.get() + 1);
        let suffix = messages.strip_prefix(self.prefix.as_slice())?;
        Some(self.tokens + estimate_tokens(suffix))
    }
}

/// How the scheduler should treat this round before dispatch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextAdmission {
    /// Send the round.
    Fit,
    /// Compact early without reporting a failed turn.
    Soft,
    /// Report a failed turn and compact before retrying.
    Hard,
}

fn input_tokens(messages: &[Message], anchor: Option<&UsageAnchor>) -> u64 {
    anchor
        .and_then(|anchor| anchor.count(messages))
        .unwrap_or_else(|| estimate_tokens(messages))
}

fn checked_input_tokens(
    messages: &[Message],
    input_limit: u32,
    anchor: Option<&UsageAnchor>,
) -> std::result::Result<u64, OverflowReason> {
    let count = input_tokens(messages, anchor);
    if count > u64::from(input_limit) {
        return Err(OverflowReason::Precheck);
    }
    Ok(count)
}

/// Check both thresholds against the same estimate. Only a request in
/// the soft band needs a snapshot to decide whether compaction can help.
#[must_use]
pub fn context_admission(
    list: &MessageList,
    messages: &[Message],
    input_limit: u32,
    anchor: Option<&UsageAnchor>,
) -> ContextAdmission {
    match checked_input_tokens(messages, input_limit, anchor) {
        Err(_) => ContextAdmission::Hard,
        Ok(count) if should_compact(list, count, input_limit) => ContextAdmission::Soft,
        Ok(_) => ContextAdmission::Fit,
    }
}

/// Check projected messages against [`ModelDescriptor::input_limit`], which
/// already accounts for the reply. An exact fit passes.
///
/// # Errors
/// Returns [`OverflowReason::Precheck`] when the count exceeds the allowance.
pub fn precheck(
    messages: &[Message],
    input_limit: u32,
    anchor: Option<&UsageAnchor>,
) -> std::result::Result<(), OverflowReason> {
    checked_input_tokens(messages, input_limit, anchor).map(|_| ())
}

/// Checks whether a request that passed [`precheck`] has crossed the soft
/// `85%` threshold of usable input and holds
/// compactable history (either a deterministic `CompactionPlan::Rewrite` or
/// at least `512` estimated tokens of summarizable records).
#[must_use]
pub fn near_limit(
    list: &MessageList,
    messages: &[Message],
    input_limit: u32,
    anchor: Option<&UsageAnchor>,
) -> bool {
    should_compact(list, input_tokens(messages, anchor), input_limit)
}

fn should_compact(list: &MessageList, count: u64, input_limit: u32) -> bool {
    if count.saturating_mul(100) <= u64::from(input_limit) * NEAR_LIMIT_PERCENT {
        return false;
    }
    let budget = CompactionBudget::new(Some(input_limit));
    match plan_compaction_with_budget(&list.records_shared(), budget) {
        CompactionPlan::Unchanged => false,
        CompactionPlan::Rewrite(_) => true,
        CompactionPlan::Summarize(plan) => {
            plan.summarizable_tokens >= MIN_PROACTIVE_SUMMARIZE_TOKENS
        }
    }
}

/// Estimates input tokens from the messages alone, without reusing any
/// prior deployment's usage. Includes private replay data and framing,
/// while image and document token costs depend on the provider.
#[must_use]
pub fn estimate_tokens(messages: &[Message]) -> u64 {
    let chars: u64 = messages.iter().map(message_chars).sum();
    chars / CHARS_PER_TOKEN + MESSAGE_OVERHEAD_TOKENS * messages.len() as u64
}

/// Count the projected messages without constructing a second conversation.
/// Invalid projection keeps the existing per-record fallback.
#[must_use]
pub(crate) fn estimate_records_tokens(records: &[Arc<MessageRecord>]) -> u64 {
    projected_tokens(records).unwrap_or_else(|| {
        let chars: u64 = records.iter().map(|record| record_chars(record)).sum();
        chars / CHARS_PER_TOKEN + MESSAGE_OVERHEAD_TOKENS * records.len() as u64
    })
}

fn projected_tokens(records: &[Arc<MessageRecord>]) -> Option<u64> {
    let mut chars = ByteCounter(0);
    let mut count = 0;
    // lint-allow(swallowed-error): estimation falls back to raw sizes, and dispatch reports the validation error
    for turn in turns(records).ok()? {
        match turn {
            Turn::System(system) => {
                for (index, record) in system.iter().enumerate() {
                    if index != 0 {
                        chars.0 += 2;
                    }
                    chars.0 += content_chars(&record.content);
                }
            }
            Turn::Output(record) => {
                count += record.output.len() as u64;
                chars.0 += record.output.iter().map(message_chars).sum::<u64>();
                continue;
            }
            Turn::Reply(record, _) => chars.0 += content_chars(&record.content),
            Turn::Authored {
                first,
                rest,
                separator,
                calls,
            } => {
                let mut text = content_chars(&first.content);
                let mut parts = matches!(first.content, MessageContent::Parts(_));
                for record in rest {
                    let next = content_chars(&record.content);
                    parts |= matches!(record.content, MessageContent::Parts(_));
                    // After the first parts array, separators are blocks in
                    // their own right, including next to empty fragments.
                    if parts || (text != 0 && next != 0) {
                        text += separator.len() as u64;
                    }
                    text += next;
                }
                chars.0 += text;
                for call in calls {
                    if !call.arguments.is_object()
                        || call.id.trim().is_empty()
                        || call.name.trim().is_empty()
                    {
                        return None;
                    }
                    let _ = serde_json::to_writer(
                        &mut chars,
                        &ProjectedCall {
                            kind: "tool_call",
                            call,
                            executor: ToolExecutor::Client,
                        },
                    );
                }
            }
        }
        count += 1;
    }
    Some(chars.0 / CHARS_PER_TOKEN + MESSAGE_OVERHEAD_TOKENS * count)
}

/// Borrow the fields of a client BlockContent::ToolCall for the same
/// serialized length, including JSON escapes in ids and names.
#[derive(serde::Serialize)]
struct ProjectedCall<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    #[serde(flatten)]
    call: &'a ToolCallRecord,
    executor: ToolExecutor,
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
            BlockContent::Text { text, .. }
            | BlockContent::Refusal { text }
            | BlockContent::Reasoning { text: Some(text) } => counter.0 += text.len() as u64,
            BlockContent::ToolReply(result) => {
                for part in &result.content {
                    if let ToolReplyPart::Text { text } = part {
                        counter.0 += text.len() as u64;
                    }
                }
            }
            BlockContent::ToolCall(_) | BlockContent::Opaque(_) => {
                let _ = serde_json::to_writer(&mut counter, &block.kind);
            }
            BlockContent::Reasoning { text: None }
            | BlockContent::Image(_)
            | BlockContent::Document(_) => {}
        }
    }
    counter.0
}

fn content_chars(content: &MessageContent) -> u64 {
    match content {
        MessageContent::Text(text) => text.len() as u64,
        MessageContent::Parts(parts) => parts
            .iter()
            .filter_map(|part| match part {
                ContentPart::Text(text) => Some(text.len() as u64),
                ContentPart::ImageUrl(_) => None,
            })
            .sum(),
    }
}

/// One [`MessageRecord`]'s estimated character weight.
pub(crate) fn record_chars(record: &MessageRecord) -> u64 {
    if !record.output.is_empty() {
        return record.output.iter().map(message_chars).sum();
    }
    let content = content_chars(&record.content);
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
    /// Leading `MessageRole::System` records kept at the start of the list.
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
            role: MessageRole::User,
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

    let (mut units, discarded) = prune::pruned_units(body);
    let keep_batches = budget.keep_recent_batches();
    let rewrite = |units: &[RecordUnit]| {
        let usable = budget.usable_input()?;
        let mut candidate = Vec::with_capacity(
            leading_system.len() + units.iter().map(|unit| unit.records().len()).sum::<usize>(),
        );
        candidate.extend_from_slice(&leading_system);
        for unit in units {
            candidate.extend_from_slice(unit.records());
        }
        rewrite_suffices(&candidate, before_tokens, usable)
            .then_some(CompactionPlan::Rewrite(candidate))
    };
    if discarded && let Some(plan) = rewrite(&units) {
        return plan;
    }
    if elide_completed_tool_args(&mut units, keep_batches)
        && let Some(plan) = rewrite(&units)
    {
        return plan;
    }
    if clip_old_tool_outputs(&mut units, keep_batches)
        && let Some(plan) = rewrite(&units)
    {
        return plan;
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
    let Some(prompt) = prompt::build_handover_prompt(
        &partitioned.summarizable,
        prompt_budget,
        Some(prompt::SummaryProfile::Compact),
        partitioned.previous_summary.as_deref(),
        standing.as_deref(),
        None,
    ) else {
        return CompactionPlan::Unchanged;
    };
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
    let profile = budget.input_limit.map(|_| prompt::SummaryProfile::Detailed);
    let Some(prompt) = prompt::build_handover_prompt(
        &partitioned.summarizable,
        prompt_budget,
        profile,
        partitioned.previous_summary.as_deref(),
        None,
        files.as_deref(),
    ) else {
        return CompactionPlan::Unchanged;
    };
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
fn rewrite_suffices(candidate: &[Arc<MessageRecord>], before_tokens: u64, usable: u64) -> bool {
    let after_tokens = estimate_records_tokens(candidate);
    if after_tokens >= before_tokens {
        return false;
    }
    let target = usable.saturating_mul(REWRITE_TARGET_PERCENT) / 100;
    let min_savings = (usable.saturating_mul(REWRITE_MIN_SAVINGS_PERCENT) / 100).max(64);
    after_tokens <= target && before_tokens.saturating_sub(after_tokens) >= min_savings
}

#[cfg(test)]
#[path = "compactors-tests.rs"]
mod tests;
