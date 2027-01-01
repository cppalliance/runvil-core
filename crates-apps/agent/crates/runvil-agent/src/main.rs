//! Standalone CLI entry point for `runvil`.
//!
//! ## Invariants
//!
//! - Binary-only leaf crate with zero `src/lib.rs` surface; execution logic
//!   lives in `agent-host`, credentials in `agent-auth`, daemon lifecycle in
//!   `agent-service`, and MCP transport/protocol in `agent-mcp`.
//! - Prompt results, command output and JSON-RPC frames go to `stdout`.
//!   Structured command output can accompany a failure. Redacted diagnostics,
//!   warnings and run summaries go to `stderr`.

mod auth_cmd;
mod cli;
mod daemon_cmd;
mod diagnostics;
mod exec_cmd;
mod inspect;
mod mcp_cmd;
mod onboarding;

use std::env;
use std::io::{self, Write};
use std::path::Path;
use std::process::ExitCode;

use agent_host::{
    HostError, HostFailure, PluginOptions, Redactor, RunOutcome, RunRequest, SharedRuntime,
};
use agent_service::ServiceConfig;
use runvil_host::client::GatewayConfig;
use runvil_types::{Error, ErrorCode, SecretString};

use crate::cli::ParseOutcome;
use crate::diagnostics::{Diagnostic, ErrorFormat, ExitKind};

fn main() -> ExitCode {
    let outcome = match cli::parse(env::args_os().skip(1)) {
        Ok(outcome) => outcome,
        Err(error) => {
            let error_format = error.error_format;
            let redactor = Redactor::from_env(None);
            let diag = error.into_diagnostic();
            let status = render_error(&diag, error_format, &redactor);
            if error_format == ErrorFormat::Text {
                eprintln!("\n{}", cli::usage());
            }
            return status;
        }
    };

    match outcome {
        ParseOutcome::Help(text) => {
            print!("{text}");
            return ExitCode::SUCCESS;
        }
        ParseOutcome::Exec(args) => {
            return exec_cmd::execute(&args);
        }
        ParseOutcome::Schema(args) if args.catalogs.is_empty() => {
            return finish_command(args.error_format, mcp_cmd::execute_schema_static(&args));
        }
        ParseOutcome::Describe(args) => {
            return execute_describe(*args);
        }
        _ => {}
    }

    // `runvil serve` uses a multi-thread Tokio runtime so concurrent multi-hour
    // prompt jobs never block control-plane HTTP RPCs; `runvil mcp` and CLI
    // commands stay lean on a single-thread runtime.
    let runtime = if matches!(outcome, ParseOutcome::Serve(_)) {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
    } else {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
    };

    let Ok(rt) = runtime else {
        eprintln!("error[runtime.init]: failed to initialize Tokio runtime");
        return diagnostics::exit_code(ExitKind::Runtime);
    };
    let bridge = matches!(outcome, ParseOutcome::Mcp(_));
    let status = rt.block_on(dispatch(outcome));
    if bridge {
        // A blocking stdin read can outlive the relay while the editor owns the pipe.
        rt.shutdown_background();
    }
    status
}

async fn dispatch(outcome: ParseOutcome) -> ExitCode {
    match outcome {
        ParseOutcome::Onboarding => {
            let markdown = onboarding::render_live().await;
            emit_stdout(&markdown, ErrorFormat::Text)
        }
        ParseOutcome::Help(_) | ParseOutcome::Exec(_) | ParseOutcome::Describe(_) => {
            ExitCode::SUCCESS
        }
        ParseOutcome::Schema(args) => {
            finish_command(args.error_format, mcp_cmd::execute_schema(args).await)
        }
        ParseOutcome::Daemon(args) => daemon_cmd::execute(*args).await,
        ParseOutcome::Mcp(args) => {
            finish_server(args.error_format, mcp_cmd::execute_mcp(*args).await)
        }
        ParseOutcome::Serve(args) => {
            finish_server(args.error_format, mcp_cmd::execute_serve(*args).await)
        }
        ParseOutcome::Service(args) => {
            let format = args.error_format;
            match mcp_cmd::execute_service(*args).await {
                Ok(output) => {
                    let status = finish_command(format, Ok(output.stdout));
                    if status == ExitCode::SUCCESS
                        && let Some(diag) = output.failure
                    {
                        return render_error(&diag, format, &Redactor::from_env(None));
                    }
                    status
                }
                Err(diag) => render_error(&diag, format, &Redactor::from_env(None)),
            }
        }
        ParseOutcome::HelpModel => help_model().await,
        ParseOutcome::Doc(args) => dispatch_doc(*args).await,
        ParseOutcome::Auth(args) => {
            let format = args.error_format;
            match auth_cmd::execute_auth(*args).await {
                Ok(output) => {
                    let status = finish_command(format, Ok(output.stdout));
                    if status == ExitCode::SUCCESS
                        && let Some(diag) = output.failure
                    {
                        return render_error(&diag, format, &Redactor::from_env(None));
                    }
                    status
                }
                Err(diag) => render_error(&diag, format, &Redactor::from_env(None)),
            }
        }
        ParseOutcome::Models(args) => {
            finish_command(args.error_format, auth_cmd::execute_models(*args).await)
        }
        ParseOutcome::Runs(args) => {
            let redactor = Redactor::from_env(None);
            match inspect::run_list(&args, &redactor).await {
                Ok(text) => emit_stdout(&text, args.error_format),
                Err(diag) => render_error(&diag, args.error_format, &redactor),
            }
        }
        ParseOutcome::Inspect(args) => {
            let redactor = Redactor::from_env(None);
            match inspect::run_inspect(&args, &redactor).await {
                Ok(text) => emit_stdout(&text, args.error_format),
                Err(diag) => render_error(&diag, args.error_format, &redactor),
            }
        }
        ParseOutcome::Run {
            request,
            stdin_prompt,
            no_keyring,
            no_daemon,
            error_format,
        } => {
            Box::pin(run_with_credentials(
                *request,
                stdin_prompt,
                no_keyring,
                no_daemon,
                error_format,
            ))
            .await
        }
    }
}

fn finish_server(format: ErrorFormat, result: Result<(), Diagnostic>) -> ExitCode {
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(diag) => render_error(&diag, format, &Redactor::from_env(None)),
    }
}

async fn dispatch_doc(args: cli::DocArgs) -> ExitCode {
    let plugins = args.plugin_options();
    let topics = args.topics;
    let error_format = args.error_format;
    let Ok(res) =
        tokio::task::spawn_blocking(move || SharedRuntime::new().render_help(&plugins, &topics))
            .await
    else {
        return diagnostics::exit_code(ExitKind::Runtime);
    };
    match res {
        Ok(markdown) => emit_stdout(&markdown, error_format),
        Err(failure) => finish_run(Err(failure), error_format),
    }
}

fn finish_command(format: ErrorFormat, result: Result<Option<String>, Diagnostic>) -> ExitCode {
    match result {
        Ok(Some(text)) => emit_stdout(&text, format),
        Ok(None) => ExitCode::SUCCESS,
        Err(diag) => render_error(&diag, format, &Redactor::from_env(None)),
    }
}

fn execute_describe(mut args: cli::DescribeArgs) -> ExitCode {
    if args.stdin_prompt {
        let mut source = String::new();
        if let Err(err) = io::Read::read_to_string(&mut io::stdin(), &mut source) {
            let diag = Diagnostic::new(
                ExitKind::UsageOrCheck,
                "cli.stdin_read",
                format!("cannot read UTF-8 prompt from stdin: {err}"),
                ErrorCode::Io.prose(),
                "Pipe valid UTF-8 Runvil Markdown into `runvil describe -` or pass a prompt file path.",
            );
            return render_error(&diag, args.error_format, &Redactor::from_env(None));
        }
        args.request = agent_host::DescribeRequest::source(source);
    }
    match agent_host::describe_prompt(args.request) {
        Ok(signature) => match serde_json::to_string_pretty(&signature) {
            Ok(mut rendered) => {
                rendered.push('\n');
                emit_stdout(&rendered, args.error_format)
            }
            Err(err) => {
                let diag = Diagnostic::new(
                    ExitKind::Runtime,
                    "describe.serialize",
                    format!("cannot serialize prompt signature: {err}"),
                    ErrorCode::Internal.prose(),
                    "Rebuild `runvil` and retry `runvil describe`.",
                );
                render_error(&diag, args.error_format, &Redactor::from_env(None))
            }
        },
        Err(failure) => finish_run(Err(failure), args.error_format),
    }
}

async fn help_model() -> ExitCode {
    let Ok(res) = tokio::task::spawn_blocking(move || {
        SharedRuntime::new().render_help(&PluginOptions::default(), &[])
    })
    .await
    else {
        return diagnostics::exit_code(ExitKind::Runtime);
    };
    match res {
        Ok(index) => {
            let Some(card) = runvil_help_pages::embedded().get("agent/model-card") else {
                let diag = Diagnostic::new(
                    ExitKind::Runtime,
                    "cli.internal",
                    "missing embedded agent/model-card help page".to_owned(),
                    ErrorCode::Internal.prose(),
                    "Rebuild `runvil` with its embedded help pages.",
                );
                return render_error(&diag, ErrorFormat::Text, &Redactor::from_env(None));
            };
            emit_stdout(&format!("{}{index}", card.body), ErrorFormat::Text)
        }
        Err(failure) => finish_run(Err(failure), ErrorFormat::Text),
    }
}

async fn run_with_credentials(
    mut request: RunRequest,
    stdin_prompt: bool,
    no_keyring: bool,
    no_daemon: bool,
    error_format: ErrorFormat,
) -> ExitCode {
    if stdin_prompt {
        let mut source = String::new();
        if io::Read::read_to_string(&mut io::stdin(), &mut source).is_err() {
            let diag = Diagnostic::new(
                ExitKind::UsageOrCheck,
                "cli.usage",
                String::from("cannot read UTF-8 prompt from stdin"),
                ErrorCode::InvalidValue.prose(),
                "Pass a UTF-8 prompt on stdin without --workspace, --include-dir, or --input-file -.",
            );
            return render_error(&diag, error_format, &Redactor::default());
        }
        request.origin = agent_host::Origin::Source(source);
        request.prompt = Some("inline.md".into());
    }
    // Only a fresh setup failure is safe to retry. A rejected live round
    // can follow successful writes, including in an unjournaled run.
    let retry_template = (!no_keyring
        && request.journal.replay.is_none()
        && request.input != Some(agent_host::InputSource::Stdin))
    .then(|| request.clone());

    let use_daemon = !(no_daemon
        || no_keyring
        || cli::no_daemon_from_env()
        || request.check
        || request.model.offline);
    let mut runtime = SharedRuntime::new().with_run_credentials(no_keyring, None);
    if use_daemon {
        let service_cfg = ServiceConfig::default();
        runtime = runtime.with_gateway_connector(move || {
            let cfg = service_cfg.clone();
            Box::pin(async move {
                let info = agent_service::ensure_running(&cfg).await.map_err(|err| {
                    Error::new(
                        ErrorCode::Unavailable,
                        format!("failed to connect to local Runvil daemon: {err}"),
                        "The local Runvil daemon could not be started or reached.",
                    )
                })?;
                let token = SecretString::new(&info.token)?;
                Ok(GatewayConfig::from_url(&info.base_url())?.with_token(token))
            })
        });
    }

    match run_once(&runtime, request).await {
        Ok(outcome) => finish_run(Ok(outcome), error_format),
        Err(failure) => {
            if let Some(retry_req) = retry_template
                && auth_cmd::maybe_recover_interactively(failure.kind(), error_format)
                    .await
                    .is_some()
            {
                return finish_run(run_once(&runtime, retry_req).await, error_format);
            }
            finish_run(Err(failure), error_format)
        }
    }
}

async fn run_once(runtime: &SharedRuntime, request: RunRequest) -> Result<RunOutcome, HostFailure> {
    if request.journal.replay.is_some() {
        return runtime.execute(request).await;
    }
    let startup = if request.check || request.model.offline {
        agent_host::Startup::Offline
    } else {
        agent_host::Startup::Live
    };
    let runtime = runtime
        .clone()
        .start(request.plugins.clone(), request.model.clone(), startup)
        .await
        .map_err(|error| {
            let kind = if error.code == ErrorCode::PluginLoadFailed {
                HostError::Plugin {
                    error: Box::new(error),
                    notes: vec![],
                    extra_facts: vec![],
                }
            } else {
                HostError::Parse {
                    error: Box::new(error),
                    notes: vec![],
                    extra_facts: vec![],
                }
            };
            HostFailure::new(
                kind,
                request.redactor(),
                String::new(),
                startup == agent_host::Startup::Offline,
            )
        })?;
    runtime.execute(request).await
}

fn finish_run(result: Result<RunOutcome, HostFailure>, error_format: ErrorFormat) -> ExitCode {
    match result {
        Ok(RunOutcome::CheckPassed {
            prompt_name,
            included_prompts,
            plugins_loaded,
            warnings,
        }) => {
            emit_warnings(&warnings);
            let prompt_word = if included_prompts == 1 {
                "included prompt"
            } else {
                "included prompts"
            };
            let plugin_word = if plugins_loaded == 1 {
                "plugin"
            } else {
                "plugins"
            };
            eprintln!(
                "ok: {prompt_name} ({included_prompts} {prompt_word}, {plugins_loaded} {plugin_word} loaded)"
            );
            ExitCode::SUCCESS
        }
        Ok(RunOutcome::Completed {
            output,
            run_id,
            usage,
            dumped_dir,
            dumped_files,
            warnings,
        }) => {
            emit_warnings(&warnings);
            if let Some(text) = output {
                let code = emit_stdout(&text, error_format);
                if code != ExitCode::SUCCESS {
                    return code;
                }
            }
            if let Some(id) = run_id {
                eprintln!(
                    "{}",
                    inspect::format_recorded_run_line(id.get(), usage.as_ref())
                );
            }
            emit_dumped(dumped_dir.as_deref(), dumped_files);
            ExitCode::SUCCESS
        }
        Ok(RunOutcome::Paused {
            run_id,
            parent_run_id,
            replayed_records,
            hit,
            dumped_dir,
            dumped_files,
            warnings,
        }) => {
            emit_warnings(&warnings);
            if let Some(parent) = parent_run_id {
                eprintln!(
                    "paused: run {} (parent {}, replayed {replayed_records} records) - {}",
                    run_id.get(),
                    parent.get(),
                    hit.reason
                );
            } else {
                eprintln!("paused: run {} - {}", run_id.get(), hit.reason);
            }
            emit_dumped(dumped_dir.as_deref(), dumped_files);
            ExitCode::SUCCESS
        }
        Err(failure) => {
            let diag = Diagnostic::from_host_failure(&failure);
            render_error(&diag, error_format, failure.redactor())
        }
    }
}

fn emit_warnings(warnings: &[String]) {
    for warning in warnings {
        eprintln!("warning: {warning}");
    }
}

fn emit_dumped(dumped_dir: Option<&Path>, dumped_files: usize) {
    if let Some(dir) = dumped_dir {
        eprintln!("dumped: {dumped_files} files to {}", dir.display());
    }
}

fn render_error(diag: &Diagnostic, error_format: ErrorFormat, redactor: &Redactor) -> ExitCode {
    eprintln!("{}", diagnostics::render(diag, error_format, redactor));
    diagnostics::exit_code(diag.exit_kind())
}

fn emit_stdout(text: &str, error_format: ErrorFormat) -> ExitCode {
    if let Err(error) = write_stdout(text) {
        let diag = Diagnostic::new(
            ExitKind::Runtime,
            "output.stdout_error",
            format!("cannot write stdout: {error}"),
            ErrorCode::Io.prose(),
            "Check that the downstream consumer of stdout is still open.",
        );
        return render_error(&diag, error_format, &Redactor::default());
    }
    ExitCode::SUCCESS
}

fn write_stdout(output: &str) -> io::Result<()> {
    let mut stdout = io::stdout().lock();
    stdout.write_all(output.as_bytes())?;
    if !output.is_empty() && !output.ends_with('\n') {
        stdout.write_all(b"\n")?;
    }
    stdout.flush()
}
