//! Exercise the same rendered Markdown seen by the CLI, tools and resources.

use std::fs;
use std::sync::atomic::{AtomicBool, Ordering};

use runvil_harness_journal::{ForkPoint, StopCondition};
use runvil_plugin_sdk::{PackInfo, Plugin, PluginHost, Refusal};
use tempfile::TempDir;

use super::*;
use crate::{InputSource, ReplaySpec, RunOutcome, RunRequest, execute};

fn docs(set: &PluginSet, words: &[&str]) -> String {
    let topics = words
        .iter()
        .map(|word| (*word).to_owned())
        .collect::<Vec<_>>();
    render(set, &topics, None).unwrap()
}

#[test]
fn aliases_share_pages_without_duplicates() {
    let (set, _) = PluginSet::builder().build();
    for &(key, aliases) in KEYWORDS {
        let expected = docs(&set, &[key]);
        assert!(!expected.is_empty(), "{key}");
        for alias in aliases {
            assert_eq!(docs(&set, &[alias]), expected, "{alias}");
        }
        if !aliases.is_empty() {
            assert_eq!(docs(&set, aliases), expected, "{key}");
        }
    }
    assert_eq!(docs(&set, &["help"]), docs(&set, &[]));
    let core = runvil_harness::help(&set, &[HelpScope::Index]).unwrap();
    assert!(docs(&set, &["index", "index"]).starts_with(&core));
    assert!(!core.contains("- `agent`"));
    assert!(docs(&set, &[]).contains("- `agent`"));
    assert_eq!(
        docs(&set, &["model-card"]),
        runvil_help_pages::embedded()
            .get("agent/model-card")
            .unwrap()
            .body
    );
    let replay = docs(&set, &["replay"]);
    for key in [
        "runvil_step",
        "runvil_continue",
        "until_before",
        "until-before",
        "--until-before",
        "agent/replay",
    ] {
        assert_eq!(docs(&set, &[key]), replay, "{key}");
    }
    assert!(!replay.contains("runvil_step"));
    assert!(!replay.contains("runvil_continue"));
    assert_eq!(
        docs(
            &set,
            &[
                "runvil/cli",
                "replay",
                "all",
                "runvil_replay",
                "reference/var"
            ]
        ),
        docs(&set, &["all"])
    );
}

#[test]
fn supplied_agent_pages_drive_navigation_aliases_and_generated_commands() {
    let (set, _) = PluginSet::builder().build();
    let mut input = runvil_help_pages::embedded()
        .iter()
        .map(|(key, page)| {
            (
                key.to_owned(),
                format!("---\nsummary: Original\n---\n{}", page.body),
            )
        })
        .collect::<std::collections::BTreeMap<_, _>>();
    for key in ["agent", "agent/jobs", "agent/extra"] {
        input.insert(
            key.into(),
            format!("---\nsummary: Browse {key}\nkeywords: [hidden-word]\n---\n# Edited {key}\n"),
        );
    }
    let pages = HelpPages::new(input).unwrap();
    let query = |topic: &str| render(&set, &[topic.to_owned()], Some(&pages)).unwrap();
    let index = query("agent");
    assert!(index.starts_with("# Edited agent\n"));
    assert!(index.contains("Browse agent/jobs"));
    assert!(!index.contains("hidden-word"));
    assert_eq!(query("agent/extra"), "# Edited agent/extra\n");
    let jobs = query("agent/jobs");
    assert!(jobs.contains("# Edited agent/jobs"));
    assert!(jobs.contains("## Daemon arguments"));
    assert_eq!(jobs, query("get-job"));
    assert_eq!(jobs, query("jobs"));
    assert_eq!(
        suggestion("agent/extr", &pages).as_deref(),
        Some("agent/extra")
    );
}

#[test]
fn practices_replays_the_saved_edit_verbatim() {
    let (set, _) = PluginSet::builder().build();
    assert_eq!(
        docs(&set, &["guide/practices"]),
        runvil_harness::help(&set, &[HelpScope::Topic("guide/practices")]).unwrap()
    );
    for topic in ["guide/practices", "all"] {
        let page = docs(&set, &[topic]);
        assert!(page.contains("runvil replay 1 digest.md --until-after Summarize"));
    }
}

#[test]
fn describe_matches_the_rendered_grade_example() {
    use crate::{DescribeRequest, DescribedCapability, PromptSignature, describe_prompt};

    let (set, _) = PluginSet::builder().build();
    let manual = docs(&set, &["manual/frontmatter"]);
    let header = manual
        .split_once("```yaml\n")
        .unwrap()
        .1
        .split_once("```")
        .unwrap()
        .0;
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("grade.md");
    fs::write(&path, header).unwrap();
    let signature = describe_prompt(DescribeRequest::file(path)).unwrap();
    let reviewer = &signature.models["reviewer"];
    assert!(
        reviewer
            .required_capabilities
            .contains(&DescribedCapability::Vision)
    );
    let json = serde_json::to_value(&signature).unwrap();
    let cli = docs(&set, &["agent/cli"]);
    let example = cli.split_once("the relevant fields are:").unwrap().1;
    let snippet = example
        .split_once("```json\n")
        .unwrap()
        .1
        .split_once("```")
        .unwrap()
        .0;
    let expected: serde_json::Value = serde_json::from_str(snippet).unwrap();
    for role in ["reviewer", "artist", "summarizer"] {
        assert_eq!(
            json["models"][role]["required_capabilities"],
            expected["models"][role]["required_capabilities"]
        );
    }
    assert_eq!(
        serde_json::from_value::<PromptSignature>(json).unwrap(),
        signature
    );
    for topic in ["describe", "agent/mcp-server"] {
        let page = docs(&set, &[topic]);
        assert!(page.contains("models.reviewer.required_capabilities"));
        assert!(page.contains("manual/frontmatter"));
    }
}

#[test]
fn every_command_tool_and_option_resolves() {
    let (set, _) = PluginSet::builder().build();
    let index = docs(&set, &["agent"]);
    for op in operations() {
        assert!(index.contains(&format!("`{}`", op.name)));
        let tool = op.tool_name();
        let page = docs(&set, &[op.name]);
        assert_eq!(docs(&set, &[&tool]), page);
        assert_eq!(docs(&set, &[&format!("agent/{}", op.name)]), page);
        assert!(page.contains(op.description));
        assert!(page.contains(&format!("{tool}(")));
        assert!(page.contains(&format!("runvil daemon {}", op.name)));
        for opt in &op.options {
            assert!(page.contains(opt.help), "{} {}", op.name, opt.name);
            assert!(agent_topic(opt.name).is_some(), "{}", opt.name);
            assert!(agent_topic(&opt.name.replace('_', "-")).is_some());
        }
    }
}

#[test]
fn mixed_topics_validate_misses_before_rendering() {
    let (set, _) = PluginSet::builder().build();
    for (bad, suggestion) in [
        ("replai", "replay"),
        ("runvil_inspec", "runvil_inspect"),
        ("reference/model", "reference/models"),
        ("manual/sectons", "manual/sections"),
        ("agent/replai", "agent/replay"),
    ] {
        let err = render(&set, &["all".into(), "jobs".into(), bad.into()], None).unwrap_err();
        assert_eq!(err.facts[&ErrorFact::Name], bad);
        assert_eq!(err.facts[&ErrorFact::Reason], "help_scope");
        assert!(err.message.contains(&format!("`{suggestion}`")), "{err}");
        assert_eq!(
            err.prose,
            format!("Unknown help topic `{bad}`. Try `{suggestion}`.")
        );
        assert!(!docs(&set, &[suggestion]).is_empty());
    }
}

#[test]
fn exact_pack_and_tool_names_win_and_core_keeps_deduplicating() {
    static ATTACHED: AtomicBool = AtomicBool::new(false);
    struct Replay;
    impl Plugin for Replay {
        const NAME: &'static str = "vendor";
        const VERSION: &'static str = "1";
        const PACKS: &'static [PackInfo] =
            &[PackInfo::new("vendor/replay").help("Custom replay Pack")];

        fn load(_: &str) -> Result<Self, Refusal> {
            Ok(Self)
        }

        fn attach_host(&self, _: &str) -> Result<Option<Box<dyn PluginHost>>, Refusal> {
            ATTACHED.store(true, Ordering::Relaxed);
            Err(Refusal::new("help must stay cold"))
        }
    }

    let (set, _) = PluginSet::builder()
        .with_plugin(runvil_plugin_sdk::entry::<std_plugin::Std>)
        .with_plugin(runvil_plugin_sdk::entry::<Replay>)
        .build();
    let pack = docs(&set, &["replay"]);
    assert!(pack.contains("Custom replay Pack"));
    assert_eq!(docs(&set, &["vendor/replay"]), pack);
    let agent = docs(&set, &["agent/replay"]);
    assert!(agent.contains("runvil_replay"));
    assert_eq!(
        docs(&set, &["std/read"]),
        runvil_harness::help(&set, &[HelpScope::Topic("std/read")]).unwrap()
    );
    assert_eq!(
        docs(
            &set,
            &[
                "reference/var",
                "std/read",
                "replay",
                "engine",
                "std",
                "step",
                "agent/replay"
            ]
        ),
        docs(&set, &["vendor/replay", "engine", "std", "runvil_replay"])
    );
    assert!(!ATTACHED.load(Ordering::Relaxed));
}

#[test]
fn slash_alias_checks_the_full_tool_name_and_propagates_catalog_errors() {
    struct Alias<const BROKEN: bool>;
    impl<const BROKEN: bool> Plugin for Alias<BROKEN> {
        const NAME: &'static str = "alias";
        const VERSION: &'static str = "1";
        const PACKS: &'static [PackInfo] = &[PackInfo::new("vendor/runvil")];

        fn load(_: &str) -> Result<Self, Refusal> {
            Ok(Self)
        }

        fn tools(&self, _: &str) -> Vec<runvil_plugin_sdk::ToolInfo> {
            // The SDK rejects multi-segment names in a static catalog.
            let name = if BROKEN { "nested/cli" } else { "cli" };
            vec![runvil_plugin_sdk::ToolInfo::new(
                name,
                "Vendor tool",
                serde_json::json!({"type":"object"}),
            )]
        }
    }
    let (set, _) = PluginSet::builder()
        .with_plugin(runvil_plugin_sdk::entry::<Alias<false>>)
        .build();
    let page = docs(&set, &["runvil/cli", "runvil/cli"]);
    assert_eq!(
        page,
        runvil_harness::help(&set, &[HelpScope::Topic("runvil/cli")]).unwrap()
    );
    assert!(page.contains("Vendor tool"));
    let nested = render(&set, &["runvil/nested/cli".into()], None).unwrap_err();
    assert_eq!(nested.facts[&ErrorFact::Name], "runvil/nested/cli");
    assert_ne!(docs(&set, &["runvil/cli"]), docs(&set, &["agent/cli"]));
    let (broken, _) = PluginSet::builder()
        .with_plugin(runvil_plugin_sdk::entry::<Alias<true>>)
        .build();
    let error = render(&broken, &["runvil/cli".into()], None).unwrap_err();
    assert_eq!(error, broken.pack_catalog("runvil").unwrap_err());
}

#[test]
fn daemon_reference_distinguishes_handles_from_optional_selectors() {
    for (verb, name, expected) in [
        ("close", "workspace_id", "WORKSPACE_ID"),
        ("get-workspace", "workspace_id", "WORKSPACE_ID"),
        ("run", "workspace_id", "--workspace-id"),
        ("run", "prompt", "PROMPT"),
        ("doc", "topics", "TOPIC..."),
        ("get-job", "job_id", "JOB_ID"),
        ("get-job", "retry_key", "--retry-key"),
    ] {
        let option = operation(verb).unwrap().option(name).unwrap();
        assert_eq!(super::cli_argument(option), expected, "{verb}.{name}");
    }
}

#[test]
fn tool_examples_match_the_catalog() {
    let (set, _) = PluginSet::builder().build();
    let manual = docs(&set, &["all"]);
    for snippet in manual.split('`') {
        let Some((tool, json)) = snippet.strip_suffix(')').and_then(|s| s.split_once('(')) else {
            continue;
        };
        let Some(verb) = tool.strip_prefix("runvil_") else {
            continue;
        };
        let op = operation(&verb.replace('_', "-")).unwrap();
        let mut args: serde_json::Map<String, Value> = serde_json::from_str(json).unwrap();
        if args.get("retry_key").and_then(Value::as_str) == Some("KEY") {
            args.insert(
                "retry_key".into(),
                "241dae51-988c-4cbf-9ba7-f062268afd05".into(),
            );
        }
        assert_eq!(op.validate(&args), Ok(()), "{snippet}");
    }
}

#[tokio::test]
async fn edit_the_quickstart_prompt_after_the_recorded_pause() {
    let (set, _) = PluginSet::builder().build();
    let card = docs(&set, &["prompt"]).replace("\r\n", "\n");
    let (_, body) = card.split_once("````markdown\n").unwrap();
    let (source, _) = body.split_once("````").unwrap();
    let temp = TempDir::new().unwrap();
    let prompt = temp.path().join("hello.md");
    fs::write(&prompt, source).unwrap();
    let mut req = RunRequest::file(&prompt);
    req.plugins.no_default = true;
    req.input = Some(InputSource::Inline("Ada".into()));
    req.model.offline = true;
    req.journal.journal = Some(temp.path().join("runs.db"));
    req.journal.stop = Some(StopCondition::AfterSection {
        section: "Prepare".into(),
        task_id: None,
    });
    let RunOutcome::Paused { run_id, .. } = execute(req.clone()).await.unwrap() else {
        panic!("expected the pause after Prepare");
    };
    fs::write(&prompt, source.replace("Hello,", "Welcome,")).unwrap();
    req.input = None;
    req.journal.stop = None;
    req.journal.replay = Some(ReplaySpec {
        parent_run_id: run_id,
        fork_point: ForkPoint::AfterSection {
            section: "Prepare".into(),
            task_id: None,
            occurrence: 1,
        },
    });
    let RunOutcome::Completed {
        output: Some(output),
        run_id: Some(child),
        ..
    } = execute(req).await.unwrap()
    else {
        panic!("expected an edited child");
    };
    assert_ne!(child, run_id);
    assert_eq!(output.trim(), "Welcome, Ada!");
}

#[test]
fn replay_and_cli_help_explain_upfront_routing_and_retry_after_published_writes() {
    let (set, _) = PluginSet::builder().build();
    let replay = docs(&set, &["agent/replay"]);
    let cli = docs(&set, &["agent/cli"]);

    assert!(
        !replay
            .contains("If model setup fails, correct the settings and replay from the same parent"),
        "{replay}"
    );
    assert!(
        !cli.contains("After verification, Agent prepares current model settings once"),
        "{cli}"
    );
    assert!(replay.contains("up front before replay starts"), "{replay}");
    assert!(cli.contains("up front before replay starts"), "{cli}");
    assert!(replay.contains("before publishing its prefix"), "{replay}");
    assert!(replay.contains("original parent"), "{replay}");
    assert!(replay.contains("unavoidable"), "{replay}");
}

#[test]
fn inline_source_and_stdin_help_is_wired_across_agent_pages() {
    let (set, _) = PluginSet::builder().build();
    let run = docs(&set, &["run"]);
    assert_eq!(docs(&set, &["source"]), run);
    assert_eq!(docs(&set, &["stdin"]), run);
    for topic in ["agent/model-card", "agent/cli", "check", "run"] {
        let page = docs(&set, &[topic]);
        assert!(page.contains("--source"), "{topic}: {page}");
    }
    let cli = docs(&set, &["agent/cli"]);
    assert!(cli.contains("--input-file -"), "{cli}");
    assert!(cli.contains("reject `--source` and `-`"), "{cli}");
}

#[test]
fn schema_and_openapi_help_keywords_resolve_and_document_routes() {
    let (set, _) = PluginSet::builder().build();
    let mcp_server = docs(&set, &["mcp-server"]);
    assert_eq!(docs(&set, &["schema"]), mcp_server);
    assert_eq!(docs(&set, &["openapi"]), mcp_server);
    assert_eq!(docs(&set, &["openapi.json"]), mcp_server);
    assert!(mcp_server.contains("GET /openapi.json"), "{mcp_server}");
    assert!(
        mcp_server.contains("runvil schema [--out PATH]"),
        "{mcp_server}"
    );
    let cli = docs(&set, &["agent/cli"]);
    assert!(cli.contains("runvil schema [--out PATH]"), "{cli}");
    assert!(cli.contains("GET /openapi.json"), "{cli}");
}

#[test]
fn gateway_and_infer_help_keywords_resolve_and_document_single_port_routes() {
    let (set, _) = PluginSet::builder().build();
    let mcp_server = docs(&set, &["mcp-server"]);
    assert_eq!(docs(&set, &["gateway"]), mcp_server);
    assert_eq!(docs(&set, &["infer"]), mcp_server);
    for route in [
        "GET /v1/models",
        "POST /runvil/v1/infer",
        "POST /runvil/v1/search",
        "POST /runvil/v1/shutdown",
        "`Authorization`",
        "`Bearer`",
    ] {
        assert!(
            mcp_server.contains(route),
            "missing `{route}` in {mcp_server}"
        );
    }
    let cli = docs(&set, &["agent/cli"]);
    assert!(cli.contains("/runvil/v1/infer"), "{cli}");
    assert!(cli.contains("/runvil/v1/search"), "{cli}");
}

#[test]
fn no_daemon_keyword_and_default_daemon_routing_help_are_documented() {
    let (set, _) = PluginSet::builder().build();
    let cli = docs(&set, &["agent/cli"]);
    assert_eq!(docs(&set, &["no-daemon"]), cli);
    assert_eq!(docs(&set, &["daemon"]), docs(&set, &["mcp-server"]));
    for topic in ["agent/cli", "agent/mcp-server", "agent/model-card"] {
        let page = docs(&set, &[topic]);
        assert!(page.contains("--no-daemon"), "{topic}: {page}");
        assert!(page.contains("RUNVIL_NO_DAEMON"), "{topic}: {page}");
    }
    assert!(cli.contains("without starting `runvil serve`"), "{cli}");
}

#[test]
fn catalog_and_publish_help_keywords_resolve_and_document_prompt_catalog_mcp() {
    let (set, _) = PluginSet::builder().build();
    let mcp_server = docs(&set, &["mcp-server"]);
    assert_eq!(docs(&set, &["catalog"]), mcp_server);
    assert_eq!(docs(&set, &["catalogs"]), mcp_server);
    for needle in [
        "/mcp/<catalog>",
        "--catalog",
        "--catalog-token",
        "runvil mcp --catalog",
        "runvil mcp --workspace",
        "x-runvil-mcp-catalogs",
    ] {
        assert!(
            mcp_server.contains(needle),
            "missing `{needle}` in {mcp_server}"
        );
    }

    let workspaces = docs(&set, &["workspaces"]);
    assert_eq!(docs(&set, &["publish"]), workspaces);
    assert!(workspaces.contains("publish ="), "{workspaces}");
    assert!(
        workspaces.contains("does not start with `_`"),
        "{workspaces}"
    );

    let cli = docs(&set, &["agent/cli"]);
    assert!(cli.contains("--catalog <slug>=<dir>"), "{cli}");
    assert!(cli.contains("RUNVIL_CATALOG_TOKEN"), "{cli}");
}

#[test]
fn bare_invocation_onboarding_guide_is_documented_in_cli_help() {
    let (set, _) = PluginSet::builder().build();
    let cli = docs(&set, &["agent/cli"]);
    assert!(
        cli.contains(
            "`runvil` with no arguments prints a live, read-only connection and setup guide"
        ),
        "{cli}"
    );
}

#[test]
fn exec_passthrough_is_documented_in_cli_help_and_keywords_resolve() {
    let (set, _) = PluginSet::builder().build();
    let cli = docs(&set, &["agent/cli"]);
    assert_eq!(docs(&set, &["exec"]), cli);
    assert_eq!(docs(&set, &["runvil-exec"]), cli);
    assert_eq!(docs(&set, &["runvil_exec"]), cli);
    for needle in [
        "runvil exec [OPTIONS] [PROMPT | -]",
        "runvil exec resume [--last | <THREAD_ID>] [PROMPT]",
        "rv-assistant exec",
        "RUNVIL_ASSISTANT_BIN",
        "--output-last-message",
        "--json",
    ] {
        assert!(cli.contains(needle), "missing `{needle}` in {cli}");
    }
}
