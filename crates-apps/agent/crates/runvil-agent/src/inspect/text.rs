//! Human-readable text formatters for run listings, inspection views, and run footers.

use std::fmt::Write as _;

use agent_host::{InspectReport, Redactor};
use runvil_harness_journal::{RunInfo, RunUsageReport, TokenTotals};
use runvil_types::InferenceMetrics;
use serde_json::Value;

use super::table;
use crate::cli::InspectArgs;

const ARCHIVE_SECTIONS: [&str; 5] = ["details", "manifest", "rounds", "source_index", "sources"];

pub(super) fn format_recorded_run_line(run_id: i64, usage: Option<&TokenTotals>) -> String {
    let Some(totals) = usage.filter(|u| u.calls > 0) else {
        return format!("recorded: run {run_id}");
    };
    let calls_part = format_call_count(totals.calls);
    let (in_part, out_part) = format_token_io(totals);
    let time_part = format!("{:.1}s", totals.model_ms / 1000.0);
    format!("recorded: run {run_id} ({calls_part}, {in_part}, {out_part}, {time_part})")
}

pub(super) fn render_runs_text(runs: &[RunInfo], redactor: &Redactor) -> String {
    let mut out = String::new();
    for (idx, run) in runs.iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        let _ = write!(
            out,
            "run {}  {:<9}  records={}",
            run.id.get(),
            run.status.as_str(),
            run.record_count
        );
        if let Some(parent) = run.parent_run_id {
            let _ = write!(
                out,
                "  parent={}  replayed={}",
                parent.get(),
                run.replayed_records
            );
        }
        if let Some(paused) = run.paused_at_seq {
            let _ = write!(out, "  paused_at={paused}");
        }
        let _ = write!(out, "  prompt={}", run.launch.prompt);
        if let Some(model) = &run.launch.model {
            let _ = write!(out, "  model={model}");
        }
    }
    redactor.redact_str(&out).into_owned()
}

pub(super) fn render_inspect_text(
    args: &InspectArgs,
    view: &InspectReport,
    redactor: &Redactor,
) -> String {
    let mut out = String::new();
    write_header(&mut out, args, view);

    let summary_only = !view.include_calls
        && view.top.is_none()
        && view.diff_base.is_none()
        && ![
            "events",
            "effects",
            "stores",
            "vfs",
            "store_file",
            "vfs_file",
        ]
        .into_iter()
        .chain(ARCHIVE_SECTIONS)
        .any(|name| view.fields.contains_key(name));

    write_usage_sections(&mut out, view, summary_only);

    if summary_only {
        write_summary_blocks(&mut out, view);
    }
    for key in ["events", "effects"] {
        if let Some(window) = view.fields.get(key) {
            write_record_window(&mut out, key, window);
        }
    }
    write_stores_and_vfs(&mut out, view);
    for section in ARCHIVE_SECTIONS {
        let Some(value) = view.fields.get(section) else {
            continue;
        };
        let _ = write!(out, "\n\n{section}:");
        if value.is_null() {
            out.push_str(" unavailable in this journal");
        } else if section == "sources" {
            write_sources(&mut out, value);
        } else {
            let _ = write!(out, "\n{value:#}");
        }
    }

    if let Some(failure) = view.fields.get("failure") {
        write_recovery(&mut out, view, failure);
    }
    if let Some(dumped) = view.fields.get("dumped") {
        let _ = write!(
            out,
            "\n\ndumped: {} files to {}",
            dumped["files"].as_array().map_or(0, Vec::len),
            dumped["dir"].as_str().unwrap_or_default()
        );
    }

    redactor.redact_str(&out).into_owned()
}

fn write_sources(out: &mut String, sources: &Value) {
    for (name, value) in entries(sources) {
        let _ = write!(out, "\n  {name:?}");
        if let Some(text) = value.as_str() {
            for line in text.lines() {
                out.push_str("\n    ");
                for ch in line.chars() {
                    if ch.is_control() && ch != '\t' {
                        out.extend(ch.escape_default());
                    } else {
                        out.push(ch);
                    }
                }
            }
        } else {
            let _ = write!(out, " {value}");
        }
    }
}

fn write_recovery(out: &mut String, view: &InspectReport, failure: &Value) {
    let id = view.info.id.get();
    let journal = view
        .fields
        .get("journal")
        .and_then(Value::as_str)
        .filter(|path| !path.is_empty())
        .map_or_else(String::new, |path| format!(" --journal \"{path}\""));
    if failure["replay_hint"].is_string()
        && let Some(section) = failure["failing_section"]
            .as_str()
            .filter(|s| !s.is_empty())
        && let Some(task) = failure["failing_task"].as_str()
        && let Some(n) = failure["occurrence"].as_u64()
    {
        let _ = write!(
            out,
            "\n\nrecovery: runvil replay {id}{journal} --prompt \"path/to/edited.md\" \
             --until-before {section:?} --until-task {task} --occurrence {n}\n  \
             Replace the prompt path. Live work can repeat writes."
        );
    } else {
        let _ = write!(
            out,
            "\n\nrecovery: runvil inspect {id}{journal} --events --tail 10"
        );
    }
}

fn write_header(out: &mut String, args: &InspectArgs, view: &InspectReport) {
    let info = &view.info;
    let usage = &view.usage;
    let _ = write!(
        out,
        "run {} [{}]\n  prompt: {}\n  records: {}",
        info.id.get(),
        info.status.as_str(),
        info.launch.prompt,
        info.record_count
    );
    if args.at.is_some() {
        let _ = write!(out, "\n  at: record {}", view.cutoff);
    }
    if let Some(ref task) = args.task_id {
        let _ = write!(out, "\n  task: {task}");
    }
    if let Some(model) = &info.launch.model {
        let _ = write!(out, "\n  model: {model}");
    }
    if let Some(parent) = info.parent_run_id {
        let _ = write!(
            out,
            "\n  parent: run {} (replayed {} records)",
            parent.get(),
            info.replayed_records
        );
    }
    if let Some(paused) = info.paused_at_seq {
        let _ = write!(out, "\n  paused_at: record {paused}");
    }
    if usage.totals.calls > 0 || usage.totals.failed_calls > 0 || usage.tool_calls > 0 {
        let _ = write!(out, "\n  usage: {}", format_header_usage(usage));
    }
    if let Some(result) = &info.result {
        let preview = format_preview(result, 240);
        let _ = write!(out, "\n  result: {preview}");
    }
}

fn write_usage_sections(out: &mut String, view: &InspectReport, summary_only: bool) {
    let usage = &view.usage;
    let show_usage_table = view.include_calls
        || view.diff_base.is_some()
        || (summary_only && (usage.totals.calls > 0 || usage.totals.failed_calls > 0));
    if show_usage_table {
        out.push_str("\n\nusage:");
        if usage.sections.is_empty()
            || (usage.totals.calls == 0 && usage.totals.failed_calls == 0 && usage.tool_calls == 0)
        {
            out.push_str("\n  (no model calls)");
        } else {
            out.push('\n');
            out.push_str(&table::render_usage_table(usage));
        }
    }

    if let Some(ranked) = view.top_calls() {
        if ranked.is_empty() {
            out.push_str("\n\ntop calls:\n  (no model calls)");
        } else {
            let _ = write!(
                out,
                "\n\ntop calls (top {} of {} by uncached_in + out):\n",
                ranked.len(),
                usage.calls.len()
            );
            out.push_str(&table::render_top_calls_table(&ranked));
        }
    }

    if let Some((base_id, base_usage)) = &view.diff_base {
        let _ = write!(out, "\n\ndiff vs run {}:\n", base_id.get());
        out.push_str(&table::render_usage_diff_text(view, base_usage));
    }
}

fn write_summary_blocks(out: &mut String, view: &InspectReport) {
    out.push_str("\n\nsections:");
    for span in &view.timeline {
        let name = super::section_display_name(&span.section);
        let _ = write!(out, "\n  [{}..", span.start_seq);
        if let Some(end_seq) = span.end_seq {
            let _ = write!(out, "{end_seq}");
        } else {
            out.push_str("...");
        }
        let _ = write!(
            out,
            "] task={} section={name:?} rounds={} tools={} store_writes={}",
            span.task_id, span.model_rounds, span.tool_calls, span.store_writes
        );
    }
    if view.timeline.is_empty() {
        out.push_str("\n  (none)");
    }

    out.push_str("\n\nfiles:");
    let mut any_file = false;
    for (chain, files) in view.fields.get("store_index").into_iter().flat_map(entries) {
        for (path, bytes) in entries(files) {
            any_file = true;
            let _ = write!(out, "\n  store/{chain}/{path} ({bytes} bytes)");
        }
    }
    for (path, bytes) in view.fields.get("vfs_index").into_iter().flat_map(entries) {
        any_file = true;
        let _ = write!(out, "\n  vfs/{path} ({bytes} bytes)");
    }
    if !any_file {
        out.push_str("\n  (none)");
    }
}

fn entries(value: &Value) -> impl Iterator<Item = (&String, &Value)> {
    value.as_object().into_iter().flatten()
}

fn write_record_window(out: &mut String, key: &str, window: &Value) {
    let _ = write!(out, "\n\n{key}:");
    for row in window["records"].as_array().into_iter().flatten() {
        let seq = row["seq"].as_u64().unwrap_or_default();
        let task = row["task_id"].as_str().unwrap_or_default();
        let payload = &row["payload"];
        let _ = write!(out, "\n  #{seq:<4} task={task} ");
        if key == "events" {
            let kind = payload["kind"].as_str().unwrap_or("event");
            let section = payload["section"].as_str().unwrap_or_default();
            let preview = format_preview(&payload.to_string(), 240);
            let _ = write!(out, "{kind} section={section:?} {preview}");
        } else {
            let label = if row["kind"] == "effect" {
                "EFFECT"
            } else {
                "ANSWER"
            };
            let metrics_tag = format_effect_metrics_tag(&row["metrics"]);
            let finish_tag = row["finish_reason"]
                .as_str()
                .map_or_else(String::new, |reason| format!(" finish_reason={reason}"));
            let preview = format_preview(&payload.to_string(), 320);
            let _ = write!(
                out,
                "{label} seq={}{finish_tag}{metrics_tag} {preview}",
                row["task_seq"]
            );
        }
    }
    if let Some(next) = window["next_from_seq"].as_u64() {
        let _ = write!(out, "\n  more {key}: use --from-seq {next}");
    }
}

fn write_stores_and_vfs(out: &mut String, view: &InspectReport) {
    if let Some(stores) = view.fields.get("stores") {
        out.push_str("\n\nstore:");
        if stores.as_object().is_none_or(serde_json::Map::is_empty) {
            out.push_str("\n  (empty)");
        }
        for (chain, files) in entries(stores) {
            for (path, file) in entries(files) {
                append_file_dump(out, &format!("store/{chain}/{path}"), file);
            }
        }
    }

    if let Some(vfs) = view.fields.get("vfs") {
        out.push_str("\n\nvfs:");
        if vfs.as_object().is_none_or(serde_json::Map::is_empty) {
            out.push_str("\n  (empty)");
        }
        for (path, file) in entries(vfs) {
            append_file_dump(out, &format!("vfs/{path}"), file);
        }
    }
    for (key, root) in [("store_file", "store"), ("vfs_file", "vfs")] {
        if let Some(file) = view.fields.get(key) {
            let path = file["path"].as_str().unwrap_or_default();
            out.push('\n');
            append_file_dump(out, &format!("{root}/{path}"), file);
        }
    }
}

fn format_header_usage(usage: &RunUsageReport) -> String {
    let mut parts = Vec::with_capacity(5);
    let mut calls_str = format_call_count(usage.totals.calls);
    if usage.replayed_calls > 0 {
        let _ = write!(
            calls_str,
            " ({} replayed, {} live)",
            table::fmt_u64(usage.replayed_calls),
            table::fmt_u64(usage.live_calls)
        );
    }
    if usage.totals.failed_calls > 0 {
        let _ = write!(
            calls_str,
            " ({} failed)",
            table::fmt_u64(usage.totals.failed_calls)
        );
    }
    parts.push(calls_str);

    if usage.tool_calls > 0 {
        let tool_word = if usage.tool_calls == 1 {
            "tool"
        } else {
            "tools"
        };
        parts.push(format!(
            "{} {tool_word}",
            table::fmt_usize(usage.tool_calls)
        ));
    }

    if usage.totals.calls > 0 {
        let (in_part, out_part) = format_token_io(&usage.totals);
        parts.push(in_part);
        parts.push(out_part);
        parts.push(format!(
            "{:.1}s model (max {:.1}s)",
            usage.totals.model_ms / 1000.0,
            usage.totals.max_call_ms / 1000.0
        ));
    }

    parts.join(", ")
}

fn format_call_count(calls: u64) -> String {
    let word = if calls == 1 { "call" } else { "calls" };
    format!("{} {word}", table::fmt_u64(calls))
}

fn format_token_io(totals: &TokenTotals) -> (String, String) {
    let in_part = if totals.cached_tokens > 0 {
        format!(
            "{} uncached + {} cached in [{:.1}%]",
            table::fmt_u64(totals.uncached_prompt_tokens),
            table::fmt_u64(totals.cached_tokens),
            totals.cache_hit_pct()
        )
    } else {
        format!(
            "{} uncached in",
            table::fmt_u64(totals.uncached_prompt_tokens)
        )
    };
    let out_part = if totals.reasoning_tokens > 0 {
        format!(
            "{} out [{} reasoning]",
            table::fmt_u64(totals.completion_tokens),
            table::fmt_u64(totals.reasoning_tokens)
        )
    } else {
        format!("{} out", table::fmt_u64(totals.completion_tokens))
    };
    (in_part, out_part)
}

fn format_effect_metrics_tag(raw: &Value) -> String {
    let Ok(metrics) = serde_json::from_value::<InferenceMetrics>(raw.clone()) else {
        return String::new();
    };
    let mut parts = Vec::with_capacity(5);
    if let Some(usage) = metrics.usage {
        let cached = usage.cached_tokens.unwrap_or(0);
        let uncached = usage.prompt_tokens.saturating_sub(cached);
        parts.push(format!(
            "uncached_in={}",
            table::fmt_u64(u64::from(uncached))
        ));
        if cached > 0 {
            parts.push(format!("cached_in={}", table::fmt_u64(u64::from(cached))));
        }
        parts.push(format!(
            "out={}",
            table::fmt_u64(u64::from(usage.completion_tokens))
        ));
        if let Some(reasoning) = usage.reasoning_tokens.filter(|&r| r > 0) {
            parts.push(format!(
                "reasoning={}",
                table::fmt_u64(u64::from(reasoning))
            ));
        }
    }
    if let Some(client) = metrics.client {
        parts.push(format!("e2e={:.2}s", client.e2e_ms / 1000.0));
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!(" [{}]", parts.join(" "))
    }
}

fn append_file_dump(out: &mut String, path: &str, file: &Value) {
    let bytes = file.get("bytes").unwrap_or(&file["total_bytes"]);
    let _ = write!(out, "\n--- {path} ({bytes} bytes) ---\n");
    if let Some(text) = file["text"].as_str() {
        out.push_str(text);
        if file["truncated"] == true {
            out.push_str("\n<truncated>");
        }
    } else if file["binary"] == true {
        let _ = write!(out, "<binary {bytes} bytes>");
    } else {
        out.push_str("[REDACTED]");
    }
    if !out.ends_with('\n') {
        out.push('\n');
    }
}

pub(super) fn format_preview(text: &str, max_chars: usize) -> String {
    if text.is_empty() {
        return String::new();
    }
    let truncated = text.chars().nth(max_chars).is_some();
    let mut out = runvil_types::escape_controls(text, max_chars);
    if truncated {
        out.push_str("...");
    }
    out
}
