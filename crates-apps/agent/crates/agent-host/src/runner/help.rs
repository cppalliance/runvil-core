//! One topic lookup for local help, daemon tools and documentation resources.

use std::fmt::Write as _;

use runvil_harness::{HelpScope, PluginSet, plugin::PackDescriptor};
use runvil_types::{Error, ErrorCode, ErrorFact, with_fact};
use serde_json::Value;

use crate::{Operation, OperationOption, OptionKind, operation, operations};

#[cfg(test)]
mod tests;

const GUIDES: &[(&str, &str)] = &[
    ("model-card", include_str!("../../../../docs/model-card.md")),
    ("cli", include_str!("../../../../docs/cli.md")),
    ("mcp-server", include_str!("../../../../docs/mcp-server.md")),
    ("mcp-client", include_str!("../../../../docs/mcp-client.md")),
];

// Words for a task and preferred pages for options shared by several commands.
// Other options, verbs and tool names come straight from the operation catalog.
const KEYWORDS: &[(&str, &[&str])] = &[
    ("index", &["help", "topics"]),
    (
        "model-card",
        &[
            "quickstart",
            "quick-start",
            "prompt",
            "author",
            "authoring",
            "example",
            "examples",
            "hello",
            "greeting",
            "salutation",
            "help-model",
        ],
    ),
    (
        "cli",
        &[
            "runvil/cli",
            "commands",
            "flags",
            "options",
            "login",
            "auth",
            "credentials",
        ],
    ),
    (
        "mcp-server",
        &[
            "server",
            "serve",
            "daemon",
            "service",
            "stdio",
            "http",
            "tasks",
            "mcp-tasks",
            "task-id",
            "taskid",
            "mcp-name",
            "headers",
        ],
    ),
    (
        "mcp-client",
        &["client", "mcp", "outbound", "mcp-servers", "engine/mcp"],
    ),
    ("check", &["validate", "validation", "syntax"]),
    (
        "run",
        &[
            "offline",
            "input",
            "source",
            "output",
            "workdir",
            "include-dir",
            "include-dirs",
            "trace",
            "timeout",
            "timeout-seconds",
        ],
    ),
    (
        "open",
        &[
            "workspace",
            "workspaces",
            "workspace-id",
            "directory",
            "runvil.toml",
        ],
    ),
    ("models", &["model", "role", "roles", "provider"]),
    (
        "replay",
        &[
            "debug",
            "debugging",
            "breakpoint",
            "breakpoints",
            "pause",
            "paused",
            "step",
            "continue",
            "resume",
            "edit",
            "stop-before",
            "stop-after",
            "step-effect",
            "step-section",
        ],
    ),
    (
        "get-job",
        &[
            "job",
            "jobs",
            "job-id",
            "background",
            "status",
            "attach",
            "poll",
            "retry",
            "retry-key",
            "idempotency",
            "recover",
            "recovery",
            "lost",
            "lost-reply",
            "lost-receipt",
            "missing-reply",
            "missing-receipt",
            "receipt",
            "reconnect",
            "reconnecting",
            "disconnect",
            "disconnected",
            "wait",
            "wait-seconds",
        ],
    ),
    ("cancel", &["cancellation"]),
    ("inspect", &["run-id", "inspection", "failure", "view"]),
    ("runs", &["journal", "record", "recording", "recordings"]),
    ("export", &["dump-store"]),
];

fn agent_topic(raw: &str) -> Option<&'static str> {
    let word = raw.strip_prefix("--").unwrap_or(raw);
    if let Some(tool) = word
        .strip_prefix("runvil_")
        .or_else(|| word.strip_prefix("runvil-"))
    {
        return match tool {
            "step" | "continue" => Some("replay"),
            _ => operation(&tool.replace('_', "-")).map(|op| op.name),
        };
    }
    let key = word
        .split_whitespace()
        .collect::<Vec<_>>()
        .join("-")
        .replace('_', "-");
    if let Some(op) = operation(&key) {
        return Some(op.name);
    }
    if let Some(&(topic, _)) = KEYWORDS
        .iter()
        .find(|(topic, words)| *topic == key || words.contains(&key.as_str()))
    {
        return Some(topic);
    }
    let field = word.replace('-', "_");
    operations()
        .iter()
        .find(|op| op.options.iter().any(|opt| opt.name == field))
        .map(|op| op.name)
}

fn resolve(set: &PluginSet, raw: &str) -> Result<Option<&'static str>, Error> {
    if let Some(topic) = raw.strip_prefix("agent/") {
        return Ok(agent_topic(topic));
    }
    let Some(topic) = agent_topic(raw) else {
        return Ok(None);
    };
    // Leave reserved scopes and exact Pack names to Core. A slash alias
    // can also name a tool, including one with a multi-segment name.
    if !matches!(HelpScope::from(raw), HelpScope::Topic(_)) || set.pack(raw).is_some() {
        return Ok(None);
    }
    if let Some((pack, name)) = raw.split_once('/')
        && let Some(id) = set.pack(pack).and_then(PackDescriptor::pack_id)
        && set
            .pack_catalog(id.as_str())?
            .tools
            .iter()
            .any(|tool| tool.name == name)
    {
        return Ok(None);
    }
    Ok(Some(topic))
}

pub(super) fn render(set: &PluginSet, topics: &[String]) -> Result<String, Error> {
    let mut scopes = Vec::new();
    let mut pages = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    if topics.is_empty() {
        scopes.push(HelpScope::Index);
    }
    for raw in topics.iter().filter(|raw| seen.insert(raw.as_str())) {
        match resolve(set, raw)? {
            None => scopes.push(HelpScope::from(raw.as_str())),
            Some("index") => scopes.push(HelpScope::Index),
            Some(page) if !pages.contains(&page) => pages.push(page),
            Some(_) => {}
        }
    }

    // Send all Core scopes together: it validates even the ones subsumed by
    // `all` and deduplicates Engine, Pack and tool references in either order.
    let mut out = if scopes.is_empty() {
        String::new()
    } else {
        runvil_harness::help(set, &scopes).map_err(help_error)?
    };
    if scopes.contains(&HelpScope::Index) {
        out.push_str("\n## Agent commands\n");
        out.push_str(&index());
    }
    let all = scopes.contains(&HelpScope::All);
    if all {
        pages.clear();
        pages.extend(GUIDES.iter().map(|&(name, _)| name));
        pages.extend(operations().iter().map(|op| op.name));
    } else if scopes.iter().any(|s| {
        matches!(
            s,
            HelpScope::Engine | HelpScope::Topic("runvil/engine" | "engine/models")
        )
    }) {
        out.push_str("\nFor available model IDs and role bindings, request `models` (`agent/models` if a Pack owns the name).\n");
    }
    for name in pages {
        if !out.is_empty() {
            out.push_str("\n---\n\n");
        }
        if let Some(op) = operation(name) {
            reference(&mut out, op);
        } else if let Some(&(_, guide)) = GUIDES.iter().find(|&&(key, _)| key == name) {
            if name == "cli" {
                out.push_str(if all { "### " } else { "# " });
                out.push_str("`runvil/cli` (documentation only)\n\n");
            }
            out.push_str(guide);
        }
    }
    Ok(out)
}

fn index() -> String {
    let mut text = String::from(
        "\nUse `runvil doc TOPIC`, `runvil_doc({\"topics\":[\"TOPIC\"]})` or `runvil://docs/TOPIC`.\n\n\
         - Write a `prompt`: `quickstart` (`model-card`), `engine/language`, `practices`.\n\
         - `validate` with `check`. `offline` runs Lua and can write. See `workspaces` for a directory.\n\
         - `debug`: record, inspect a breakpoint, `step` or `continue` with `replay`.\n\
         - `jobs`: status, cancellation and retry keys for lost replies. MCP Tasks are optional.\n\
         - `models` lists IDs. `engine/models` explains Lua.\n\
         - `mcp-server` connects editors. `mcp` calls other servers from Lua (`mcp-client` settings).\n\
         - `cli` or `runvil/cli` (documentation only). Try a verb, tool (`runvil_replay`) or option (`until_before`). Use `agent/replay` if a Pack has the same name.\n\n\
         Commands:",
    );
    for op in operations() {
        let _ = write!(text, " `{}`", op.name);
    }
    text.push('\n');
    text
}

fn reference(out: &mut String, op: &Operation) {
    let tool = op.tool_name();
    let _ = writeln!(
        out,
        "# {}: `{}` / `{tool}`\n\n{}\n",
        op.title, op.name, op.description
    );
    match op.name {
        "open" => out.push_str(include_str!("../../../../docs/workspaces.md")),
        "replay" => out.push_str(include_str!("../../../../docs/replay.md")),
        "get-job" => out.push_str(include_str!("../../../../docs/jobs.md")),
        _ => {
            let (args, json, notes) = example(op.name);
            let _ = writeln!(
                out,
                "- `runvil daemon {} {args}`\n- `{tool}({json})`\n\n{notes}",
                op.name
            );
        }
    }
    out.push_str("\n## Daemon arguments (CLI / MCP)\n\n");
    for opt in &op.options {
        let cli = cli_argument(opt);
        let required = if opt.required { " (required)" } else { "" };
        let _ = write!(out, "- `{cli}` / `{}`{required}: {}", opt.name, opt.help);
        match opt.kind {
            OptionKind::Choice(choices) => {
                let _ = write!(out, " Choose {}.", choices.join(" or "));
            }
            OptionKind::Integer { min, max, default } => {
                if max < i64::MAX.cast_unsigned() {
                    let _ = write!(out, " Range: {min} to {max}.");
                } else if min > 0 {
                    let _ = write!(out, " Minimum: {min}.");
                }
                if let Some(default) = default {
                    let _ = write!(out, " Default: {default}.");
                }
            }
            OptionKind::Boolean { default: true } => out.push_str(" Default: true."),
            _ => {}
        }
        out.push('\n');
    }
}

fn cli_argument(option: &OperationOption) -> String {
    if !option.is_shell_positional() {
        format!("--{}", option.name.replace('_', "-"))
    } else if option.name == "topics" {
        "TOPIC...".into()
    } else {
        option.name.to_ascii_uppercase()
    }
}

// Shell arguments, equivalent MCP object, then the next decision for the caller.
fn example(verb: &str) -> (&'static str, &'static str, &'static str) {
    match verb {
        "check" => (
            "hello.md",
            r#"{"prompt":"hello.md"}"#,
            "Use `runvil hello.md --check` locally. Every linked prompt needs `runvil: 0`. Supply `input` to validate actual arguments. Checking skips execution and recording. An `offline` run still executes Lua, tools and writes. For a complete file, request `quickstart`.",
        ),
        "run" => (
            "hello.md --input Ada --offline",
            r#"{"prompt":"hello.md","input":"Ada","offline":true}"#,
            "Use `runvil hello.md --input Ada --offline` locally. Request `quickstart` for the file. For a live run replace `offline` with `model` or role bindings (see `models`). For static validation use `check`. For a collection see `workspaces`.\n\nSet `journal` to keep a recording. Save a private `retry_key` before submitting work you might need to recover. If the reply is lost, use `runvil_get_job` with that key. See `jobs` for recovery and cancellation.",
        ),
        "doc" => (
            "quickstart replay",
            r#"{"topics":["quickstart","replay"]}"#,
            "Use `runvil doc` locally or `runvil_doc({})` for the connected daemon's index. A resource such as `runvil://docs/replay` gives the same page as the tool. Exact Pack names win over Agent keywords. Use `agent/replay` to select the command. One unknown topic rejects the whole request.",
        ),
        "models" => (
            "--provider openai",
            r#"{"provider":"openai"}"#,
            "Use `runvil models` locally. Choose an available `endpoint/model` for `model`, or bind `roles` such as `{\"fast\":\"gemini/gemini-2.5-flash\"}`. Use `runvil_models({\"discover\":false})` for current bindings only. For Lua selection and reasoning controls request `engine/models`.",
        ),
        "inspect" => (
            "7 --journal runs.db --manifest --rounds --tail 3",
            r#"{"journal":"runs.db","run_id":7,"manifest":true,"rounds":true,"tail":3}"#,
            "Use the returned `journal` and `run_id` (7 here). For a pause set `at` to `pause_seq` to exclude cleanup. Request `details` for payloads or `read_store` for one file, e.g. `0:draft.md`. Treat previews as sensitive. See `runs` to find IDs, `export` for original files and `replay` to resume or test an edit.",
        ),
        "runs" => (
            "--journal runs.db",
            r#"{"journal":"runs.db"}"#,
            "Record with `runvil hello.md --offline --journal runs.db` or `runvil_run({\"prompt\":\"hello.md\",\"offline\":true,\"journal\":\"runs.db\"})`. Keep the resolved path. Use `runvil_inspect({\"journal\":\"runs.db\",\"run_id\":7})` with the actual ID. A `:memory:` journal lasts one execution. To check background work request `jobs`.",
        ),
        "export" => (
            "7 snapshot --journal runs.db",
            r#"{"journal":"runs.db","run_id":7,"directory":"snapshot"}"#,
            "Use a fresh private directory. Matching files count as exported. A conflict stops the export without overwriting the file. Earlier writes remain. Inspect the destination before retrying in an empty directory. For read-only, redacted previews use `inspect` with `store` or `vfs`.",
        ),
        "get-workspace" => (
            "WORKSPACE_ID",
            r#"{"workspace_id":"WORKSPACE_ID"}"#,
            "Substitute the handle from `runvil_open`. Use a listed name as `prompt` with the same `workspace_id`. Open the directory again to pick up edits. See `workspaces`.",
        ),
        "close" => (
            "WORKSPACE_ID",
            r#"{"workspace_id":"WORKSPACE_ID"}"#,
            "Substitute the handle from `runvil_open`. To stop a job use `cancel` with its `job_id`. See `workspaces` to reopen after edits.",
        ),
        "cancel" => (
            "JOB_ID",
            r#"{"job_id":"JOB_ID"}"#,
            "Substitute the job handle. Cancellation requested is not confirmation. Poll `runvil_get_job({\"job_id\":\"JOB_ID\",\"wait_seconds\":25})` or `runvil daemon get-job JOB_ID --wait-seconds 25` until terminal. Work may already have finished or written files. For a lost submission see `jobs`.",
        ),
        _ => unreachable!("each shared command has an example"),
    }
}

fn help_error(mut error: Error) -> Error {
    if error.code != ErrorCode::InvalidValue {
        return error;
    }
    if let Some(name) = error.facts.get(&ErrorFact::Name).and_then(Value::as_str)
        && let Some(topic) = suggestion(name)
    {
        let _ = write!(error.message, "; did you mean `{topic}`?");
    }
    error.prose.push_str(
        " Agent topics include quickstart, cli, workspaces, jobs, replay and mcp-server.",
    );
    with_fact(error, ErrorFact::Reason, "help_scope")
}

fn suggestion(raw: &str) -> Option<String> {
    let name = raw.strip_prefix("agent/").unwrap_or(raw);
    let name = name.strip_prefix("--").unwrap_or(name);
    if name.is_empty() || name.len() > 64 {
        return None;
    }
    let mut choices = vec![String::from("engine/language")];
    choices.extend(
        runvil_harness::engine_global_docs()
            .iter()
            .map(|(id, _)| format!("engine/{id}")),
    );
    for op in operations() {
        choices.extend([op.name.to_owned(), op.tool_name()]);
        choices.extend(op.options.iter().map(|opt| opt.name.to_owned()));
    }
    for &(page, aliases) in KEYWORDS {
        choices.push(page.to_owned());
        choices.extend(aliases.iter().map(|&word| word.to_owned()));
    }
    choices
        .into_iter()
        .map(|key| (distance(name, &key), key))
        .filter(|(cost, _)| *cost <= 2)
        .min_by_key(|(cost, _)| *cost)
        .map(|(_, key)| key)
}

// Topic identifiers are ASCII. Bound the input above before computing edit distance.
fn distance(name: &str, key: &str) -> usize {
    let mut row: Vec<_> = (0..=key.len()).collect();
    for (i, a) in name.bytes().enumerate() {
        let mut previous = i;
        row[0] = i + 1;
        for (j, b) in key.bytes().enumerate() {
            let cost = (row[j].min(row[j + 1]) + 1).min(previous + usize::from(a != b));
            previous = row[j + 1];
            row[j + 1] = cost;
        }
    }
    row[key.len()]
}
