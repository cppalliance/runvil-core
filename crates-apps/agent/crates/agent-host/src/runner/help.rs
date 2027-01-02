//! One topic lookup for local help, daemon tools and documentation resources.

use std::fmt::Write as _;

use runvil_harness::{HelpPages, HelpScope, PluginSet, plugin::PackDescriptor};
use runvil_types::{Error, ErrorCode, ErrorFact, with_fact};
use serde_json::Value;

use crate::{Operation, OperationOption, OptionKind, operation, operations};

#[cfg(test)]
mod tests;

// Words for a task and preferred pages for options shared by several commands.
// Other options, verbs and tool names come straight from the operation catalog.
const KEYWORDS: &[(&str, &[&str])] = &[
    ("agent", &[]),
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
            "no-daemon",
            "probe-tools",
            "allow-charge",
            "login",
            "auth",
            "credentials",
            "exec",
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
            "schema",
            "openapi",
            "openapi.json",
            "gateway",
            "infer",
            "catalog",
            "catalogs",
        ],
    ),
    ("mcp-client", &["client", "mcp", "outbound", "mcp-servers"]),
    ("check", &["validate", "validation", "syntax"]),
    ("describe", &["signature", "contract", "parameters"]),
    (
        "run",
        &[
            "offline",
            "input",
            "source",
            "stdin",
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
            "publish",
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
            "exec" => Some("cli"),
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

fn resolve<'a>(
    set: &PluginSet,
    raw: &'a str,
    catalog: &HelpPages,
) -> Result<Option<&'a str>, Error> {
    if let Some(topic) = raw.strip_prefix("agent/") {
        return Ok(if catalog.get(raw).is_some() {
            Some(guide_topic(topic))
        } else {
            agent_topic(topic)
        });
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

// A workflow and its command share one page, including generated arguments.
fn guide_topic(name: &str) -> &str {
    match name {
        "workspaces" => "open",
        "jobs" => "get-job",
        _ => name,
    }
}

fn article<'a>(catalog: &'a HelpPages, key: &str) -> Result<&'a runvil_help_pages::Page, Error> {
    catalog.get(key).ok_or_else(|| {
        let mut error = Error::setup("help", format!("missing page `{key}`"));
        error.prose = format!("Missing help page `{key}`. Restore the page and try again.");
        with_fact(error, ErrorFact::Path, key)
    })
}

pub(super) fn render(
    set: &PluginSet,
    topics: &[String],
    supplied: Option<&HelpPages>,
) -> Result<String, Error> {
    let catalog = supplied.unwrap_or_else(|| runvil_help_pages::embedded());
    let mut scopes = Vec::new();
    let mut pages = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    if topics.is_empty() {
        scopes.push(HelpScope::Index);
    }
    for raw in topics.iter().filter(|raw| seen.insert(raw.as_str())) {
        match resolve(set, raw, catalog)? {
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
        match supplied {
            Some(pages) => runvil_harness::help_with_pages(set, &scopes, pages),
            None => runvil_harness::help(set, &scopes),
        }
        .map_err(|error| help_error(error, catalog))?
    };
    if scopes.contains(&HelpScope::Index) {
        let _ = writeln!(out, "- `agent` - {}", article(catalog, "agent")?.summary);
    }
    if scopes.contains(&HelpScope::All) {
        pages.clear();
        pages.push("agent");
        pages.extend(catalog.iter().filter_map(|(key, _)| {
            let name = guide_topic(key.strip_prefix("agent/")?);
            operation(name).is_none().then_some(name)
        }));
        pages.extend(operations().iter().map(|op| op.name));
    }
    for name in pages {
        if !out.is_empty() {
            out.push_str("\n---\n\n");
        }
        if name == "agent" {
            index(&mut out, catalog)?;
        } else if let Some(op) = operation(name) {
            reference(&mut out, op, catalog)?;
        } else {
            out.push_str(&article(catalog, &format!("agent/{name}"))?.body);
        }
    }
    Ok(out)
}

fn index(text: &mut String, catalog: &HelpPages) -> Result<(), Error> {
    text.push_str(&article(catalog, "agent")?.body);
    text.push('\n');
    for (key, page) in catalog.iter().filter(|(key, _)| key.starts_with("agent/")) {
        let _ = writeln!(text, "- `{key}`: {}", page.summary);
    }
    text.push_str("\nCommands:");
    for op in operations() {
        let _ = write!(text, " `{}`", op.name);
    }
    text.push('\n');
    Ok(())
}

fn reference(out: &mut String, op: &Operation, catalog: &HelpPages) -> Result<(), Error> {
    let tool = op.tool_name();
    let _ = writeln!(
        out,
        "# {}: `{}` / `{tool}`\n\n{}\n",
        op.title, op.name, op.description
    );
    match op.name {
        "open" => out.push_str(&article(catalog, "agent/workspaces")?.body),
        "replay" => out.push_str(&article(catalog, "agent/replay")?.body),
        "get-job" => out.push_str(&article(catalog, "agent/jobs")?.body),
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
    Ok(())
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
            "Use `runvil hello.md --check` (or `--source \"<markdown>\"` / `-`) locally. Every linked prompt needs `runvil: 0`. Supply `input` to validate actual arguments. Checking skips execution and recording. An `offline` run still executes Lua, tools and writes. For static signature inspection without Plugins or sample input use `describe`. For a complete file, request `quickstart`.",
        ),
        "describe" => (
            "grade.md",
            r#"{"prompt":"grade.md"}"#,
            "Run `runvil describe grade.md` locally for free, even offline. For inline text use `--source \"<markdown>\"` or `-` for stdin. For a collection use `--workspace DIR <FILE.md>`. In the `manual/frontmatter` example, `models.reviewer.required_capabilities` combines the needs of every linked prompt. See `agent/cli` for the JSON result and how to choose a model. CLI and MCP return the same `args` schema, `models` with descriptions and source locations, required `packs` and `linked_prompts`. To also verify installed Packs and sample `input`, use `check`.",
        ),
        "run" => (
            "hello.md --input Ada --offline",
            r#"{"prompt":"hello.md","input":"Ada","offline":true}"#,
            "Use `runvil hello.md --input Ada --offline` (or `--source \"<markdown>\"` / `-`) locally. Request `quickstart` for the file. For a live run replace `offline` with `model` or role bindings (see `models`). For static validation use `check`. For a collection see `workspaces`.\n\nSet `journal` to keep a recording. Save a private `retry_key` before submitting work you might need to recover. If the reply is lost, use `runvil_get_job` with that key. See `jobs` for recovery and cancellation.",
        ),
        "doc" => (
            "quickstart replay",
            r#"{"topics":["quickstart","replay"]}"#,
            "Use `runvil doc` locally or `runvil_doc({})` for the connected daemon's index. A resource such as `runvil://docs/replay` gives the same page as the tool. Exact Pack names win over Agent keywords. Use `agent/replay` to select the command. One unknown topic rejects the whole request.",
        ),
        "models" => (
            "--provider openai",
            r#"{"provider":"openai"}"#,
            "Use `describe` to see what each role needs for free. Compare those needs with `runvil models --json` and check `deprecation.status` before assigning `roles` such as `{\"fast\":\"openai/gpt-5.4-mini\"}`. Use `runvil_models({\"discover\":false})` for current assignments only. MCP cannot start the separate tool calling test, which may cost money. See `agent/cli` for that test, `agent/mcp-server` for HTTP and `reference/models` for Lua selection and reasoning controls.",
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

fn help_error(mut error: Error, catalog: &HelpPages) -> Error {
    if error.code != ErrorCode::InvalidValue || error.facts.contains_key(&ErrorFact::Path) {
        return error;
    }
    let Some(name) = error.facts.get(&ErrorFact::Name).and_then(Value::as_str) else {
        return error;
    };
    if let Some(topic) = suggestion(name, catalog) {
        let _ = write!(error.message, "; did you mean `{topic}`?");
        error.prose = format!("Unknown help topic `{name}`. Try `{topic}`.");
    } else if name.starts_with("agent/") {
        error.prose = format!("Unknown help topic `{name}`. See `agent` for available topics.");
    }
    with_fact(error, ErrorFact::Reason, "help_scope")
}

fn suggestion(raw: &str, catalog: &HelpPages) -> Option<String> {
    let forced = raw.strip_prefix("agent/");
    let name = forced.unwrap_or(raw);
    let name = name.strip_prefix("--").unwrap_or(name);
    if name.is_empty() || name.len() > 64 {
        return None;
    }
    let mut choices: Vec<_> = catalog
        .iter()
        .filter_map(|(key, _)| {
            if forced.is_some() {
                key.strip_prefix("agent/").map(str::to_owned)
            } else {
                (!key.starts_with("plugins/")).then(|| key.to_owned())
            }
        })
        .collect();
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
        .map(|(_, key)| {
            if forced.is_some() {
                format!("agent/{key}")
            } else {
                key
            }
        })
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
