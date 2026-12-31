//! CLI execution handlers for `runvil serve`, `runvil mcp`, and `runvil service`.

use std::fmt::{self, Write as _};

use agent_mcp::{BridgeOptions, McpError, ServeOptions, run_stdio_bridge, serve};
use agent_service::{
    ServiceConfig, ServiceError, cursor_http_mcp_snippet, default_port, ensure_running,
    install_service, run_dir, service_status, stop_daemon, uninstall_service,
};

use crate::cli::{McpArgs, ServeArgs, ServiceAction, ServiceArgs};
use crate::diagnostics::{Diagnostic, ExitKind};

pub(crate) async fn execute_serve(args: ServeArgs) -> Result<(), Diagnostic> {
    let options = ServeOptions {
        port: args.port.unwrap_or_else(default_port),
        idle_timeout_secs: args.idle_timeout.map(std::num::NonZeroU64::get),
        search_rps: args.search_rps,
        max_concurrency: args.max_concurrency,
        no_keyring: args.no_keyring,
        run_dir: None,
        credentials_dir: None,
        publish_daemon_file: true,
    };
    serve(options).await.map_err(|err| map_mcp_error(&err))
}

pub(crate) async fn execute_mcp(args: McpArgs) -> Result<(), Diagnostic> {
    let options = BridgeOptions {
        url: args.url,
        port: args.port.unwrap_or_else(default_port),
        no_autostart: args.no_autostart,
        idle_timeout_secs: Some(args.idle_timeout.map_or(
            agent_service::DEFAULT_IDLE_TIMEOUT_SECS,
            std::num::NonZeroU64::get,
        )),
        search_rps: args.search_rps,
        max_concurrency: args.max_concurrency,
        no_keyring: args.no_keyring,
        run_dir: None,
    };
    run_stdio_bridge(options)
        .await
        .map_err(|err| map_mcp_error(&err))
}

pub(crate) async fn execute_service(args: ServiceArgs) -> Result<String, Diagnostic> {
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
        ServiceAction::Install => run_service_install(&cfg, args.json).await,
        ServiceAction::Uninstall => run_service_uninstall(args.json).await,
        ServiceAction::Status => run_service_status(&cfg, args.json).await,
        ServiceAction::Start => run_service_start(&cfg, args.json).await,
        ServiceAction::Stop => run_service_stop(args.json).await,
        ServiceAction::Kill => {
            let killed = agent_service::kill_local_processes()
                .await
                .map_err(|err| map_service_error(&ServiceError::Io(err)))?;
            if args.json {
                Ok(format_json_line(&serde_json::json!({ "killed": killed })))
            } else {
                Ok(format!("Stopped {killed} local Runvil process(es).\n"))
            }
        }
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

fn map_service_error(error: &impl fmt::Display) -> Diagnostic {
    Diagnostic::new(
        ExitKind::Runtime,
        "service.error",
        error.to_string(),
        "Runvil background service operation failed.",
        "Run `runvil service status` to inspect daemon state, or launch `runvil serve` in the foreground to view logs.",
    )
}
