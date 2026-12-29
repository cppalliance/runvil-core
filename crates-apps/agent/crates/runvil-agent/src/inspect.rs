//! Journal run listing and single-run inspection entry points.
//!
//! ## Invariants
//!
//! - The Host owns journal reads, redaction, windowing and snapshot export.
//! - Only the explicit dump shortcut requests a write during local inspection.

mod json;
mod table;
mod text;

use std::num::NonZeroUsize;

use agent_host::{InspectKind, InspectQuery, Redactor};
use runvil_harness_journal::TokenTotals;

use crate::cli::{InspectArgs, RunsArgs};
use crate::diagnostics::{Diagnostic, ExitKind};

#[must_use]
pub(crate) fn format_recorded_run_line(run_id: i64, usage: Option<&TokenTotals>) -> String {
    text::format_recorded_run_line(run_id, usage)
}

pub(crate) async fn run_list(args: &RunsArgs, redactor: &Redactor) -> Result<String, Diagnostic> {
    let path = agent_host::resolve_journal_path(args.journal.as_deref());
    if args.json {
        return json::pretty(&agent_host::list_runs_json(Some(&path), redactor).await?);
    }
    let runs = agent_host::list_runs(Some(&path), redactor).await?;
    if runs.is_empty() {
        return Ok(format!("no runs recorded in {}", path.display()));
    }

    Ok(text::render_runs_text(&runs, redactor))
}

pub(crate) async fn run_inspect(
    args: &InspectArgs,
    redactor: &Redactor,
) -> Result<String, Diagnostic> {
    let query = InspectQuery {
        at: args.at,
        task: args.task_id.clone(),
        diff: args.diff,
        read_store: args.archive.read_store.clone(),
        read_vfs: args.archive.read_vfs.clone(),
        from_seq: args.archive.from_seq,
        limit: args.archive.limit.map(NonZeroUsize::get),
        tail: args.archive.tail.map(NonZeroUsize::get),
        max_bytes: args.archive.max_bytes.map(NonZeroUsize::get),
        ..InspectQuery::summary(args.run_id, args.journal.clone())
    };
    let views = inspect_views(args);
    let report = match args.archive.dump_store.as_deref() {
        Some(dir) => query.report_and_export(&views, dir, redactor).await?,
        None => query.report(&views, redactor).await?,
    };

    if args.json {
        return json::render_inspect_json(report, redactor);
    }

    Ok(text::render_inspect_text(args, &report, redactor))
}

fn inspect_views(args: &InspectArgs) -> Vec<InspectKind> {
    let mut views = Vec::new();
    for (enabled, view) in [
        (args.usage, InspectKind::Usage),
        (args.events, InspectKind::Events),
        (args.effects, InspectKind::Effects),
        (args.store, InspectKind::Store),
        (args.vfs, InspectKind::Vfs),
        (args.archive.manifest, InspectKind::Manifest),
        (args.archive.sources, InspectKind::Sources),
        (args.archive.rounds, InspectKind::Rounds),
        (args.archive.details, InspectKind::Details),
    ] {
        if enabled {
            views.push(view);
        }
    }
    if let Some(n) = args.top {
        views.push(InspectKind::Top(n.get()));
    }
    if let Some(name) = &args.archive.source {
        views.push(InspectKind::Source(name.clone()));
    }
    views
}

fn json_error(error: &serde_json::Error) -> Diagnostic {
    Diagnostic::new(
        ExitKind::Runtime,
        "inspect.json_error",
        format!("cannot render archive: {error}"),
        "The inspection output could not be serialized as JSON.",
        "Inspect a smaller window of records.",
    )
}

fn section_display_name(section: &str) -> &str {
    if section.is_empty() {
        "(preamble)"
    } else {
        section
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::num::NonZeroUsize;

    use agent_host::{InspectReport, PluginOptions, RunRequest};
    use runvil_harness::harness::RunId;
    use runvil_harness_journal::{
        CallUsage, Journal, Launch, RunInfo, RunStatus, RunUsageReport, SectionSpan, SectionUsage,
    };
    use runvil_types::Timestamp;
    use serde_json::{Value, json};
    use tempfile::TempDir;

    use super::*;
    use crate::cli::InspectArchiveArgs;
    use crate::diagnostics::{ErrorFormat, ExitKind};

    #[test]
    fn formats_recorded_run_line_with_and_without_usage() {
        assert_eq!(format_recorded_run_line(1, None), "recorded: run 1");
        assert_eq!(
            format_recorded_run_line(2, Some(&TokenTotals::default())),
            "recorded: run 2"
        );

        let cached_and_reasoning = TokenTotals {
            calls: 63,
            failed_calls: 0,
            prompt_tokens: 1_085_369,
            cached_tokens: 784_775,
            uncached_prompt_tokens: 300_594,
            completion_tokens: 149_181,
            reasoning_tokens: 121_400,
            total_tokens: 1_234_550,
            model_ms: 129_900.0,
            max_call_ms: 14_200.0,
        };
        assert_eq!(
            format_recorded_run_line(4, Some(&cached_and_reasoning)),
            "recorded: run 4 (63 calls, 300,594 uncached + 784,775 cached in [72.3%], 149,181 out [121,400 reasoning], 129.9s)"
        );

        let plain = TokenTotals {
            calls: 1,
            failed_calls: 0,
            prompt_tokens: 1_250,
            cached_tokens: 0,
            uncached_prompt_tokens: 1_250,
            completion_tokens: 340,
            reasoning_tokens: 0,
            total_tokens: 1_590,
            model_ms: 1_420.0,
            max_call_ms: 1_420.0,
        };
        assert_eq!(
            format_recorded_run_line(1, Some(&plain)),
            "recorded: run 1 (1 call, 1,250 uncached in, 340 out, 1.4s)"
        );
    }

    #[test]
    fn formats_signed_deltas_and_thousands_separators() {
        assert_eq!(
            table::fmt_count_delta(230_000, 887_131),
            "-657,131 (-74.1%)"
        );
        assert_eq!(table::fmt_count_delta(784_775, 0), "+784,775");
        assert_eq!(table::fmt_count_delta(50, 50), "0");
        assert_eq!(table::fmt_ms_delta(88_700.0, 129_900.0), "-41.2s (-31.7%)");
        assert_eq!(table::fmt_ms_delta(12_000.0, 0.0), "+12.0s");
        assert_eq!(table::fmt_ms_delta(1_000.0, 1_010.0), "0.0s");

        assert_eq!(table::fmt_u128(0), "0");
        assert_eq!(table::fmt_u64(12_345_678), "12,345,678");
        assert_eq!(table::fmt_usize(1_000), "1,000");
    }

    #[test]
    fn escapes_controls_and_truncates_previews() {
        assert_eq!(text::format_preview("", 240), "");
        assert_eq!(
            text::format_preview("line1\nline2\t\x1b[31mred", 240),
            "line1\\nline2\\t\\u{1b}[31mred"
        );
        assert_eq!(text::format_preview("abcdef", 6), "abcdef");
        assert_eq!(text::format_preview("abcdefg", 6), "abcdef...");
        assert_eq!(text::format_preview("привет мир", 6), "привет...");
    }

    #[test]
    fn ranks_top_calls_and_aligns_sections() {
        let mut report = sample_report(true);
        report.top = Some(2);
        report.usage.calls = vec![
            sample_call(5, "", 1_000, 500, 200, Some(500.0)),
            sample_call(2, "Work", 2_000, 1_500, 200, Some(900.0)),
            sample_call(1, "Synth", 800, 0, 100, Some(100.0)),
        ];
        // seq 1 billed=900; seq 2 & 5 both billed=700, seq 2 wins on total prompt+out (2200 > 1200).
        let ranked = report.top_calls().unwrap();
        assert_eq!(ranked.len(), 2);
        assert_eq!(ranked[0].seq, 1);
        assert_eq!(ranked[1].seq, 2);

        report.usage.sections = vec![sample_section("", 1), sample_section("Step2", 2)];
        report.diff_base.as_mut().unwrap().1.sections =
            vec![sample_section("Step1", 1), sample_section("Step2", 1)];
        let pairs = report.section_pairs();
        let names = pairs.iter().map(|(n, _, _)| *n).collect::<Vec<_>>();
        assert_eq!(names, ["", "Step2", "Step1"]);
        assert!(pairs[0].1.is_some() && pairs[0].2.is_none());
        assert!(pairs[1].1.is_some() && pairs[1].2.is_some());
        assert!(pairs[2].1.is_none() && pairs[2].2.is_some());
        let result = report.into_json(&Redactor::default());
        assert_eq!(result["usage"]["top_calls"][0]["seq"], 1);
        let diff = &result["diff"]["sections"];
        assert_eq!(diff[0]["in_base"], false);
        assert_eq!(diff[1]["calls_delta"], 1);
        assert_eq!(diff[2]["calls_delta"], -1);
        assert_eq!(diff[2]["in_current"], false);
    }

    #[test]
    fn renders_runs_list_in_text_with_redaction() {
        let redactor = Redactor::new([String::from("secret-tok-99")]);
        let runs = vec![
            RunInfo {
                id: RunId::from_raw(1),
                launch: Launch {
                    prompt: String::from("a.md"),
                    args: String::from("{}"),
                    model: None,
                },
                started_at: Timestamp::from_unix_millis(1_000),
                ended_at: Some(Timestamp::from_unix_millis(2_000)),
                status: RunStatus::Completed,
                result: Some(String::from("done")),
                parent_run_id: None,
                replayed_records: 0,
                paused_at_seq: None,
                record_count: 4,
            },
            RunInfo {
                id: RunId::from_raw(2),
                launch: Launch {
                    prompt: String::from("b.md"),
                    args: String::from("{\"k\":\"secret-tok-99\"}"),
                    model: Some(String::from("gpt-5")),
                },
                started_at: Timestamp::from_unix_millis(3_000),
                ended_at: None,
                status: RunStatus::Paused,
                result: None,
                parent_run_id: Some(RunId::from_raw(1)),
                replayed_records: 2,
                paused_at_seq: Some(2),
                record_count: 5,
            },
        ];

        let text_out = text::render_runs_text(&runs, &redactor);
        assert!(text_out.contains("run 1  completed  records=4  prompt=a.md"));
        assert!(
            text_out.contains(
                "run 2  paused     records=5  parent=1  replayed=2  paused_at=2  prompt=b.md  model=gpt-5"
            )
        );

        assert!(!text_out.contains("secret-tok-99"));
    }

    #[test]
    fn sparse_reports_keep_archive_views_ahead_of_recovery_and_export() {
        let mut view = sample_report(false);
        view.fields.clear();
        view.fields.insert("failure".into(), json!({}));
        view.fields
            .insert("dumped".into(), json!({"dir":"snap","files":[]}));
        let render = |view: &InspectReport| {
            text::render_inspect_text(&base_inspect_args(), view, &Redactor::default())
        };
        let summary = render(&view);
        assert!(summary.contains("\nfiles:\n  (none)"));
        assert!(!summary.contains("--journal \"\""));
        for key in ["details", "manifest", "rounds", "source_index", "sources"] {
            view.fields.insert(key.into(), Value::Null);
            let text = render(&view);
            assert!(!text.contains("\nsections:") && !text.contains("\nfiles:"));
            let archive = text.find(&format!("\n{key}: unavailable")).unwrap();
            let recovery = text.find("\nrecovery:").unwrap();
            assert!(archive < recovery && recovery < text.find("\ndumped:").unwrap());
            view.fields.remove(key);
        }
    }

    #[test]
    fn renders_inspect_summary_and_detailed_views_in_text_and_json() {
        let redactor = Redactor::new([String::from("top-secret-42")]);
        let summary_args = base_inspect_args();
        let summary_view = sample_report(false);
        let summary_text = text::render_inspect_text(&summary_args, &summary_view, &redactor);
        assert!(!summary_text.contains("top-secret-42"), "{summary_text}");
        assert!(
            summary_text.contains("section=\"(preamble)\""),
            "{summary_text}"
        );
        assert!(
            summary_text.contains("store/0/note.md (17 bytes)"),
            "{summary_text}"
        );
        assert!(
            summary_text.contains("vfs/raw.bin (2 bytes)"),
            "{summary_text}"
        );

        let idx_doc: Value =
            serde_json::from_str(&json::render_inspect_json(summary_view, &redactor).unwrap())
                .unwrap();
        assert_eq!(idx_doc["store_index"]["0"]["note.md"], json!(17));
        assert_eq!(idx_doc["vfs_index"]["raw.bin"], json!(2));

        let full_args = InspectArgs {
            usage: true,
            top: NonZeroUsize::new(1),
            diff: Some(RunId::from_raw(1)),
            events: true,
            effects: true,
            store: true,
            vfs: true,
            at: Some(2),
            json: false,
            ..base_inspect_args()
        };
        let view = sample_report(true);
        let full_text = text::render_inspect_text(&full_args, &view, &redactor);
        assert!(!full_text.contains("top-secret-42"), "{full_text}");
        assert!(full_text.contains("1 replayed, 1 live"), "{full_text}");
        assert!(full_text.contains("diff vs run 1:"), "{full_text}");
        assert!(full_text.contains("<binary 2 bytes>"), "{full_text}");
        assert!(full_text.contains("uncached_in=700"), "{full_text}");
        assert!(full_text.contains("dumped: 1 files to snap"), "{full_text}");

        let doc: Value =
            serde_json::from_str(&json::render_inspect_json(view, &redactor).unwrap()).unwrap();
        assert_eq!(doc["usage"]["calls"].as_array().unwrap().len(), 2);
        assert_eq!(doc["usage"]["top_calls"].as_array().unwrap().len(), 1);
        assert_eq!(doc["diff"]["base_run_id"], json!(1));
        assert_eq!(doc["diff"]["totals"]["calls_delta"], json!(1));
        assert_eq!(
            doc["effects"][0]["metrics"]["usage"]["prompt_tokens"],
            json!(1_000)
        );
        assert_eq!(
            doc["stores"]["0"]["note.md"]["text"],
            json!("val=[REDACTED]")
        );
        assert_eq!(doc["vfs"]["raw.bin"]["binary"], json!(true));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn handles_missing_and_empty_journals() {
        let temp = TempDir::new().unwrap();
        let redactor = Redactor::default();
        let missing_path = temp.path().join("missing.db");

        let runs_text = run_list(
            &RunsArgs {
                journal: Some(missing_path.clone()),
                json: false,
                error_format: ErrorFormat::Text,
            },
            &redactor,
        )
        .await
        .unwrap();
        assert!(runs_text.starts_with("no runs recorded in "));

        let runs_json = run_list(
            &RunsArgs {
                journal: Some(missing_path.clone()),
                json: true,
                error_format: ErrorFormat::Text,
            },
            &redactor,
        )
        .await
        .unwrap();
        assert_eq!(runs_json, "[]");

        let not_found = run_inspect(
            &InspectArgs {
                journal: Some(missing_path),
                ..base_inspect_args()
            },
            &redactor,
        )
        .await
        .unwrap_err();
        assert_eq!(not_found.exit_kind(), ExitKind::UsageOrCheck);
        assert_eq!(not_found.code(), "journal.not_found");

        let empty_db = temp.path().join("empty.db");
        let opened = Journal::open(&empty_db).await.unwrap();
        drop(opened);

        let unknown_err = run_inspect(
            &InspectArgs {
                journal: Some(empty_db),
                ..base_inspect_args()
            },
            &redactor,
        )
        .await
        .unwrap_err();
        assert_eq!(unknown_err.exit_kind(), ExitKind::Runtime);
        assert_eq!(unknown_err.code(), "journal.read_failed");
    }

    async fn offline_recording(dir: &std::path::Path) -> InspectArgs {
        let prompt = dir.join("inspect.md");
        let journal = dir.join("runs.db");
        fs::write(
            &prompt,
            "---\nname: inspect\ndescription: Test inspection\nrunvil: 0\nuses: [std]\n\
             args:\n  type: object\n  additionalProperties: true\n---\n\n\
             ## Save\n\n```lua\nstore.write('note.md', 'val=top-secret-42')\n\
             tools.call('std/write', {path='/raw.txt', contents='tool output'})\n\
             return 'ok'\n```\n",
        )
        .unwrap();
        let mut request = RunRequest {
            prompt: Some(prompt),
            workdir: Some(dir.into()),
            input: Some(agent_host::InputSource::Inline(
                r#"{"k":"top-secret-42"}"#.into(),
            )),
            plugins: PluginOptions {
                no_user: true,
                no_system: true,
                ..PluginOptions::default()
            },
            ..RunRequest::default()
        };
        request.model.offline = true;
        request.journal.journal = Some(journal.clone());
        agent_host::execute(request).await.unwrap();
        InspectArgs {
            journal: Some(journal),
            run_id: RunId::from_raw(1),
            json: true,
            ..base_inspect_args()
        }
    }

    #[tokio::test]
    async fn cli_arrays_and_host_windows_share_the_same_recording() {
        let temp = TempDir::new().unwrap();
        let redactor = Redactor::new(["top-secret-42".into()]);
        let mut args = offline_recording(temp.path()).await;
        args.events = true;
        args.effects = true;
        args.store = true;
        args.vfs = true;
        args.usage = true;
        args.top = NonZeroUsize::new(2);
        args.diff = Some(args.run_id);
        args.archive.manifest = true;
        args.archive.rounds = true;
        args.archive.details = true;
        args.archive.limit = NonZeroUsize::new(1);
        args.archive.max_bytes = NonZeroUsize::new(7);
        let rendered = run_inspect(&args, &redactor).await.unwrap();
        assert!(!rendered.contains("top-secret-42"));
        let cli: Value = serde_json::from_str(&rendered).unwrap();
        let request = json!({
            "run_id":1, "journal":args.journal, "events":true, "effects":true, "store":true,
            "vfs":true, "usage":true, "top":2, "diff":1, "manifest":true, "rounds":true,
            "details":true, "limit":1, "max_bytes":7,
        });
        let host = agent_host::inspect_recording(request.as_object().unwrap(), &redactor)
            .await
            .unwrap();
        for key in ["events", "effects"] {
            assert_eq!(cli[key], host[key]["records"]);
            assert_eq!(cli[key].as_array().unwrap().len(), 1);
            assert_eq!(
                cli[format!("{key}_window")]["next_from_seq"],
                host[key]["next_from_seq"]
            );
            assert!(host[key]["has_more"].as_bool().unwrap());
        }
        for key in [
            "journal", "run", "usage", "diff", "details", "manifest", "rounds", "stores", "vfs",
        ] {
            assert_eq!(cli[key], host[key], "{key}");
        }
        assert_eq!(cli["stores"]["0"]["note.md"]["text"], "val=[RE");
        assert_eq!(cli["vfs"]["raw.txt"]["text"], "tool ou");
        assert_eq!(cli["diff"]["totals"]["calls_delta"], 0);
        assert_eq!(cli["usage"]["top_calls"], json!([]));
        args.store = false;
        args.vfs = false;
        args.archive.read_store = Some("0:note.md".into());
        args.archive.read_vfs = Some("/raw.txt".into());
        args.archive.limit = None;
        args.archive.tail = NonZeroUsize::new(1);
        let tail: Value =
            serde_json::from_str(&run_inspect(&args, &redactor).await.unwrap()).unwrap();
        assert_eq!(tail["store_file"]["text"], "val=[RE");
        assert_eq!(tail["vfs_file"]["text"], "tool ou");
        assert_eq!(tail["events_window"]["has_more"], false);
        assert_ne!(tail["events"][0]["seq"], cli["events"][0]["seq"]);
        args.json = false;
        let text = run_inspect(&args, &redactor).await.unwrap();
        assert!(text.contains("val=[RE\n<truncated>"), "{text}");
        assert!(text.contains("tool ou\n<truncated>"), "{text}");
    }

    #[tokio::test]
    async fn dump_shortcut_and_explicit_export_write_original_bytes_only_after_valid_reads() {
        let temp = TempDir::new().unwrap();
        let redactor = Redactor::new(["top-secret-42".into()]);
        let mut args = offline_recording(temp.path()).await;
        let runs = RunsArgs {
            journal: args.journal.clone(),
            json: true,
            error_format: ErrorFormat::Text,
        };
        let listing = run_list(&runs, &redactor).await.unwrap();
        assert!(!listing.contains("top-secret-42"));
        let listed: Value = serde_json::from_str(&listing).unwrap();
        assert!(listed[0]["ended_at_ms"].is_i64());
        let input: Value = serde_json::from_str(listed[0]["args"].as_str().unwrap()).unwrap();
        assert_eq!(input["k"], "[REDACTED]");
        let dir = temp.path().join("exported");
        args.archive.dump_store = Some(dir.clone());
        args.archive.read_store = Some("missing".into());
        let error = run_inspect(&args, &redactor).await.unwrap_err();
        assert_eq!(error.code(), "inspect.file_not_found");
        assert!(!dir.exists());
        args.archive.read_store = None;
        let dump: Value =
            serde_json::from_str(&run_inspect(&args, &redactor).await.unwrap()).unwrap();
        assert_eq!(dump["dumped"]["dir"], json!(dir));
        assert_eq!(dump["dumped"]["files"].as_array().unwrap().len(), 2);
        let store = dir.join("store/0/note.md");
        assert_eq!(fs::read_to_string(&store).unwrap(), "val=top-secret-42");
        assert_eq!(
            fs::read_to_string(dir.join("vfs/raw.txt")).unwrap(),
            "tool output"
        );

        let early = json!({
            "journal":args.journal, "run_id":1, "directory":temp.path().join("early"), "at":0
        });
        let prefix = agent_host::export_recording(early.as_object().unwrap(), &redactor)
            .await
            .unwrap();
        assert_eq!(prefix["file_count"], 0);
        assert_eq!(prefix["files"], json!([]));
        let request = json!({"journal":args.journal,"run_id":1,"directory":dir});
        let export = || agent_host::export_recording(request.as_object().unwrap(), &redactor);
        let receipt = export().await.unwrap();
        assert_eq!(receipt["files"], dump["dumped"]["files"]);
        assert_eq!(receipt["file_count"], 2);
        fs::write(&store, "different").unwrap();
        let conflict = export().await.unwrap_err();
        assert_eq!(conflict.code(), "journal.export_failed");
        assert!(conflict.prose().contains("partial"));
        assert_eq!(fs::read_to_string(store).unwrap(), "different");
    }

    fn base_inspect_args() -> InspectArgs {
        InspectArgs {
            run_id: RunId::from_raw(2),
            journal: None,
            usage: false,
            top: None,
            diff: None,
            events: false,
            effects: false,
            store: false,
            vfs: false,
            archive: InspectArchiveArgs::default(),
            at: None,
            task_id: None,
            json: false,
            error_format: ErrorFormat::Text,
        }
    }

    fn sample_call(
        seq: usize,
        section: &str,
        prompt_tokens: u32,
        cached_tokens: u32,
        completion_tokens: u32,
        e2e_ms: Option<f64>,
    ) -> CallUsage {
        CallUsage {
            seq,
            effect_id: Some(1),
            task_id: String::from("0"),
            section: String::from(section),
            model: Some(String::from("gpt-5")),
            prompt_tokens,
            cached_tokens,
            uncached_prompt_tokens: prompt_tokens.saturating_sub(cached_tokens),
            completion_tokens,
            reasoning_tokens: 0,
            total_tokens: prompt_tokens + completion_tokens,
            e2e_ms,
            ttft_ms: Some(120.0),
        }
    }

    fn sample_section(name: &str, calls: u64) -> SectionUsage {
        SectionUsage {
            section: String::from(name),
            tasks: 1,
            spans: 1,
            tool_calls: 1,
            usage: TokenTotals {
                calls,
                prompt_tokens: 1_000,
                cached_tokens: 300,
                uncached_prompt_tokens: 700,
                completion_tokens: 200,
                reasoning_tokens: 50,
                total_tokens: 1_200,
                model_ms: 1_500.0,
                max_call_ms: 1_500.0,
                ..TokenTotals::default()
            },
        }
    }

    fn sample_report(full: bool) -> InspectReport {
        let info = RunInfo {
            id: RunId::from_raw(2),
            launch: Launch {
                prompt: String::from("pipe.md"),
                args: String::from("{}"),
                model: Some(String::from("gpt-5")),
            },
            started_at: Timestamp::from_unix_millis(1_000),
            ended_at: Some(Timestamp::from_unix_millis(4_000)),
            status: RunStatus::Completed,
            result: Some(String::from("ok: top-secret-42\ndone")),
            parent_run_id: Some(RunId::from_raw(1)),
            replayed_records: 1,
            paused_at_seq: None,
            record_count: 2,
        };
        let timeline = vec![SectionSpan {
            task_id: String::from("0"),
            section: String::new(),
            start_seq: 0,
            end_seq: None,
            model_rounds: 1,
            tool_calls: 1,
            store_writes: 1,
        }];
        let sec = sample_section("", 2);
        let usage = RunUsageReport {
            tasks: 1,
            totals: sec.usage.clone(),
            tool_calls: 1,
            replayed_calls: 1,
            live_calls: 1,
            sections: vec![sec],
            calls: vec![
                sample_call(0, "", 500, 100, 100, Some(700.0)),
                sample_call(1, "Synth", 500, 200, 100, Some(800.0)),
            ],
        };
        let base_sec = sample_section("", 1);
        let base_usage = RunUsageReport {
            tasks: 1,
            totals: base_sec.usage.clone(),
            tool_calls: 0,
            replayed_calls: 0,
            live_calls: 1,
            sections: vec![base_sec],
            calls: Vec::new(),
        };
        let mut fields = json!({
            "store_index":{"0":{"note.md":17}},
            "vfs_index":{"raw.bin":2},
        });
        if full {
            fields["effects"] = json!({"records":[{
                "kind":"answer", "seq":1, "task_seq":1, "task_id":"0",
                "payload":{"Chat":{"Ok":{"model":"gpt-5"}}},
                "metrics": {
                    "usage":{"prompt_tokens":1000,"cached_tokens":300,"completion_tokens":200,
                             "reasoning_tokens":50,"total_tokens":1200},
                    "client":{"e2e_ms":1500.0}
                }
            }]});
            fields["stores"] = json!({"0":{"note.md":{"bytes":17,"text":"val=[REDACTED]"}}});
            fields["vfs"] = json!({"raw.bin":{"bytes":2,"binary":true}});
            fields["dumped"] = json!({"dir":"snap","files":["store/0/note.md"]});
        }
        InspectReport {
            info,
            cutoff: 2,
            timeline,
            usage,
            diff_base: full.then_some((RunId::from_raw(1), base_usage)),
            include_calls: full,
            top: full.then_some(1),
            fields: fields.as_object().unwrap().clone(),
        }
    }
}
