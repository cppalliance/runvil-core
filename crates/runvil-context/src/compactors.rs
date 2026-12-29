//! Context admission, usage anchoring and automatic compaction.

mod prompt;
mod prune;

use crate::projection::{Group, visit_records};
use crate::{InferenceResponse, Projection, Record, SharedItem, TokenBudget};
use runvil_types::{BlockContent, MessageBlock, ModelId, TokenUsage, ToolReplyPart};
use std::io;
use std::sync::Arc;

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
    RecordUnit, clip_old_tool_outputs, elide_completed_tool_args, flatten_units,
    split_leading_system,
};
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
/// early admission check triggers an `infer` summary.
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
    pub const fn tag(self) -> &'static str {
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
pub fn exhaustion_detail(reason: &str) -> &str {
    match OverflowReason::from_tag(reason) {
        Some(overflow) => overflow.detail(),
        None => reason,
    }
}

/// Context-window tier for selecting compaction parameters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WindowTier {
    /// Small context windows (`<= 32,768` tokens).
    Small,
    /// Large context windows (`> 32,768` tokens) or bindings without a window.
    Large,
}

impl TokenBudget {
    /// The usable input token capacity, when known.
    #[must_use]
    pub(crate) fn usable_input(self) -> Option<u64> {
        self.input_limit().map(u64::from)
    }

    /// Returns the window tier (`Small` for `<= 32,768` tokens, `Large`
    /// otherwise).
    #[must_use]
    pub(crate) const fn tier(self) -> WindowTier {
        match self.input_limit() {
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
    deployment: ModelId,
    sent: Projection,
    reply: Arc<[SharedItem]>,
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
    pub fn new(
        deployment: &ModelId,
        sent: Projection,
        reply: &[SharedItem],
        usage: &TokenUsage,
    ) -> UsageAnchor {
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
        UsageAnchor {
            deployment: deployment.clone(),
            sent,
            reply: Arc::from(reply),
            tokens,
        }
    }

    /// The anchored token count: the request's prompt plus its reply.
    #[must_use]
    pub fn tokens(&self) -> u64 {
        self.tokens
    }

    /// The request's token count measured from this anchor, or `None` when
    /// the request does not extend the sent messages with the exact anchored
    /// assistant reply.
    fn count(&self, deployment: &ModelId, messages: &[SharedItem]) -> Option<u64> {
        #[cfg(test)]
        ANCHOR_CHECKS.set(ANCHOR_CHECKS.get() + 1);
        if deployment != &self.deployment {
            return None;
        }
        let suffix = messages
            .strip_prefix(self.sent.as_ref())?
            .strip_prefix(self.reply.as_ref())?;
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

impl Projection {
    /// Estimates the complete input, ignoring any previous usage.
    #[must_use]
    pub fn estimate_tokens(&self) -> u64 {
        self.source
            .as_ref()
            .map_or_else(|| estimate_tokens(self), |source| source.estimate(self))
    }

    /// Shares this request and the original output when usage was reported.
    #[must_use]
    pub fn anchor(
        &self,
        deployment: &ModelId,
        response: &InferenceResponse,
    ) -> Option<UsageAnchor> {
        Some(UsageAnchor::new(
            deployment,
            self.clone(),
            response.output(),
            response.usage()?,
        ))
    }

    fn measured(&self, deployment: &ModelId, anchor: Option<&UsageAnchor>) -> u64 {
        anchor
            .and_then(|anchor| anchor.count(deployment, self))
            .unwrap_or_else(|| self.estimate_tokens())
    }

    /// Checks the usable allowance, including an exact fit.
    ///
    /// # Errors
    /// Returns [`OverflowReason::Precheck`] when the input exceeds a known allowance.
    pub fn precheck(
        &self,
        deployment: &ModelId,
        budget: TokenBudget,
        anchor: Option<&UsageAnchor>,
    ) -> Result<(), OverflowReason> {
        if budget
            .input_limit()
            .is_some_and(|limit| self.measured(deployment, anchor) > u64::from(limit))
        {
            return Err(OverflowReason::Precheck);
        }
        Ok(())
    }

    /// Checks both thresholds with one measurement. The soft gate requires
    /// a deterministic rewrite or at least 512 summarizable tokens.
    #[must_use]
    pub fn admission(
        &self,
        deployment: &ModelId,
        budget: TokenBudget,
        anchor: Option<&UsageAnchor>,
    ) -> ContextAdmission {
        let Some(limit) = budget.usable_input() else {
            return ContextAdmission::Fit;
        };
        let count = self.measured(deployment, anchor);
        if count > limit {
            return ContextAdmission::Hard;
        }
        if count.saturating_mul(100) <= limit * NEAR_LIMIT_PERCENT {
            return ContextAdmission::Fit;
        }
        match self.compact(budget) {
            Compaction::Rewrite(_) => ContextAdmission::Soft,
            Compaction::Summarize(plan)
                if plan.summary.summarizable_tokens >= MIN_PROACTIVE_SUMMARIZE_TOKENS =>
            {
                ContextAdmission::Soft
            }
            _ => ContextAdmission::Fit,
        }
    }

    /// Plans one pass without editing the source. Reuses the soft gate's
    /// plan when the same snapshot and allowance reach the loop. Only
    /// projections from [`crate::Conversation::project`] have a rewritable
    /// source. Standalone wire items return [`Compaction::Unchanged`].
    #[must_use]
    pub fn compact(&self, budget: TokenBudget) -> Compaction {
        let Some(source) = self.source.as_ref() else {
            return Compaction::Unchanged;
        };
        let plan = source.plan(budget.input_limit(), || {
            plan_measured(source.records(), budget, self.estimate_tokens())
        });
        match plan {
            Plan::Unchanged => Compaction::Unchanged,
            Plan::Rewrite(records) => Compaction::Rewrite(Rewrite {
                source: source.records.clone(),
                records,
            }),
            Plan::Summarize(summary) => Compaction::Summarize(SummaryPlan {
                source: source.records.clone(),
                summary,
            }),
        }
    }
}

/// Estimates input tokens from the messages alone, without reusing any
/// prior deployment's usage. Includes private replay data and framing,
/// while image and document token costs depend on the provider.
#[must_use]
pub fn estimate_tokens(messages: &[SharedItem]) -> u64 {
    let chars: u64 = messages.iter().map(message_chars).sum();
    chars / CHARS_PER_TOKEN + MESSAGE_OVERHEAD_TOKENS * messages.len() as u64
}

/// Count the projected messages without constructing a second conversation.
/// Invalid projection keeps the existing per-record fallback.
#[must_use]
pub(crate) fn estimate_records_tokens(records: &[Record]) -> u64 {
    let mut chars = 0_u64;
    let mut items = 0_u64;
    let result = visit_records(records, 0, |group| {
        items += 1;
        chars += match group {
            Group::Item(item) => message_chars(item),
            Group::Composed { prefix, blocks, .. } => {
                let mut counter = ByteCounter(0);
                for block in &blocks {
                    count_block(&mut counter, block);
                }
                counter.0 + prefix.iter().map(|piece| piece.len() as u64).sum::<u64>()
            }
        };
    });
    if result.is_ok() {
        return chars / CHARS_PER_TOKEN + MESSAGE_OVERHEAD_TOKENS * items;
    }
    // Invalid planning slices still need a size. Dispatch reports the error.
    let chars: u64 = records.iter().map(record_chars).sum();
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
fn message_chars(message: &SharedItem) -> u64 {
    let mut counter = ByteCounter(0);
    if let Some(data) = &message.replay {
        let _ = serde_json::to_writer(&mut counter, data);
    }
    for block in &message.blocks {
        count_block(&mut counter, block);
    }
    counter.0
}

fn count_block(counter: &mut ByteCounter, block: &MessageBlock) {
    if let Some(data) = &block.replay {
        let _ = serde_json::to_writer(&mut *counter, data);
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
            let _ = serde_json::to_writer(counter, &block.kind);
        }
        BlockContent::Reasoning { text: None }
        | BlockContent::Image(_)
        | BlockContent::Document(_) => {}
    }
}

fn record_chars(record: &Record) -> u64 {
    record.items().iter().map(message_chars).sum()
}

/// The next action for one snapshot.
#[derive(Debug)]
pub enum Compaction {
    /// The planner could not reduce this history.
    Unchanged,
    /// Apply a deterministic rewrite without calling a model.
    Rewrite(Rewrite),
    /// Ask a model for a summary and finish the plan with its reply.
    Summarize(SummaryPlan),
}

/// Replacement records tied to their source by snapshot identity.
#[derive(Debug)]
pub struct Rewrite {
    pub(crate) source: Arc<Vec<Record>>,
    pub(crate) records: Arc<Vec<Record>>,
}

/// A summary request and the exact snapshot it was prepared for.
#[derive(Debug)]
pub struct SummaryPlan {
    source: Arc<Vec<Record>>,
    summary: Arc<Summary>,
}

/// The summary contained only whitespace or hidden reasoning.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidSummary;

impl std::fmt::Display for InvalidSummary {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("summary requires visible text")
    }
}

impl std::error::Error for InvalidSummary {}

impl SummaryPlan {
    /// The bounded prompt to send to summary inference.
    #[must_use]
    pub fn prompt(&self) -> &str {
        &self.summary.prompt
    }

    /// Prepares the splice after removing reasoning tags.
    ///
    /// # Errors
    /// Rejects a blank summary, leaving the source conversation intact.
    pub fn finish(self, summary: &str) -> Result<Rewrite, InvalidSummary> {
        let cleaned = prompt::sanitize_summary(summary).ok_or(InvalidSummary)?;
        Ok(Rewrite {
            source: self.source,
            records: Arc::new(self.summary.build_records(&cleaned)),
        })
    }
}

// Cache the bounded plan independently of the source root, so the cache
// cannot retain its owner after all snapshots have been dropped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Plan {
    Unchanged,
    Rewrite(Arc<Vec<Record>>),
    Summarize(Arc<Summary>),
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Summary {
    prompt: String,
    summarizable_tokens: u64,
    leading_system: Vec<Record>,
    tail: Vec<Record>,
}

impl Summary {
    fn build_records(&self, summary: &str) -> Vec<Record> {
        let mut out = Vec::with_capacity(self.leading_system.len() + 1 + self.tail.len());
        out.extend_from_slice(&self.leading_system);
        out.push(Record::summary(format!("{SUMMARY_RECORD_PREFIX}{summary}")));
        out.extend_from_slice(&self.tail);
        out
    }
}

/// Plans one compaction pass over `records` with the default budget.
#[cfg(test)]
#[must_use]
pub(crate) fn plan_compaction(records: &[Record]) -> Plan {
    plan_compaction_with_budget(records, TokenBudget::from_input_limit(None))
}

#[cfg(test)]
fn plan_compaction_with_budget(records: &[Record], budget: TokenBudget) -> Plan {
    plan_measured(records, budget, estimate_records_tokens(records))
}

/// Plans one compaction pass over `records` under `budget`.
///
/// Climbs the deterministic pruning ladder first (
/// `elide_completed_tool_args`, then `clip_old_tool_outputs`). Returns
/// [`Plan::Rewrite`] without an `infer` round whenever a step
/// reduces the projected token estimate and either leaves no summarizable
/// records before the kept tail or frees at least `15%` of `usable_input`
/// while bringing estimated tokens to or below `75%` of `usable_input`.
/// Otherwise dispatches [`compact_small_window`] or [`compact_large_window`].
#[must_use]
fn plan_measured(records: &[Record], budget: TokenBudget, before_tokens: u64) -> Plan {
    let (leading_system, body) = split_leading_system(records);

    let mut units = prune::group_units(body);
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
            .then_some(Plan::Rewrite(Arc::new(candidate)))
    };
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
    leading_system: Vec<Record>,
    units: Vec<RecordUnit>,
    before_tokens: u64,
    budget: TokenBudget,
) -> Plan {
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
            return Plan::Rewrite(Arc::new(candidate));
        }
        return Plan::Unchanged;
    }

    let tail = flatten_units(units[cut_unit..].iter().cloned());
    if is_tail_futile(&leading_system, &tail, budget) {
        return Plan::Unchanged;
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
        return Plan::Unchanged;
    };
    Plan::Summarize(Arc::new(Summary {
        prompt,
        summarizable_tokens,
        leading_system,
        tail,
    }))
}

/// Compaction driver for large context windows (`> 32,768` tokens) or
/// bindings without a window.
///
/// Uses a `min(25% of usable_input, 20,000)` kept-recent token budget, `5`
/// kept tool batches for mid-turn cuts, cumulative `<file_activity>`
/// extraction, and [`prompt::SummaryProfile::Detailed`].
#[must_use]
pub(crate) fn compact_large_window(
    leading_system: Vec<Record>,
    units: Vec<RecordUnit>,
    before_tokens: u64,
    budget: TokenBudget,
) -> Plan {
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
            return Plan::Rewrite(Arc::new(candidate));
        }
        return Plan::Unchanged;
    }

    let tail = flatten_units(units[cut_unit..].iter().cloned());
    if is_tail_futile(&leading_system, &tail, budget) {
        return Plan::Unchanged;
    }

    let summarizable_tokens: u64 = partitioned
        .summarizable
        .iter()
        .map(RecordUnit::estimate_tokens)
        .sum();
    let files = prompt::extract_file_activity(&partitioned.summarizable);
    let prompt_budget = prompt::summary_prompt_budget(budget);
    let profile = budget
        .input_limit()
        .map(|_| prompt::SummaryProfile::Detailed);
    let Some(prompt) = prompt::build_handover_prompt(
        &partitioned.summarizable,
        prompt_budget,
        profile,
        partitioned.previous_summary.as_deref(),
        None,
        files.as_deref(),
    ) else {
        return Plan::Unchanged;
    };
    Plan::Summarize(Arc::new(Summary {
        prompt,
        summarizable_tokens,
        leading_system,
        tail,
    }))
}

/// Checks whether the non-summarizable records (`leading_system +
/// tail`) alone exceed `usable_input`, making an `infer` summary futile.
fn is_tail_futile(leading_system: &[Record], tail: &[Record], budget: TokenBudget) -> bool {
    let Some(usable) = budget.usable_input() else {
        return false;
    };
    estimate_records_tokens(&combine_records(leading_system, tail)) > usable
}

/// Combines `leading_system` and `body` into a single record vector.
fn combine_records(leading_system: &[Record], body: &[Record]) -> Vec<Record> {
    let mut out = Vec::with_capacity(leading_system.len() + body.len());
    out.extend_from_slice(leading_system);
    out.extend_from_slice(body);
    out
}

/// Whether `candidate` shrinks `before_tokens` enough to return
/// [`Plan::Rewrite`] without an `infer` round: only when
/// `usable_input` is known and `candidate` freed at least `15%` of
/// `usable_input` while landing at or below `75%` of `usable_input`.
fn rewrite_suffices(candidate: &[Record], before_tokens: u64, usable: u64) -> bool {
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
