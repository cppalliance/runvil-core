//! Token usage, ranked calls and section comparisons for one inspection.
//!
//! ## Invariants
//!
//! - Rank by billed tokens, then total tokens, latency and original record order.
//! - Align by section name and include sections unique to either run.

use std::collections::HashMap;

use runvil_harness::harness::RunId;
use runvil_harness_journal::{CallUsage, RunUsageReport, SectionUsage, TokenTotals};
use serde_json::{Map, Value, json};

use super::InspectReport;

impl InspectReport {
    /// Returns the requested number of costliest calls, or `None` when omitted.
    #[must_use]
    pub fn top_calls(&self) -> Option<Vec<&CallUsage>> {
        let n = self.top?;
        let mut calls: Vec<_> = self.usage.calls.iter().collect();
        let billed = |call: &CallUsage| {
            u64::from(call.uncached_prompt_tokens) + u64::from(call.completion_tokens)
        };
        let total =
            |call: &CallUsage| u64::from(call.prompt_tokens) + u64::from(call.completion_tokens);
        calls.sort_unstable_by(|a, b| {
            billed(b)
                .cmp(&billed(a))
                .then_with(|| total(b).cmp(&total(a)))
                .then_with(|| b.e2e_ms.unwrap_or(0.0).total_cmp(&a.e2e_ms.unwrap_or(0.0)))
                .then_with(|| a.seq.cmp(&b.seq))
        });
        calls.truncate(n);
        Some(calls)
    }

    /// Pairs current and baseline sections in first-seen order. Baseline-only
    /// sections follow the current sections in their original order.
    #[must_use]
    pub fn section_pairs(&self) -> Vec<(&str, Option<&SectionUsage>, Option<&SectionUsage>)> {
        let Some((_, base)) = &self.diff_base else {
            return Vec::new();
        };
        let mut remaining: HashMap<_, _> = base
            .sections
            .iter()
            .map(|sec| (sec.section.as_str(), sec))
            .collect();
        let mut pairs = Vec::with_capacity(self.usage.sections.len());
        for current in &self.usage.sections {
            let name = current.section.as_str();
            pairs.push((name, Some(current), remaining.remove(name)));
        }
        for prior in &base.sections {
            let name = prior.section.as_str();
            if remaining.contains_key(name) {
                pairs.push((name, None, Some(prior)));
            }
        }
        pairs
    }

    pub(super) fn usage_json(&self) -> Value {
        let usage = &self.usage;
        let sections: Vec<_> = usage
            .sections
            .iter()
            .map(|sec| {
                let mut item = totals_json(&sec.usage);
                item["section"] = Value::from(sec.section.as_str());
                item["tasks"] = Value::from(sec.tasks);
                item["spans"] = Value::from(sec.spans);
                item["tool_calls"] = Value::from(sec.tool_calls);
                item
            })
            .collect();
        let mut result = json!({
            "tasks": usage.tasks,
            "tool_calls": usage.tool_calls,
            "replayed_calls": usage.replayed_calls,
            "live_calls": usage.live_calls,
            "totals": totals_json(&usage.totals),
            "sections": sections,
        });
        if self.include_calls {
            result["calls"] = json!(usage.calls);
        }
        if let Some(calls) = self.top_calls() {
            result["top_calls"] = json!(calls);
        }
        result
    }

    pub(super) fn usage_diff_json(&self, base_id: RunId, base: &RunUsageReport) -> Value {
        let current = &self.usage;
        let empty = TokenTotals::default();
        let mut sections = Vec::new();
        for (name, curr, old) in self.section_pairs() {
            let mut section = totals_delta(
                curr.map_or(&empty, |s| &s.usage),
                old.map_or(&empty, |s| &s.usage),
            );
            section.insert("section".into(), Value::from(name));
            section.insert("in_current".into(), Value::from(curr.is_some()));
            section.insert("in_base".into(), Value::from(old.is_some()));
            section.insert(
                "tasks_delta".into(),
                count_delta(curr.map_or(0, |s| s.tasks), old.map_or(0, |s| s.tasks)),
            );
            section.insert(
                "tool_calls_delta".into(),
                count_delta(
                    curr.map_or(0, |s| s.tool_calls),
                    old.map_or(0, |s| s.tool_calls),
                ),
            );
            sections.push(Value::Object(section));
        }
        let totals = totals_delta(&current.totals, &base.totals);
        // Preserve the flat deltas returned by the original headless API.
        json!({
            "base_run_id": base_id.get(),
            "tasks_delta": count_delta(current.tasks, base.tasks),
            "tool_calls_delta": count_delta(current.tool_calls, base.tool_calls),
            "calls_delta": totals["calls_delta"],
            "prompt_tokens_delta": totals["prompt_tokens_delta"],
            "completion_tokens_delta": totals["completion_tokens_delta"],
            "total_tokens_delta": totals["total_tokens_delta"],
            "totals": totals,
            "sections": sections,
        })
    }
}

fn totals_json(totals: &TokenTotals) -> Value {
    let mut result = json!(totals);
    result["cache_hit_pct"] = Value::from(round_tenths(totals.cache_hit_pct()));
    result
}

fn totals_delta(curr: &TokenTotals, base: &TokenTotals) -> Map<String, Value> {
    let mut deltas = Map::with_capacity(11);
    for (name, a, b) in [
        ("calls", curr.calls, base.calls),
        ("failed_calls", curr.failed_calls, base.failed_calls),
        ("prompt_tokens", curr.prompt_tokens, base.prompt_tokens),
        ("cached_tokens", curr.cached_tokens, base.cached_tokens),
        (
            "uncached_prompt_tokens",
            curr.uncached_prompt_tokens,
            base.uncached_prompt_tokens,
        ),
        (
            "completion_tokens",
            curr.completion_tokens,
            base.completion_tokens,
        ),
        (
            "reasoning_tokens",
            curr.reasoning_tokens,
            base.reasoning_tokens,
        ),
        ("total_tokens", curr.total_tokens, base.total_tokens),
    ] {
        deltas.insert(format!("{name}_delta"), count_delta(a, b));
    }
    deltas.insert(
        "cache_hit_pct_delta".into(),
        Value::from(round_tenths(curr.cache_hit_pct() - base.cache_hit_pct())),
    );
    deltas.insert(
        "model_ms_delta".into(),
        Value::from(curr.model_ms - base.model_ms),
    );
    deltas.insert(
        "max_call_ms_delta".into(),
        Value::from(curr.max_call_ms - base.max_call_ms),
    );
    deltas
}

fn count_delta<T: TryInto<u128>>(current: T, base: T) -> Value {
    let current = current.try_into().unwrap_or(u128::MAX);
    let base = base.try_into().unwrap_or(u128::MAX);
    Value::from(if current >= base {
        i64::try_from(current - base).unwrap_or(i64::MAX)
    } else {
        i64::try_from(base - current).map_or(i64::MIN, |val| -val)
    })
}

fn round_tenths(value: f64) -> f64 {
    (value * 10.0).round() / 10.0
}

#[cfg(test)]
mod tests {
    use super::count_delta;

    #[test]
    fn signed_deltas_saturate_at_json_integer_bounds() {
        assert_eq!(count_delta(10_u128, 10), 0);
        assert_eq!(count_delta(25_u128, 10), 15);
        assert_eq!(count_delta(10_u128, 25), -15);
        assert_eq!(count_delta(u128::MAX, 0), i64::MAX);
        assert_eq!(count_delta(0, u128::MAX), i64::MIN);
        assert_eq!(count_delta(0_u128, 9_223_372_036_854_775_808), i64::MIN);
    }
}
