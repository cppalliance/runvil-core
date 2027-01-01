//! CLI execution handlers for `runvil serve`, `runvil mcp`, `runvil service`,
//! and `runvil schema`.

use std::collections::BTreeMap;
use std::env;
use std::fmt::{self, Write as _};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process;
use std::sync::atomic::{AtomicU64, Ordering};

use agent_mcp::{
    BridgeOptions, CatalogMount, McpError, ServeOptions, StdioCatalogOptions, load_catalog_schemas,
    openapi_document, openapi_document_with_catalogs, run_stdio_bridge, run_stdio_catalog, serve,
};
use agent_service::{
    PrepareUpgradeOptions, ServiceConfig, ServiceError, cursor_http_mcp_snippet, default_port,
    ensure_running, finish_upgrade, install_service, prepare_upgrade, run_dir, service_status,
    stop_daemon, uninstall_service,
};
use runvil_types::{ErrorCode, SecretString};

use crate::cli::{
    FinishUpgradeArgs, McpArgs, PrepareUpgradeArgs, SchemaArgs, ServeArgs, ServiceAction,
    ServiceArgs, no_daemon_from_env, no_sheet_refresh_from_env,
};
use crate::diagnostics::{Diagnostic, ExitKind};

pub(crate) struct ServiceOutput {
    pub(crate) stdout: Option<String>,
    pub(crate) failure: Option<Diagnostic>,
}

impl ServiceOutput {
    fn ok(text: String) -> Self {
        Self {
            stdout: Some(text),
            failure: None,
        }
    }
}

static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

pub(crate) fn execute_schema_static(args: &SchemaArgs) -> Result<Option<String>, Diagnostic> {
    render_and_write_schema(&openapi_document(), args.output.as_deref())
}

pub(crate) async fn execute_schema(args: SchemaArgs) -> Result<Option<String>, Diagnostic> {
    let doc = if args.catalogs.is_empty() {
        openapi_document()
    } else {
        let mounts: Vec<CatalogMount> = args
            .catalogs
            .into_iter()
            .map(|(slug, dir)| CatalogMount::new(slug, dir))
            .collect();
        let schemas = load_catalog_schemas(&mounts)
            .await
            .map_err(|err| map_mcp_error(&err))?;
        openapi_document_with_catalogs(&schemas)
    };
    render_and_write_schema(&doc, args.output.as_deref())
}

fn render_and_write_schema(
    doc: &serde_json::Value,
    output: Option<&Path>,
) -> Result<Option<String>, Diagnostic> {
    let mut rendered = serde_json::to_string_pretty(doc).map_err(|error| {
        Diagnostic::new(
            ExitKind::Runtime,
            "schema.serialize",
            format!("cannot serialize OpenAPI document: {error}"),
            ErrorCode::Internal.prose(),
            "Rebuild `runvil` and retry `runvil schema`.",
        )
    })?;
    rendered.push('\n');

    let Some(path) = output else {
        return Ok(Some(rendered));
    };
    write_file_atomic(path, &rendered)?;
    Ok(None)
}

fn write_file_atomic(path: &Path, content: &str) -> Result<(), Diagnostic> {
    let parent = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let (temp_path, mut file) = create_temp_file_in(parent).map_err(|error| {
        output_diagnostic(
            path,
            "output_temp",
            format!(
                "cannot create temporary file in {}: {error}",
                parent.display()
            ),
            format!(
                "Verify that parent directory {} exists and is writable.",
                parent.display()
            ),
        )
    })?;

    let write_result = (|| -> io::Result<()> {
        file.write_all(content.as_bytes())?;
        file.sync_all()
    })();
    drop(file);

    if let Err(error) = write_result {
        let _ = fs::remove_file(&temp_path);
        return Err(output_diagnostic(
            path,
            "output_write",
            format!("cannot write output file {}: {error}", path.display()),
            format!(
                "Verify disk space and write permissions for {}.",
                path.display()
            ),
        ));
    }

    if let Err(error) = rename_replacing(&temp_path, path) {
        let _ = fs::remove_file(&temp_path);
        return Err(output_diagnostic(
            path,
            "output_rename",
            format!(
                "cannot move temporary file into {}: {error}",
                path.display()
            ),
            format!(
                "Verify {} is not a directory and its parent directory is writable.",
                path.display()
            ),
        ));
    }

    #[cfg(unix)]
    if let Ok(folder) = File::open(parent) {
        let _ = folder.sync_all();
    }

    Ok(())
}

fn rename_replacing(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        let mut retries = 3;
        loop {
            match fs::rename(from, to) {
                Err(err) if err.kind() == io::ErrorKind::PermissionDenied && retries > 0 => {
                    retries -= 1;
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                result => return result,
            }
        }
    }
    #[cfg(not(windows))]
    fs::rename(from, to)
}

fn output_diagnostic(
    path: &Path,
    reason: &'static str,
    message: String,
    fix: String,
) -> Diagnostic {
    Diagnostic::new(
        ExitKind::Runtime,
        "output.io_error",
        message,
        ErrorCode::Io.prose(),
        fix,
    )
    .with_fact(
        "path",
        serde_json::Value::from(path.to_string_lossy().into_owned()),
    )
    .with_fact("reason", serde_json::Value::from(reason))
}

fn create_temp_file_in(parent: &Path) -> io::Result<(PathBuf, File)> {
    let pid = process::id();
    for _ in 0..64 {
        let seq = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".runvil-schema-{pid}-{seq}.tmp"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => return Ok((candidate, file)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not allocate a unique temporary output file",
    ))
}

pub(crate) async fn execute_serve(args: ServeArgs) -> Result<(), Diagnostic> {
    let mut tokens: BTreeMap<String, SecretString> = args.catalog_tokens.into_iter().collect();
    let mut catalogs = Vec::with_capacity(args.catalogs.len());
    for (slug, directory) in args.catalogs {
        let token = match tokens.remove(&slug) {
            Some(secret) => Some(secret),
            None => catalog_token_env_for_slug(&slug)?,
        };
        catalogs.push(CatalogMount {
            slug,
            directory,
            token,
        });
    }
    let options = ServeOptions {
        port: args.port.unwrap_or_else(default_port),
        idle_timeout_secs: args.idle_timeout.map(std::num::NonZeroU64::get),
        search_rps: args.search_rps,
        max_concurrency: args.max_concurrency,
        no_keyring: args.no_keyring,
        run_dir: None,
        credentials_dir: None,
        publish_daemon_file: true,
        catalogs,
        refresh_model_sheet: !(args.no_sheet_refresh || no_sheet_refresh_from_env()),
        model_sheet_cache_dir: std::env::home_dir().map(|home| home.join(".runvil").join("cache")),
        model_sheet_url: None,
    };
    serve(options).await.map_err(|err| map_mcp_error(&err))
}

pub(crate) async fn execute_mcp(args: McpArgs) -> Result<(), Diagnostic> {
    let idle_timeout_secs = Some(args.idle_timeout.map_or(
        agent_service::DEFAULT_IDLE_TIMEOUT_SECS,
        std::num::NonZeroU64::get,
    ));
    if let Some(directory) = args.workspace {
        let options = StdioCatalogOptions {
            directory,
            port: args.port.unwrap_or_else(default_port),
            idle_timeout_secs,
            search_rps: args.search_rps,
            max_concurrency: args.max_concurrency,
            no_keyring: args.no_keyring,
            no_daemon: args.no_daemon || no_daemon_from_env(),
            run_dir: None,
            credentials_dir: None,
        };
        return run_stdio_catalog(options)
            .await
            .map_err(|err| map_mcp_error(&err));
    }

    let bearer_token =
        resolve_bridge_bearer_token(args.token, args.catalog.is_some(), catalog_token_from_env)?;
    let options = BridgeOptions {
        url: args.url,
        catalog: args.catalog,
        bearer_token,
        port: args.port.unwrap_or_else(default_port),
        no_autostart: args.no_autostart,
        idle_timeout_secs,
        search_rps: args.search_rps,
        max_concurrency: args.max_concurrency,
        no_keyring: args.no_keyring,
        run_dir: None,
    };
    run_stdio_bridge(options)
        .await
        .map_err(|err| map_mcp_error(&err))
}

fn resolve_bridge_bearer_token(
    explicit: Option<SecretString>,
    for_catalog: bool,
    read_env: impl FnOnce() -> Result<Option<SecretString>, Diagnostic>,
) -> Result<Option<SecretString>, Diagnostic> {
    match explicit {
        Some(secret) => Ok(Some(secret)),
        None if for_catalog => read_env(),
        None => Ok(None),
    }
}

fn catalog_token_from_env() -> Result<Option<SecretString>, Diagnostic> {
    read_catalog_token_env("RUNVIL_CATALOG_TOKEN")
}

fn catalog_token_env_for_slug(slug: &str) -> Result<Option<SecretString>, Diagnostic> {
    let suffix = slug.replace('-', "_").to_ascii_uppercase();
    read_catalog_token_env(&format!("RUNVIL_CATALOG_TOKEN_{suffix}"))
}

fn read_catalog_token_env(var_name: &str) -> Result<Option<SecretString>, Diagnostic> {
    match env::var(var_name) {
        Ok(val) => parse_catalog_token_env(var_name, Some(val)),
        Err(env::VarError::NotPresent) => Ok(None),
        Err(env::VarError::NotUnicode(_)) => Err(invalid_catalog_token_env_diagnostic(var_name)),
    }
}

fn parse_catalog_token_env(
    var_name: &str,
    raw: Option<String>,
) -> Result<Option<SecretString>, Diagnostic> {
    let Some(val) = raw else {
        return Ok(None);
    };
    if val.is_empty() {
        return Ok(None);
    }
    if val.trim().is_empty() || val.chars().any(char::is_control) {
        return Err(invalid_catalog_token_env_diagnostic(var_name));
    }
    SecretString::new(val)
        .map(Some)
        .map_err(|_| invalid_catalog_token_env_diagnostic(var_name))
}

fn invalid_catalog_token_env_diagnostic(var_name: &str) -> Diagnostic {
    Diagnostic::new(
        ExitKind::UsageOrCheck,
        "cli.usage",
        format!(
            "environment variable `{var_name}` contains an invalid catalog bearer token \
             (must not be whitespace-only or contain control characters)"
        ),
        ErrorCode::InvalidValue.prose(),
        format!("Set `{var_name}` to a single-line non-whitespace token, or unset it."),
    )
}

pub(crate) async fn execute_service(args: ServiceArgs) -> Result<ServiceOutput, Diagnostic> {
    let port = args.port.unwrap_or_else(default_port);
    let cfg = ServiceConfig {
        port,
        idle_timeout_secs: None,
        search_rps: args.search_rps,
        max_concurrency: args.max_concurrency,
        no_keyring: args.no_keyring,
        run_dir: None,
        exe_path: None,
    };

    match args.action {
        ServiceAction::Install => run_service_install(&cfg, args.json)
            .await
            .map(ServiceOutput::ok),
        ServiceAction::Uninstall => run_service_uninstall(args.json)
            .await
            .map(ServiceOutput::ok),
        ServiceAction::Status => run_service_status(&cfg, args.json)
            .await
            .map(ServiceOutput::ok),
        ServiceAction::Start => run_service_start(&cfg, args.json)
            .await
            .map(ServiceOutput::ok),
        ServiceAction::Stop => run_service_stop(args.json).await.map(ServiceOutput::ok),
        ServiceAction::Kill => {
            let killed = agent_service::kill_local_processes()
                .await
                .map_err(|err| map_service_error(&ServiceError::Io(err)))?;
            let text = if args.json {
                format_json_line(&serde_json::json!({ "killed": killed }))
            } else {
                format!("Stopped {killed} local Runvil process(es).\n")
            };
            Ok(ServiceOutput::ok(text))
        }
        ServiceAction::PrepareUpgrade(upgrade_args) => {
            run_service_prepare_upgrade(
                upgrade_args,
                args.port,
                args.search_rps,
                args.max_concurrency,
                args.no_keyring,
                args.json,
            )
            .await
        }
        ServiceAction::FinishUpgrade(finish_args) => {
            run_service_finish_upgrade(finish_args, args.json)
                .await
                .map(ServiceOutput::ok)
        }
    }
}

async fn run_service_prepare_upgrade(
    args: PrepareUpgradeArgs,
    port: Option<u16>,
    search_rps: Option<f64>,
    max_concurrency: Option<std::num::NonZeroUsize>,
    no_keyring: bool,
    as_json: bool,
) -> Result<ServiceOutput, Diagnostic> {
    let options = PrepareUpgradeOptions {
        install_dir: args.install_dir,
        state_file: args.state_file,
        force: args.force,
        port,
        search_rps,
        max_concurrency,
        no_keyring,
        run_dir: None,
    };
    match prepare_upgrade(&options).await {
        Ok(report) => {
            if as_json {
                return Ok(ServiceOutput::ok(format_json_line(&report)));
            }
            Ok(ServiceOutput::ok(format!(
                "Ready for upgrade (stopped {} helper process(es), {} GUI app(s), removed {} stale .old file(s)).\n",
                report.stopped_processes, report.stopped_apps, report.swept_old_files
            )))
        }
        Err(err) => map_prepare_upgrade_error(err, as_json),
    }
}

fn map_prepare_upgrade_error(
    err: ServiceError,
    as_json: bool,
) -> Result<ServiceOutput, Diagnostic> {
    match err {
        ServiceError::DaemonBusy { active_jobs } => {
            // Exit code 3 signals a busy daemon to installers.
            let diag = Diagnostic::new(
                ExitKind::Provider,
                "service.daemon_busy",
                format!(
                    "daemon has {active_jobs} active job(s); wait for completion or pass --force"
                ),
                "The local Runvil daemon has active jobs in flight.",
                "Wait for active jobs to finish or rerun `runvil service prepare-upgrade` with `--force`.",
            )
            .with_fact("active_jobs", serde_json::Value::from(active_jobs));
            if as_json {
                Ok(ServiceOutput {
                    stdout: Some(format_json_line(&serde_json::json!({
                        "status": "busy",
                        "active_jobs": active_jobs,
                    }))),
                    failure: Some(diag),
                })
            } else {
                Err(diag)
            }
        }
        ServiceError::AppsRunning { apps } => {
            let err_msg = ServiceError::AppsRunning { apps: apps.clone() }.to_string();
            // Exit code 4 signals open GUI applications inside `--install-dir`.
            let diag = Diagnostic::new(
                ExitKind::Canceled,
                "service.apps_running",
                err_msg,
                "One or more Runvil GUI applications are still open inside the installation directory.",
                "Close the listed applications or rerun `runvil service prepare-upgrade` with `--force`.",
            );
            if as_json {
                Ok(ServiceOutput {
                    stdout: Some(format_json_line(&serde_json::json!({
                        "status": "apps_running",
                        "apps": apps,
                    }))),
                    failure: Some(diag),
                })
            } else {
                Err(diag)
            }
        }
        other => Err(map_service_error(&other)),
    }
}

async fn run_service_finish_upgrade(
    args: FinishUpgradeArgs,
    as_json: bool,
) -> Result<String, Diagnostic> {
    let report = finish_upgrade(&args.state_file)
        .await
        .map_err(|err| map_service_error(&err))?;
    if as_json {
        return Ok(format_json_line(&report));
    }
    if report.reinstalled {
        Ok(format!(
            "Restored Runvil background service on port {}.\n",
            report.state.port
        ))
    } else {
        Ok(String::from(
            "Upgrade finalized (Runvil background service was not installed).\n",
        ))
    }
}

async fn run_service_install(cfg: &ServiceConfig, as_json: bool) -> Result<String, Diagnostic> {
    let status = install_service(cfg)
        .await
        .map_err(|err| map_service_error(&err))?;
    if as_json {
        return Ok(format_json_line(&status));
    }
    let mut out = String::new();
    let _ = writeln!(
        out,
        "Installed Runvil background service `{}` ({})",
        status.service_name, status.platform
    );
    if let Some(ref def) = status.definition_path {
        let _ = writeln!(out, "  definition: {def}");
    }
    let _ = writeln!(out, "  mcp endpoint: {}", status.mcp_url);
    if let Some(ref d) = status.daemon {
        let _ = writeln!(out, "  daemon: running (pid {}, port {})", d.pid, d.port);
    }
    let _ = writeln!(
        out,
        "\nAdd to `.cursor/mcp.json` (or Claude Code / Codex config):"
    );
    let snippet_port = status
        .daemon
        .as_ref()
        .map_or_else(|| cfg.effective_port(), |d| d.port);
    let _ = writeln!(out, "{}", cursor_http_mcp_snippet(snippet_port));
    let _ = writeln!(
        out,
        "(Optional stdio fallback when the service is not installed and `runvil` is on PATH: {{\"command\": \"runvil\", \"args\": [\"mcp\"]}})"
    );
    Ok(out)
}

async fn run_service_uninstall(as_json: bool) -> Result<String, Diagnostic> {
    let removed = uninstall_service(&run_dir())
        .await
        .map_err(|err| map_service_error(&err))?;
    if as_json {
        return Ok(format_json_line(
            &serde_json::json!({ "uninstalled": removed }),
        ));
    }
    if removed {
        Ok(String::from(
            "Uninstalled Runvil background service and stopped daemon.\n",
        ))
    } else {
        Ok(String::from(
            "No installed Runvil background service or running daemon found.\n",
        ))
    }
}

async fn run_service_status(cfg: &ServiceConfig, as_json: bool) -> Result<String, Diagnostic> {
    let status = service_status(cfg)
        .await
        .map_err(|err| map_service_error(&err))?;
    if as_json {
        return Ok(format_json_line(&status));
    }
    let mut out = String::new();
    let _ = writeln!(
        out,
        "Service `{}` ({}): {}",
        status.service_name,
        status.platform,
        if status.installed {
            "installed"
        } else {
            "not installed"
        }
    );
    if let Some(ref def) = status.definition_path {
        let _ = writeln!(out, "  definition: {def}");
    }
    if let (Some(d), Some(h)) = (&status.daemon, &status.health) {
        let _ = writeln!(
            out,
            "  daemon: running (pid {}, port {}, active_jobs={}, uptime={}s)",
            d.pid, d.port, h.active_jobs, h.uptime_secs
        );
        let _ = writeln!(out, "  mcp endpoint: {}", d.mcp_url());
    } else {
        let _ = writeln!(out, "  daemon: stopped");
        let _ = writeln!(out, "  configured mcp endpoint: {}", status.mcp_url);
    }
    Ok(out)
}

async fn run_service_start(cfg: &ServiceConfig, as_json: bool) -> Result<String, Diagnostic> {
    let info = ensure_running(cfg)
        .await
        .map_err(|err| map_service_error(&err))?;
    if as_json {
        return Ok(format_json_line(&serde_json::json!({
            "running": true,
            "pid": info.pid,
            "port": info.port,
            "mcp_url": info.mcp_url(),
        })));
    }
    Ok(format!(
        "Runvil MCP daemon running at {} (pid {})\n",
        info.mcp_url(),
        info.pid
    ))
}

async fn run_service_stop(as_json: bool) -> Result<String, Diagnostic> {
    let stopped = stop_daemon(&run_dir())
        .await
        .map_err(|err| map_service_error(&err))?;
    if as_json {
        return Ok(format_json_line(&serde_json::json!({ "stopped": stopped })));
    }
    if stopped {
        Ok(String::from("Stopped Runvil MCP daemon.\n"))
    } else {
        Ok(String::from("No running Runvil MCP daemon found.\n"))
    }
}

fn format_json_line<T: serde::Serialize>(value: &T) -> String {
    let text = serde_json::to_string_pretty(value).unwrap_or_else(|_| String::from("{}"));
    format!("{text}\n")
}

fn map_mcp_error(error: &McpError) -> Diagnostic {
    match error {
        McpError::Config(msg) => Diagnostic::new(
            ExitKind::UsageOrCheck,
            "mcp.config",
            msg.clone(),
            "Invalid MCP server or bridge configuration.",
            "Verify `--url`, `--port`, and `--search-rps`, or start the daemon with `runvil serve`.",
        ),
        McpError::Service(err) => map_service_error(err),
        McpError::Io(err) => Diagnostic::new(
            ExitKind::Runtime,
            "mcp.io_error",
            err.to_string(),
            "Local MCP socket or stdio I/O failed.",
            "Verify the loopback port is free (`--port <PORT>`) and retry.",
        ),
        _ => Diagnostic::new(
            ExitKind::Runtime,
            "mcp.transport",
            error.to_string(),
            "Failed to communicate with the local Runvil MCP daemon.",
            "Check `runvil service status` or restart the daemon with `runvil service start`.",
        ),
    }
}

pub(crate) fn map_service_error(error: &impl fmt::Display) -> Diagnostic {
    Diagnostic::new(
        ExitKind::Runtime,
        "service.error",
        error.to_string(),
        "Runvil background service operation failed.",
        "Run `runvil service status` to inspect daemon state, or launch `runvil serve` in the foreground to view logs.",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_catalog_token_env_fails_closed_without_echoing_invalid_secret() {
        assert_eq!(
            parse_catalog_token_env("RUNVIL_CATALOG_TOKEN_WG21", None).unwrap(),
            None
        );
        assert_eq!(
            parse_catalog_token_env("RUNVIL_CATALOG_TOKEN_WG21", Some(String::new())).unwrap(),
            None
        );
        let valid = parse_catalog_token_env(
            "RUNVIL_CATALOG_TOKEN_WG21",
            Some(String::from("valid-token")),
        )
        .unwrap()
        .expect("expected valid token");
        assert_eq!(valid.expose_secret(), "valid-token");

        for invalid in ["   ", "\t", "bad\ntoken", "bad\rtoken", "bad\0token"] {
            let err =
                parse_catalog_token_env("RUNVIL_CATALOG_TOKEN_WG21", Some(invalid.to_owned()))
                    .unwrap_err();
            assert_eq!(err.exit_kind(), ExitKind::UsageOrCheck, "{invalid:?}");
            assert_eq!(err.code(), "cli.usage", "{invalid:?}");
            assert!(
                err.message().contains("RUNVIL_CATALOG_TOKEN_WG21"),
                "{}",
                err.message()
            );
            assert!(
                !err.message().contains("bad\ntoken")
                    && !err.message().contains("bad\rtoken")
                    && !err.message().contains("bad\0token"),
                "secret leaked in diagnostic: {}",
                err.message()
            );
        }
    }

    #[test]
    fn resolve_bridge_bearer_token_only_reads_env_for_catalog() {
        let env_secret = || Ok(Some(SecretString::new("env-catalog-secret").unwrap()));
        let explicit = SecretString::new("cli-explicit-secret").unwrap();

        // Explicit `--token` always takes precedence (for both `--catalog` and `--url`).
        let got = resolve_bridge_bearer_token(Some(explicit.clone()), false, env_secret)
            .unwrap()
            .expect("explicit token for --url");
        assert_eq!(got.expose_secret(), "cli-explicit-secret");
        let got = resolve_bridge_bearer_token(Some(explicit), true, env_secret)
            .unwrap()
            .expect("explicit token for --catalog");
        assert_eq!(got.expose_secret(), "cli-explicit-secret");

        // `--catalog` without `--token` reads `RUNVIL_CATALOG_TOKEN`.
        let got = resolve_bridge_bearer_token(None, true, env_secret)
            .unwrap()
            .expect("env token for --catalog");
        assert_eq!(got.expose_secret(), "env-catalog-secret");

        // `--url` (or bare `/mcp`) without `--token` never reads or attaches `RUNVIL_CATALOG_TOKEN`.
        let got = resolve_bridge_bearer_token(None, false, || {
            panic!("must not read RUNVIL_CATALOG_TOKEN when --catalog is absent")
        })
        .unwrap();
        assert_eq!(got, None);
    }

    #[test]
    fn prepare_upgrade_maps_busy_and_apps_running_exit_codes_and_json() {
        // Busy daemon -> exit code 3 + JSON payload when --json is set.
        let busy_json =
            map_prepare_upgrade_error(ServiceError::DaemonBusy { active_jobs: 3 }, true)
                .expect("json output accompanies failure");
        let parsed: serde_json::Value =
            serde_json::from_str(busy_json.stdout.as_deref().expect("stdout json")).expect("json");
        assert_eq!(
            parsed,
            serde_json::json!({ "status": "busy", "active_jobs": 3 })
        );
        let diag = busy_json.failure.expect("busy diagnostic");
        assert_eq!(diag.exit_kind().code(), 3);
        assert_eq!(diag.code(), "service.daemon_busy");

        let busy_text =
            map_prepare_upgrade_error(ServiceError::DaemonBusy { active_jobs: 1 }, false)
                .err()
                .expect("text error");
        assert_eq!(busy_text.exit_kind().code(), 3);

        // Open GUI apps -> exit code 4 + JSON payload when --json is set.
        let apps = vec![agent_service::RunningApp {
            name: String::from("rv-workshop"),
            pid: 4242,
        }];
        let apps_json =
            map_prepare_upgrade_error(ServiceError::AppsRunning { apps: apps.clone() }, true)
                .expect("json output accompanies failure");
        let parsed: serde_json::Value =
            serde_json::from_str(apps_json.stdout.as_deref().expect("stdout json")).expect("json");
        assert_eq!(
            parsed,
            serde_json::json!({
                "status": "apps_running",
                "apps": [{ "name": "rv-workshop", "pid": 4242 }],
            })
        );
        let diag = apps_json.failure.expect("apps diagnostic");
        assert_eq!(diag.exit_kind().code(), 4);
        assert_eq!(diag.code(), "service.apps_running");

        let apps_text = map_prepare_upgrade_error(ServiceError::AppsRunning { apps }, false)
            .err()
            .expect("text error");
        assert_eq!(apps_text.exit_kind().code(), 4);
    }

    #[tokio::test]
    async fn finish_upgrade_cli_handler_deletes_state_and_emits_json() {
        let dir = tempfile::tempdir().expect("tempdir");
        let state_file = dir.path().join("state.json");
        let state = agent_service::UpgradeState {
            was_installed: false,
            was_running: false,
            port: 8190,
            search_rps: None,
            max_concurrency: None,
            no_keyring: false,
        };
        fs::write(
            &state_file,
            serde_json::to_string(&state).expect("serialize"),
        )
        .expect("write");

        let out = run_service_finish_upgrade(
            FinishUpgradeArgs {
                state_file: state_file.clone(),
            },
            true,
        )
        .await
        .expect("finish upgrade");
        let parsed: serde_json::Value = serde_json::from_str(&out).expect("json");
        assert_eq!(parsed["status"], "ok");
        assert_eq!(parsed["reinstalled"], false);
        assert_eq!(parsed["state"]["port"], 8190);
        assert!(!state_file.exists());
    }
}
