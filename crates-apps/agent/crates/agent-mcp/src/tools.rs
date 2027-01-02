//! Runvil tool dispatch.

mod workspaces;

use std::collections::BTreeMap;
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use agent_auth::{CredentialStore, discover_models};
use agent_host::{
    Diagnostic, ExitKind, InputSource, JournalOptions, ModelOptions, Operation, Origin, Redactor,
    ReplaySpec, RoleAssignment, RunOutcome, RunRequest, SharedRuntime, TraceTarget,
    export_recording, inspect_recording, list_runs_json,
};
use runvil_harness::harness::RunId;
use runvil_harness_journal::{ForkPoint, StopCondition};
use runvil_types::{Error, ErrorFact};
use serde_json::{Map, Value, json};
use tokio::sync::mpsc;

use crate::error::diagnostic_payload;
use crate::jobs::{AdmissionError, JobRegistry, JobSpec, ProgressFrame, Retry, TaskScope};
use crate::resources;

type Args = Map<String, Value>;

#[derive(Clone)]
pub(crate) struct ToolContext {
    pub(crate) runtime: SharedRuntime,
    pub(crate) workspaces: Arc<workspaces::Workspaces>,
    pub(crate) jobs: Arc<JobRegistry>,
    pub(crate) no_keyring: bool,
    pub(crate) default_search_rps: Option<f64>,
    pub(crate) default_max_concurrency: Option<std::num::NonZeroUsize>,
    pub(crate) credentials_dir: Option<PathBuf>,
}

#[derive(Debug)]
pub(crate) struct ToolOutcome {
    pub(crate) payload: Value,
    pub(crate) is_error: bool,
}

impl ToolOutcome {
    fn ok(payload: Value) -> Self {
        Self {
            payload,
            is_error: false,
        }
    }

    pub(crate) fn diagnostic(diag: &Diagnostic, redactor: &Redactor) -> Self {
        Self {
            is_error: true,
            payload: diagnostic_payload(diag, redactor),
        }
    }

    pub(crate) fn err(code: &str, message: impl Into<String>, fix: &str) -> Self {
        let diag = Diagnostic::new(ExitKind::UsageOrCheck, code, message, "", fix);
        Self::diagnostic(&diag, &Redactor::default())
    }

    fn invalid(message: String) -> Self {
        Self::err(
            "cli.usage",
            message,
            "Use runvil_doc with the tool name for its arguments.",
        )
    }

    fn missing_job() -> Self {
        Self::err(
            "job.not_found",
            "This daemon could not find the job. The request may still be arriving or the job may have expired.",
            "Check the original daemon, recording and side effects before repeating work.",
        )
    }
}

fn string<'a>(args: &'a Args, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str)
}

fn strings(args: &Args, key: &str) -> Vec<String> {
    args.get(key)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect()
}

fn number(args: &Args, key: &str) -> Option<u64> {
    args.get(key).and_then(Value::as_u64)
}

fn stop_condition(args: &Args) -> Option<StopCondition> {
    let task_id = string(args, "task").map(str::to_owned);
    if let Some(section) = string(args, "stop_before") {
        return Some(StopCondition::BeforeSection {
            section: section.into(),
            task_id,
        });
    }
    if let Some(section) = string(args, "stop_after") {
        return Some(StopCondition::AfterSection {
            section: section.into(),
            task_id,
        });
    }
    match string(args, "step") {
        Some("section") => Some(StopCondition::NextSection { task_id }),
        Some("effect") => Some(StopCondition::NextEffect { task_id }),
        _ => None,
    }
}

fn replay_spec(args: &Args) -> Option<ReplaySpec> {
    let parent_run_id = RunId::from_raw(args.get("run_id")?.as_i64()?);
    let task_id = string(args, "until_task").map(str::to_owned);
    let count = |key| number(args, key).and_then(|n| usize::try_from(n).ok());
    let occurrence = count("occurrence").unwrap_or(1);
    let fork_point = if let Some(section) = string(args, "until_before") {
        ForkPoint::BeforeSection {
            section: section.into(),
            task_id,
            occurrence,
        }
    } else if let Some(section) = string(args, "until_after") {
        ForkPoint::AfterSection {
            section: section.into(),
            task_id,
            occurrence,
        }
    } else {
        count("until_record").map_or(ForkPoint::PauseOrEnd, ForkPoint::Record)
    };
    Some(ReplaySpec {
        parent_run_id,
        fork_point,
    })
}

impl ToolContext {
    pub(crate) async fn dispatch(
        &self,
        op: &Operation,
        args: Args,
        progress: Option<&mpsc::Sender<ProgressFrame>>,
    ) -> ToolOutcome {
        // Include validation errors and successful workspace and model responses.
        let mut outcome = self.dispatch_inner(op, args, progress).await;
        outcome.payload = self.runtime.redactor().redact_json(&outcome.payload);
        outcome
    }

    async fn dispatch_inner(
        &self,
        op: &Operation,
        mut args: Args,
        progress: Option<&mpsc::Sender<ProgressFrame>>,
    ) -> ToolOutcome {
        let roles = match op.validate_and_normalize_roles(&args) {
            Ok(roles) => roles,
            Err(message) => return ToolOutcome::invalid(message),
        };
        match op.name {
            "open" | "get-workspace" | "close" => workspaces::handle(self, op.name, &args).await,
            "doc" => match resources::help(&self.runtime, strings(&args, "topics")).await {
                Ok(markdown) => ToolOutcome::ok(json!({"markdown":markdown})),
                Err((diag, redactor)) => ToolOutcome::diagnostic(&diag, &redactor),
            },
            "models" => self.models(&args).await,
            "check" => self.check(&args).await,
            "describe" => self.describe(&args).await,
            "inspect" | "runs" | "export" => {
                recording(op.name, &mut args, &self.runtime.redactor()).await
            }
            "cancel" => string(&args, "job_id")
                .and_then(|id| self.jobs.cancel_job(id))
                .map_or_else(ToolOutcome::missing_job, ToolOutcome::ok),
            "run" | "replay" | "get-job" => {
                let id = if op.name == "get-job" {
                    let Some(id) = string(&args, "job_id")
                        .map(str::to_owned)
                        .or_else(|| self.jobs.lookup_key(string(&args, "retry_key")?))
                    else {
                        return ToolOutcome::missing_job();
                    };
                    id
                } else {
                    match self.submit(op.name, &mut args, roles) {
                        Ok(id) => id,
                        Err(error) => return error,
                    }
                };
                let wait = number(&args, "wait_seconds")
                    .or_else(|| op.option("wait_seconds")?.default_value()?.as_u64())
                    .unwrap_or_default();
                self.jobs
                    .wait_job(&id, Some(Duration::from_secs(wait)), progress)
                    .await
                    .map_or_else(ToolOutcome::missing_job, |(payload, is_error)| {
                        ToolOutcome { payload, is_error }
                    })
            }
            _ => ToolOutcome::invalid("Unknown operation.".into()),
        }
    }

    fn submit(
        &self,
        name: &str,
        args: &mut Args,
        roles: BTreeMap<String, RoleAssignment>,
    ) -> Result<String, ToolOutcome> {
        if args.contains_key("until_before") || args.contains_key("until_after") {
            args.entry("occurrence").or_insert(json!(1));
        }
        if !roles.is_empty() {
            args.insert("roles".into(), json!(roles));
        }
        // Retry identity includes submitted choices even when precedence overrides them.
        let retry = Retry::new(name, args);
        if let Some(key) = &retry
            && let Some(id) = self.jobs.recover(key)?
        {
            return Ok(id);
        }
        let mut request = self.request(args, false)?;
        request.model.role_models = roles;
        let spec = JobSpec {
            label: request.prompt.as_ref().map_or_else(
                || format!("run #{}", args["run_id"]),
                |p| p.to_string_lossy().into_owned(),
            ),
            journal_path: request
                .journal
                .journal
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned()),
            no_journal_note: request.journal.journal.is_none().then(|| {
                "Unrecorded. Set journal on a future submission to enable replay.".to_owned()
            }),
            scope: TaskScope::Authoring,
        };
        self.jobs
            .spawn_run(request, self.runtime.clone(), spec, retry)
            .map_err(ToolOutcome::from)
    }

    fn request(&self, args: &Args, check: bool) -> Result<RunRequest, ToolOutcome> {
        let origin = workspaces::select(self, args)?;
        let workdir = string(args, "workdir").map(PathBuf::from);
        let resolve = |path: &str| resolve_rel(workdir.as_deref(), Path::new(path));
        let prompt = match origin {
            Origin::File => string(args, "prompt").map(resolve),
            Origin::Source(_) => Some("inline.md".into()),
            _ => string(args, "prompt").map(PathBuf::from),
        };
        let stop = stop_condition(args);
        let dump_store = string(args, "dump_store").map(resolve);
        let journal = if check {
            None
        } else {
            job_journal(
                args,
                workdir.as_deref(),
                prompt.as_deref(),
                stop.is_some() || dump_store.is_some(),
            )
        };
        Ok(RunRequest {
            origin,
            prompt,
            check,
            input: parse_input_value(args.get("input")),
            output: string(args, "output").map(resolve),
            include_dirs: strings(args, "include_dirs")
                .iter()
                .map(|s| resolve(s))
                .collect(),
            trace: string(args, "trace").map(resolve).map(TraceTarget::File),
            timeout: number(args, "timeout_seconds").and_then(NonZeroU64::new),
            max_concurrency: self.default_max_concurrency,
            model: ModelOptions {
                model: string(args, "model").map(str::to_owned),
                offline: args.get("offline") == Some(&Value::Bool(true)),
                search_rps: self.default_search_rps,
                ..ModelOptions::default()
            },
            journal: JournalOptions {
                journal,
                dump_store,
                stop,
                replay: replay_spec(args),
            },
            // A check resolves paths but never grants tools access to disk.
            workdir: if check { None } else { workdir },
            ..RunRequest::default()
        })
    }

    async fn check(&self, args: &Args) -> ToolOutcome {
        let request = match self.request(args, true) {
            Ok(request) => request,
            Err(error) => return error,
        };
        match self.runtime.execute(request).await {
            Ok(RunOutcome::CheckPassed {
                prompt_name,
                included_prompts,
                plugins_loaded,
                warnings,
            }) => ToolOutcome::ok(json!({
                "ok":true, "prompt":prompt_name, "included_prompts":included_prompts,
                "plugins_loaded":plugins_loaded, "warnings":warnings,
            })),
            Err(failure) => ToolOutcome::diagnostic(
                &Diagnostic::from_host_failure(&failure),
                failure.redactor(),
            ),
            Ok(_) => ToolOutcome::err(
                "mcp.internal",
                "Unexpected check outcome.",
                "Check the daemon version.",
            ),
        }
    }

    async fn describe(&self, args: &Args) -> ToolOutcome {
        let origin = match workspaces::select(self, args) {
            Ok(origin) => origin,
            Err(error) => return error,
        };
        let workdir = string(args, "workdir").map(PathBuf::from);
        let resolve = |path: &str| resolve_rel(workdir.as_deref(), Path::new(path));
        let prompt = match origin {
            Origin::File => string(args, "prompt").map(resolve),
            Origin::Source(_) => Some("inline.md".into()),
            _ => string(args, "prompt").map(PathBuf::from),
        };
        let include_dirs = strings(args, "include_dirs")
            .iter()
            .map(|s| resolve(s))
            .collect();
        let req = agent_host::DescribeRequest {
            origin,
            prompt,
            include_dirs,
        };
        let Ok(res) = tokio::task::spawn_blocking(move || agent_host::describe_prompt(req)).await
        else {
            return ToolOutcome::err(
                "mcp.internal",
                "Describe worker panicked.",
                "Retry the describe call.",
            );
        };
        match res {
            Ok(sig) => match serde_json::to_value(sig) {
                Ok(payload) => ToolOutcome::ok(payload),
                Err(err) => ToolOutcome::err(
                    "mcp.internal",
                    format!("Cannot serialize prompt signature: {err}"),
                    "Check the daemon version.",
                ),
            },
            Err(failure) => ToolOutcome::diagnostic(
                &Diagnostic::from_host_failure(&failure),
                failure.redactor(),
            ),
        }
    }

    async fn models(&self, args: &Args) -> ToolOutcome {
        let mut result =
            json!({"roles":self.runtime.role_defaults(), "providers":[], "storage":"disabled"});
        let store = if self.no_keyring {
            CredentialStore::in_memory()
        } else {
            let store = self.credentials_dir.clone().map_or_else(
                CredentialStore::open_default,
                CredentialStore::open_vault_only,
            );
            result["storage"] = json!(store.storage_kind().label());
            store
        };
        if args.get("discover") != Some(&Value::Bool(false)) {
            match discover_models(&store, string(args, "provider")).await {
                Ok(providers) => result["providers"] = json!(providers),
                Err(err) => {
                    return ToolOutcome::diagnostic(
                        &discovery_error(&err),
                        &self.runtime.redactor(),
                    );
                }
            }
        }
        ToolOutcome::ok(result)
    }
}

fn discovery_error(error: &Error) -> Diagnostic {
    if error.facts.get(&ErrorFact::Reason).and_then(Value::as_str) == Some("unknown_provider") {
        let ids = agent_auth::catalog()
            .iter()
            .map(|entry| entry.id.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        return Diagnostic::new(
            ExitKind::UsageOrCheck,
            "auth.unknown_provider",
            error.message.clone(),
            "Unknown credential provider identifier.",
            format!("Pass one of the supported providers ({ids})."),
        );
    }
    Diagnostic::new(
        ExitKind::Provider,
        "auth.discovery_error",
        error.to_string(),
        "Model discovery failed.",
        "Check the provider or set discover to false.",
    )
}

impl From<AdmissionError> for ToolOutcome {
    fn from(error: AdmissionError) -> Self {
        match error {
            AdmissionError::Conflict => Self::err(
                "job.conflict",
                "This retry_key is bound to different work.",
                "Check the original job with runvil_get_job. Use a new key only for new work.",
            ),
            AdmissionError::Capacity => Self::err(
                "job.capacity",
                "The daemon job queue is full.",
                "This request was not admitted. Wait for a slot.",
            ),
        }
    }
}

async fn recording(name: &str, args: &mut Args, redactor: &Redactor) -> ToolOutcome {
    let workdir = string(args, "workdir").map(Path::new);
    let Some(path) = job_journal(args, workdir, None, false) else {
        return ToolOutcome::invalid("Supply the journal path.".into());
    };
    args.insert("journal".into(), json!(path));
    let response = match name {
        "runs" => list_runs_json(Some(&path), redactor)
            .await
            .map(|runs| json!({"journal":path,"runs":runs})),
        "export" => export_recording(args, redactor).await,
        _ => inspect_recording(args, redactor).await,
    };
    response.map_or_else(
        |diag| ToolOutcome::diagnostic(&diag, redactor),
        ToolOutcome::ok,
    )
}

fn journal_argument(args: &Map<String, Value>, workdir: Option<&Path>) -> Option<PathBuf> {
    string(args, "journal").map(|name| match name {
        ":memory:" => PathBuf::from(name),
        _ => resolve_rel(workdir, Path::new(name)),
    })
}

/// Use the same path for the Host request and the job result. An absolute
/// path can be passed back even when the next call changes workdir.
fn job_journal(
    args: &Map<String, Value>,
    workdir: Option<&Path>,
    prompt: Option<&Path>,
    required: bool,
) -> Option<PathBuf> {
    let explicit = journal_argument(args, workdir);
    let path = agent_host::configured_journal_path(explicit.as_deref())
        .or_else(|| required.then(|| anchor_default_journal(workdir, prompt)))?;
    if path.as_os_str() == ":memory:" {
        return Some(path);
    }
    Some(std::path::absolute(&path).unwrap_or(path))
}

fn anchor_default_journal(workdir: Option<&Path>, prompt: Option<&Path>) -> PathBuf {
    if let Some(wd) = workdir {
        return wd.join(".runvil").join("journal.db");
    }
    if let Some(parent) = prompt
        .and_then(Path::parent)
        .filter(|p| !p.as_os_str().is_empty())
    {
        return parent.join(".runvil").join("journal.db");
    }
    agent_service::run_dir().join("journal.db")
}

fn resolve_rel(base: Option<&Path>, path: &Path) -> PathBuf {
    if path.is_absolute() {
        return path.to_path_buf();
    }
    match base {
        Some(dir) => dir.join(path),
        None => path.to_path_buf(),
    }
}

fn parse_input_value(val: Option<&Value>) -> Option<InputSource> {
    match val {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(InputSource::Inline(s.clone())),
        Some(other) => Some(InputSource::Inline(other.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn inspect_redacts_opaque_provider_keys() -> Result<(), Box<dyn std::error::Error>> {
        const KEY: &str = "opaque-provider-value";
        const STORED: &str = "opaque-vault-value";
        // Give only this test process a provider key, never the parallel test runner.
        if std::env::var("OPENAI_API_KEY").as_deref() != Ok(KEY) {
            let exe = std::env::current_exe()
                .map_err(|err| format!("resolving test executable path: {err}"))?;
            let child = std::process::Command::new(exe)
                .args([
                    "--exact",
                    "tools::tests::inspect_redacts_opaque_provider_keys",
                ])
                .env_clear()
                .envs(
                    [
                        "PATH",
                        "SystemRoot",
                        "TEMP",
                        "TMP",
                        "TMPDIR",
                        "LD_LIBRARY_PATH",
                        "DYLD_FALLBACK_LIBRARY_PATH",
                    ]
                    .into_iter()
                    .filter_map(|name| std::env::var_os(name).map(|value| (name, value))),
                )
                .env("OPENAI_API_KEY", KEY)
                .output()
                .map_err(|err| format!("spawning key redaction test child: {err}"))?;
            assert!(child.status.success(), "{child:?}");
            return Ok(());
        }

        let dir =
            tempfile::tempdir().map_err(|err| format!("creating test temp directory: {err}"))?;
        let vault = dir.path().join("credentials");
        CredentialStore::open_vault_only(vault.clone()).set("gemini", STORED)?;
        let runtime = SharedRuntime::new()
            .with_run_credentials(false, Some(vault.clone()))
            .start(
                agent_host::PluginOptions {
                    no_default: true,
                    ..Default::default()
                },
                ModelOptions::default(),
                agent_host::Startup::Continuation,
            )
            .await?;
        let prompt = dir.path().join("note.md");
        let journal = dir.path().join("note.db");
        std::fs::write(
            &prompt,
            format!(
                "---\nname: note\ndescription: Save a note\nrunvil: 0\n---\n\n\
                 ## Save\n\n```lua\nstore.write('note', 'value: {KEY} {STORED}')\nreturn '{STORED}'\n```\n"
            ),
        )
        .map_err(|err| format!("writing test prompt {}: {err}", prompt.display()))?;
        let ctx = ToolContext {
            runtime,
            workspaces: Arc::default(),
            jobs: JobRegistry::new(),
            no_keyring: false,
            default_search_rps: None,
            default_max_concurrency: None,
            credentials_dir: Some(vault),
        };
        let mut args = Map::new();
        args.insert("journal".into(), json!(journal));
        args.insert("prompt".into(), json!(prompt));
        args.insert("offline".into(), json!(true));
        let run = ctx
            .dispatch(agent_host::operation("run").unwrap(), args.clone(), None)
            .await;
        assert!(!run.is_error, "{run:?}");
        assert_eq!(run.payload["output"], "[REDACTED]");

        args.remove("prompt");
        args.remove("offline");
        args.insert("run_id".into(), json!(1));
        args.insert("read_store".into(), json!("note"));
        let result = ctx
            .dispatch(
                agent_host::operation("inspect").unwrap(),
                args.clone(),
                None,
            )
            .await;
        assert!(!result.is_error, "{result:?}");
        assert_eq!(
            result.payload["store_file"]["text"],
            "value: [REDACTED] [REDACTED]"
        );
        let destination = dir.path().join(STORED);
        args.remove("read_store");
        args.insert("directory".into(), json!(destination));
        let receipt = ctx
            .dispatch(agent_host::operation("export").unwrap(), args, None)
            .await;
        assert!(!receipt.is_error, "{receipt:?}");
        assert!(!receipt.payload.to_string().contains(STORED));
        let note_path = destination.join("store/0/note");
        assert_eq!(
            std::fs::read_to_string(&note_path)
                .map_err(|err| format!("reading exported note {}: {err}", note_path.display()))?,
            format!("value: {KEY} {STORED}")
        );
        Ok(())
    }

    #[test]
    fn memory_journal_is_never_a_disk_path() {
        let mut args = Map::new();
        args.insert("journal".into(), json!(":memory:"));
        for base in [None, Some(Path::new("work"))] {
            assert_eq!(
                job_journal(&args, base, None, false),
                Some(PathBuf::from(":memory:"))
            );
        }
    }

    #[test]
    fn request_propagates_default_max_concurrency() {
        let ctx = ToolContext {
            runtime: agent_host::SharedRuntime::new(),
            workspaces: Arc::default(),
            jobs: JobRegistry::new(),
            no_keyring: false,
            default_search_rps: None,
            default_max_concurrency: std::num::NonZeroUsize::new(20),
            credentials_dir: None,
        };
        let mut args = Map::new();
        args.insert("prompt".into(), json!("task.md"));
        let req = ctx.request(&args, false).unwrap();
        assert_eq!(req.max_concurrency, std::num::NonZeroUsize::new(20));
    }
}
