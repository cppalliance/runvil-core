//! Aligned ASCII table rendering, thousands separators, and signed delta formatting.

use std::fmt::Write as _;

use agent_host::InspectReport;
use runvil_harness_journal::{CallUsage, RunUsageReport, TokenTotals};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Align {
    Left,
    Right,
}

pub(super) fn render_usage_table(usage: &RunUsageReport) -> String {
    let show_failed = usage.totals.failed_calls > 0;
    let mut headers = vec![
        ("SECTION", Align::Left),
        ("TASKS", Align::Right),
        ("CALLS", Align::Right),
    ];
    if show_failed {
        headers.push(("FAILED", Align::Right));
    }
    headers.extend([
        ("TOOLS", Align::Right),
        ("UNCACHED_IN", Align::Right),
        ("CACHED_IN", Align::Right),
        ("CACHE%", Align::Right),
        ("OUT", Align::Right),
        ("REASONING", Align::Right),
        ("MODEL_TIME", Align::Right),
        ("MAX_CALL", Align::Right),
    ]);

    let mut rows = Vec::with_capacity(usage.sections.len() + 1);
    for sec in &usage.sections {
        rows.push(usage_row(
            sec.display_name(),
            sec.tasks,
            sec.tool_calls,
            &sec.usage,
            show_failed,
        ));
    }
    rows.push(usage_row(
        "TOTAL",
        usage.tasks,
        usage.tool_calls,
        &usage.totals,
        show_failed,
    ));
    render_table(&headers, &rows)
}

fn usage_row(
    label: &str,
    tasks: usize,
    tool_calls: usize,
    totals: &TokenTotals,
    show_failed: bool,
) -> Vec<String> {
    let cache_cell = if totals.prompt_tokens == 0 {
        String::from("-")
    } else {
        format!("{:.1}%", totals.cache_hit_pct())
    };
    let model_time_cell = if totals.calls == 0 {
        String::from("-")
    } else {
        format!("{:.1}s", totals.model_ms / 1000.0)
    };
    let max_call_cell = if totals.calls == 0 {
        String::from("-")
    } else {
        format!("{:.1}s", totals.max_call_ms / 1000.0)
    };

    let mut row = vec![String::from(label), fmt_usize(tasks), fmt_u64(totals.calls)];
    if show_failed {
        row.push(fmt_u64(totals.failed_calls));
    }
    row.extend([
        fmt_usize(tool_calls),
        fmt_u64(totals.uncached_prompt_tokens),
        fmt_u64(totals.cached_tokens),
        cache_cell,
        fmt_u64(totals.completion_tokens),
        fmt_u64(totals.reasoning_tokens),
        model_time_cell,
        max_call_cell,
    ]);
    row
}

pub(super) fn render_top_calls_table(calls: &[&CallUsage]) -> String {
    let headers = [
        ("SEQ", Align::Right),
        ("TASK", Align::Left),
        ("SECTION", Align::Left),
        ("UNCACHED_IN", Align::Right),
        ("CACHED_IN", Align::Right),
        ("OUT", Align::Right),
        ("REASONING", Align::Right),
        ("E2E", Align::Right),
        ("TTFT", Align::Right),
    ];
    let rows = calls
        .iter()
        .map(|call| {
            let sec_name = super::section_display_name(&call.section);
            vec![
                format!("#{}", call.seq),
                call.task_id.clone(),
                String::from(sec_name),
                fmt_u64(u64::from(call.uncached_prompt_tokens)),
                fmt_u64(u64::from(call.cached_tokens)),
                fmt_u64(u64::from(call.completion_tokens)),
                fmt_u64(u64::from(call.reasoning_tokens)),
                fmt_call_ms(call.e2e_ms),
                fmt_call_ms(call.ttft_ms),
            ]
        })
        .collect::<Vec<_>>();
    render_table(&headers, &rows)
}

pub(super) fn render_usage_diff_text(report: &InspectReport, base: &RunUsageReport) -> String {
    let curr = &report.usage;
    let mut out = String::new();
    let cache_pp = curr.totals.cache_hit_pct() - base.totals.cache_hit_pct();
    let cache_line = if cache_pp.abs() < 0.05 {
        format!("0.0pp ({:.1}%)", curr.totals.cache_hit_pct())
    } else {
        format!(
            "{cache_pp:+.1}pp ({:.1}% -> {:.1}%)",
            base.totals.cache_hit_pct(),
            curr.totals.cache_hit_pct()
        )
    };

    let total_deltas = delta_cells(&curr.totals, curr.tool_calls, &base.totals, base.tool_calls);
    let [
        ref calls_d,
        ref tools_d,
        ref uncached_d,
        ref cached_d,
        ref out_d,
        ref reasoning_d,
        ref time_d,
    ] = total_deltas;
    let _ = write!(
        out,
        "  calls:        {calls_d}\n  tools:        {tools_d}\n  uncached_in:  {uncached_d}\n  cached_in:    {cached_d}\n  cache_hit:    {cache_line}\n  out:          {out_d}\n  reasoning:    {reasoning_d}\n  model_time:   {time_d}",
    );

    let pairs = report.section_pairs();
    if !pairs.is_empty() {
        let headers = [
            ("SECTION", Align::Left),
            ("CALLS", Align::Right),
            ("TOOLS", Align::Right),
            ("UNCACHED_IN", Align::Right),
            ("CACHED_IN", Align::Right),
            ("OUT", Align::Right),
            ("REASONING", Align::Right),
            ("MODEL_TIME", Align::Right),
        ];
        let empty = TokenTotals::default();
        let mut rows = Vec::with_capacity(pairs.len() + 1);
        for (raw_name, curr_sec, base_sec) in pairs {
            let cu = curr_sec.map_or(&empty, |s| &s.usage);
            let bu = base_sec.map_or(&empty, |s| &s.usage);
            let ctools = curr_sec.map_or(0, |s| s.tool_calls);
            let btools = base_sec.map_or(0, |s| s.tool_calls);
            rows.push(diff_row(
                super::section_display_name(raw_name),
                delta_cells(cu, ctools, bu, btools),
            ));
        }
        rows.push(diff_row("TOTAL", total_deltas));
        out.push_str("\n\n");
        out.push_str(&render_table(&headers, &rows));
    }

    out
}

fn delta_cells(
    curr: &TokenTotals,
    curr_tools: usize,
    base: &TokenTotals,
    base_tools: usize,
) -> [String; 7] {
    let ctools = u64::try_from(curr_tools).unwrap_or(u64::MAX);
    let btools = u64::try_from(base_tools).unwrap_or(u64::MAX);
    [
        fmt_count_delta(curr.calls, base.calls),
        fmt_count_delta(ctools, btools),
        fmt_count_delta(curr.uncached_prompt_tokens, base.uncached_prompt_tokens),
        fmt_count_delta(curr.cached_tokens, base.cached_tokens),
        fmt_count_delta(curr.completion_tokens, base.completion_tokens),
        fmt_count_delta(curr.reasoning_tokens, base.reasoning_tokens),
        fmt_ms_delta(curr.model_ms, base.model_ms),
    ]
}

fn diff_row(label: &str, cells: [String; 7]) -> Vec<String> {
    let mut row = Vec::with_capacity(8);
    row.push(String::from(label));
    row.extend(cells);
    row
}

fn render_table(headers: &[(&str, Align)], rows: &[Vec<String>]) -> String {
    let cols = headers.len();
    let mut widths = headers
        .iter()
        .map(|(h, _)| h.chars().count())
        .collect::<Vec<_>>();
    for row in rows {
        for (idx, cell) in row.iter().enumerate().take(cols) {
            let w = cell.chars().count();
            if w > widths[idx] {
                widths[idx] = w;
            }
        }
    }

    let mut lines = Vec::with_capacity(rows.len() + 1);
    lines.push(render_row(
        &headers
            .iter()
            .map(|(h, _)| String::from(*h))
            .collect::<Vec<_>>(),
        &widths,
        headers,
    ));
    for row in rows {
        lines.push(render_row(row, &widths, headers));
    }
    lines.join("\n")
}

fn render_row(cells: &[String], widths: &[usize], headers: &[(&str, Align)]) -> String {
    let mut line = String::from("  ");
    for (idx, (cell, (_, align))) in cells.iter().zip(headers.iter()).enumerate() {
        if idx > 0 {
            line.push_str("  ");
        }
        let len = cell.chars().count();
        let pad = widths[idx].saturating_sub(len);
        match align {
            Align::Left => {
                line.push_str(cell);
                if idx + 1 < headers.len() {
                    for _ in 0..pad {
                        line.push(' ');
                    }
                }
            }
            Align::Right => {
                for _ in 0..pad {
                    line.push(' ');
                }
                line.push_str(cell);
            }
        }
    }
    line
}

pub(super) fn usize_to_u128(n: usize) -> u128 {
    u128::try_from(n).unwrap_or(u128::MAX)
}

pub(super) fn fmt_usize(n: usize) -> String {
    fmt_u128(usize_to_u128(n))
}

pub(super) fn fmt_u64(n: u64) -> String {
    fmt_u128(u128::from(n))
}

pub(super) fn fmt_u128(n: u128) -> String {
    let digits = n.to_string();
    let len = digits.len();
    let mut out = String::with_capacity(len + len / 3);
    for (idx, ch) in digits.chars().enumerate() {
        if idx > 0 && (len - idx).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

fn fmt_call_ms(ms: Option<f64>) -> String {
    if let Some(val) = ms
        && val.is_finite()
    {
        format!("{:.2}s", val / 1000.0)
    } else {
        String::from("-")
    }
}

#[expect(
    clippy::cast_precision_loss,
    reason = "percentage display fits f64 mantissa"
)]
pub(super) fn fmt_count_delta(curr: u64, base: u64) -> String {
    let delta = i128::from(curr) - i128::from(base);
    if delta == 0 {
        return String::from("0");
    }
    let sign = if delta > 0 { "+" } else { "-" };
    let abs_str = fmt_u128(delta.unsigned_abs());
    if base > 0 {
        let pct = (delta as f64 / base as f64) * 100.0;
        format!("{sign}{abs_str} ({pct:+.1}%)")
    } else {
        format!("{sign}{abs_str}")
    }
}

pub(super) fn fmt_ms_delta(curr_ms: f64, base_ms: f64) -> String {
    let diff_ms = curr_ms - base_ms;
    if diff_ms.abs() < 50.0 {
        return String::from("0.0s");
    }
    if base_ms > 0.0 {
        let pct = (diff_ms / base_ms) * 100.0;
        format!("{:+.1}s ({pct:+.1}%)", diff_ms / 1000.0)
    } else {
        format!("{:+.1}s", diff_ms / 1000.0)
    }
}
