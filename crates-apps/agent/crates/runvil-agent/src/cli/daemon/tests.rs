//! Check the real shell tree against the same declarations used for tools/list.

use std::collections::BTreeSet;

use super::*;
use crate::cli::{self, ParseOutcome};

const KEY: &str = "00010203-0405-4607-8809-0a0b0c0d0e0f";

fn parse_daemon(args: &[&str]) -> DaemonArgs {
    let command_line = std::iter::once("daemon").chain(args.iter().copied());
    let ParseOutcome::Daemon(call) = cli::parse(command_line).unwrap() else {
        panic!("expected daemon call");
    };
    *call
}

#[test]
fn implicit_run_follows_the_registered_commands_and_aliases() {
    let cmd = cli::command().subcommand(Command::new("new-verb").alias("shortcut"));
    for name in ["new-verb", "shortcut"] {
        let (argv, _) = cli::prepare_argv(&cmd, vec![name.to_owned()]);
        assert_eq!(argv, ["runvil", "new-verb"]);
    }
    let (argv, _) = cli::prepare_argv(&cmd, vec!["new-verb.md".into()]);
    assert_eq!(argv, ["runvil", "run", "new-verb.md"]);
}

#[test]
fn daemon_tree_matches_the_catalog_in_both_directions() {
    let root = cli::command();
    root.clone().debug_assert();
    let daemon = root.find_subcommand("daemon").unwrap();
    let verbs: BTreeSet<_> = daemon.get_subcommands().map(Command::get_name).collect();
    assert_eq!(
        verbs,
        agent_host::operations().iter().map(|op| op.name).collect()
    );
    for op in agent_host::operations() {
        let cmd = daemon.find_subcommand(op.name).unwrap();
        let mut ids: BTreeSet<_> = cmd
            .get_arguments()
            .map(|arg| arg.get_id().as_str())
            .collect();
        for option in &op.options {
            assert!(ids.remove(option.name), "{}.{}", op.name, option.name);
            let arg = cmd
                .get_arguments()
                .find(|arg| arg.get_id() == option.name)
                .unwrap();
            assert_eq!(arg.is_required_set(), option.required);
            assert_eq!(
                arg.get_long().is_none(),
                option.is_shell_positional(),
                "{}.{}",
                op.name,
                option.name
            );
            if let Some(long) = arg.get_long() {
                assert_eq!(long, option.name.replace('_', "-"));
            }
            let defaults: Vec<_> = arg
                .get_default_values()
                .iter()
                .map(|s| s.to_string_lossy().into_owned())
                .collect();
            assert_eq!(
                defaults,
                option
                    .default_value()
                    .iter()
                    .map(Value::to_string)
                    .collect::<Vec<_>>()
            );
            check_argument(arg, option);
        }
        let mut extras = BTreeSet::from(["error_format", "json"]);
        if op.option("input").is_some() {
            extras.insert("input_file");
        }
        if op.option("prompt").is_some() {
            extras.insert("prompt_flag");
        }
        assert_eq!(ids, extras, "{}", op.name);
    }
}

fn check_argument(arg: &Arg, option: &OperationOption) {
    let parse_one = |raw: &str| {
        let flag = arg.get_long().map(|name| format!("--{name}={raw}"));
        Command::new("probe")
            .arg(arg.clone())
            .try_get_matches_from(["probe", flag.as_deref().unwrap_or(raw)])
    };
    let (raw, expected) = match option.kind {
        OptionKind::Text => (String::from("text"), json!("text")),
        OptionKind::Input => (String::from(r#"{"a":1}"#), json!({"a":1})),
        OptionKind::Uuid => (KEY.to_owned(), json!(KEY)),
        OptionKind::Roles => ("FAST=local/m".into(), json!({"fast":"local/m"})),
        OptionKind::Strings => ("word".into(), json!(["word"])),
        OptionKind::Choice(values) => {
            let choices = arg.get_possible_values();
            assert_eq!(
                choices
                    .iter()
                    .map(clap::builder::PossibleValue::get_name)
                    .collect::<Vec<_>>(),
                values
            );
            assert!(parse_one("invalid").is_err());
            (values[0].to_owned(), json!(values[0]))
        }
        OptionKind::Integer { min, max, .. } => {
            assert!(parse_one(&min.to_string()).is_ok());
            if let Some(n) = min.checked_sub(1) {
                assert!(parse_one(&n.to_string()).is_err());
            }
            if let Some(n) = max.checked_add(1) {
                assert!(parse_one(&n.to_string()).is_err());
            }
            (max.to_string(), json!(max))
        }
        OptionKind::Boolean { default } => {
            assert!(parse_one("invalid").is_err());
            ((!default).to_string(), json!(!default))
        }
    };
    let args = parse_one(&raw).unwrap();
    assert_eq!(
        argument_value(&args, option).unwrap(),
        expected,
        "{}",
        option.name
    );
}

#[test]
fn documented_positionals_and_explicit_controls_reach_the_wire() {
    let call = parse_daemon(&[
        "replay",
        "7",
        "main.md",
        "--workspace-id",
        "snapshot",
        "--journal",
        "runs.db",
        "--step",
        "effect",
        "--until-record",
        "0",
        "--offline",
        "--wait-seconds",
        "0",
        "--role",
        " FAST = local/model ",
        "--timeout",
        "3",
        "--retry-key",
        KEY,
        "--json",
        "--error-format",
        "json",
    ]);
    assert_eq!(call.verb, "replay");
    assert!(call.json);
    assert_eq!(call.error_format, ErrorFormat::Json);
    assert_eq!(
        Value::Object(call.arguments),
        json!({
            "run_id":7, "prompt":"main.md", "workspace_id":"snapshot",
            "journal":path::absolute("runs.db").unwrap(), "step":"effect", "until_record":0,
            "offline":true, "wait_seconds":0, "roles":{"fast":"local/model"},
            "timeout_seconds":3, "retry_key":KEY
        })
    );
    let export = parse_daemon(&["export", "1", "snapshot", "--journal", "runs.db"]);
    assert_eq!(
        export.arguments["directory"],
        json!(path::absolute("snapshot").unwrap())
    );
    assert_eq!(parse_daemon(&["get-job", "job"]).arguments["job_id"], "job");
    assert_eq!(
        parse_daemon(&["get-job", "--retry-key", KEY]).arguments["retry_key"],
        KEY
    );
    assert_eq!(
        parse_daemon(&["get-workspace", "w"]).arguments["workspace_id"],
        "w"
    );
    assert_eq!(
        parse_daemon(&["doc", "cli", "step"]).arguments["topics"],
        json!(["cli", "step"])
    );
    assert_eq!(
        parse_daemon(&["models", "--discover", "false"]).arguments["discover"],
        false
    );
}

#[test]
fn caller_paths_are_absolute_without_granting_disk_access() {
    let call = parse_daemon(&[
        "run",
        "--prompt",
        "hello.md",
        "--input",
        "Ada",
        "--include-dir",
        "prompts",
        "--prompts-dir",
        "shared",
        "--journal",
        ":memory:",
        "-o",
        "result.md",
        "--trace",
        "events.jsonl",
        "--dump-store",
        "snapshot",
    ]);
    assert_eq!(
        Value::Object(call.arguments),
        json!({
            "prompt":path::absolute("hello.md").unwrap(), "input":"Ada",
            "include_dirs":[path::absolute("prompts").unwrap(), path::absolute("shared").unwrap()],
            "journal":":memory:", "output":path::absolute("result.md").unwrap(),
            "trace":path::absolute("events.jsonl").unwrap(), "dump_store":path::absolute("snapshot").unwrap(),
        })
    );
    let workspace = parse_daemon(&["check", "named.md", "--workspace", "collection"]);
    assert_eq!(workspace.arguments["prompt"], "named.md");
    assert_eq!(
        workspace.arguments["workspace"],
        json!(path::absolute("collection").unwrap())
    );
    let inspect = parse_daemon(&[
        "inspect",
        "3",
        "--journal",
        "j",
        "--read-store",
        "0:note",
        "--read-vfs",
        "/raw",
    ]);
    assert_eq!(inspect.arguments["read_store"], "0:note");
    assert_eq!(inspect.arguments["read_vfs"], "/raw");
    let project = path::absolute("project").unwrap();
    let with_workdir = parse_daemon(&[
        "run",
        "prompt.md",
        "--workdir",
        "project",
        "--journal",
        "runs.db",
    ]);
    assert_eq!(with_workdir.arguments["workdir"], json!(project));
    assert_eq!(
        with_workdir.arguments["prompt"],
        json!(project.join("prompt.md"))
    );
    assert_eq!(
        with_workdir.arguments["journal"],
        json!(project.join("runs.db"))
    );
}

#[test]
fn file_and_stdin_values_are_read_by_the_caller() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("input.json");
    fs::write(&file, r#"{"name":"Ada"}"#).unwrap();
    let call = parse_daemon(&["run", "p.md", "--input-file", file.to_str().unwrap()]);
    assert_eq!(call.arguments["input"], json!({"name":"Ada"}));
    assert!(!call.arguments.contains_key("input_file"));
    let op = agent_host::operation("run").unwrap();
    let mut args = Map::from_iter([("prompt".into(), json!("-"))]);
    resolve_input(&mut args, None, op, "## Hello".as_bytes()).unwrap();
    assert_eq!(args["source"], "## Hello");
    assert!(!args.contains_key("prompt"));
    let stdin = Some(&InputSource::Stdin);
    resolve_input(&mut args, stdin, op, r#"{"n":1}"#.as_bytes()).unwrap();
    assert_eq!(args["input"], json!({"n":1}));
    assert!(resolve_input(&mut args, stdin, op, "[]".as_bytes()).is_err());
}

#[test]
fn daemon_groups_repeated_members_without_flattening_inline_arrays() {
    let call = parse_daemon(&[
        "run",
        "p.md",
        "--role",
        " Fast = a/m",
        "--role",
        "empty=[]",
        "--role",
        r#"fast={"model":"a/m","effort":"high"}"#,
        "--role",
        r#"single=["b/m"]"#,
        "--role",
        "fast=c/m",
    ]);
    assert_eq!(
        call.arguments["roles"],
        json!({
            "fast":["a/m",{"model":"a/m","effort":"high"},"c/m"],
            "empty":[], "single":["b/m"]
        })
    );
}

#[test]
fn invalid_controls_and_local_administration_never_dispatch() {
    for args in [
        &["get-job"][..],
        &["get-job", "job", "--retry-key", KEY],
        &["run", "-", "--input-file", "-"],
        &["run", "p.md", "--step", "bad"],
        &["run", "p.md", "--step", "section", "--stop-after", "A"],
        &["run", "p.md", "--offline=bad"],
        &["run", "p.md", "--trace", "-"],
        &["run", "p.md", "--role", "default=a", "--role", "DEFAULT=b"],
        &["run", "p.md", "--role", "default=[]"],
        &["run", "p.md", "--role", "fast=[]", "--role", "FAST=b"],
        &["run", "p.md", "--role", "fast=a", "--role", "FAST=[]"],
        &["run", "p.md", "--role", "fast=[]", "--role", "FAST=[]"],
        &["run", "p.md", "--no-keyring"],
        &["check", "p.md", "--plugin", "library"],
        &["replay", "7"],
        &["replay", "7", "--journal", "j", "--occurrence", "2"],
        &[
            "inspect",
            "7",
            "--journal",
            "j",
            "--events",
            "--tail",
            "201",
        ],
        &["inspect", "7", "--journal", "j", "--tail", "1"],
        &["models", "--discover=false", "--provider", "p"],
        &["service", "stop"],
    ] {
        let argv = std::iter::once("daemon").chain(args.iter().copied());
        assert!(cli::parse(argv).is_err(), "{args:?}");
    }
}
