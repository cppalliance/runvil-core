//! Execution of `runvil auth` subcommands and interactive credential recovery.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::{self, BufRead as _, IsTerminal as _, Write as _};

use agent_auth::{
    ChangeNotifier, ConsoleOptions, CredentialSource, CredentialStatus, CredentialStore, Dialect,
    DiscoveredModel, LocalServiceSummary, Provider, ProviderModels, VerifyOutcome, catalog,
    discover_models, find_provider, login_openrouter_pkce, read_secret_line, run_console,
    verify_credential,
};
use agent_host::{
    HostError, ProbeConsent, RoleBindingSpec, SharedRuntime, ToolProbeOutcome, ToolProbeReport,
};
use agent_service::{
    ServiceConfig, cursor_http_mcp_snippet, ensure_running, reload_daemon, run_dir, service_status,
};
use runvil_host::client::{BrokerConfig, GatewayBroker, GatewayConfig, ModelsListResponse};
use runvil_types::{Error, ErrorCode, ErrorFact, SecretString};
use serde::Serialize;
use serde_json::Value;

use crate::cli::{
    AuthAddEndpointArgs, AuthArgs, AuthLoginArgs, AuthRemoveArgs, AuthSetArgs, AuthStatusArgs,
    AuthSubcommand, AuthTestArgs, AuthUiArgs, ModelsArgs, ModelsDefaultArgs, ModelsSubcommand,
};
use crate::diagnostics::{Diagnostic, ErrorFormat, ExitKind};
use crate::mcp_cmd::map_service_error;

#[derive(Serialize)]
struct StatusReport {
    storage_kind: agent_auth::StorageKind,
    storage_label: &'static str,
    providers: Vec<CredentialStatus>,
}

#[derive(Serialize)]
struct TestRow {
    id: String,
    display_name: String,
    key_env: String,
    source: CredentialSource,
    outcome: VerifyOutcome,
}

/// A completed verification can have both a report and a failing exit status.
pub(crate) struct AuthOutput {
    pub(crate) stdout: Option<String>,
    pub(crate) failure: Option<Diagnostic>,
}

pub(crate) async fn execute_auth(args: AuthArgs) -> Result<AuthOutput, Diagnostic> {
    let stdout = match args.action {
        None => {
            let ui = AuthUiArgs {
                focus: args.focus,
                no_open: args.no_open,
            };
            run_ui(ui).await.map(|()| None)
        }
        Some(AuthSubcommand::Ui(ui)) => run_ui(ui).await.map(|()| None),
        Some(AuthSubcommand::Status(status)) => run_status(&status),
        Some(AuthSubcommand::Set(set)) => run_set(set).await.map(|()| None),
        Some(AuthSubcommand::Remove(rm)) => run_remove(&rm).await.map(|()| None),
        Some(AuthSubcommand::Test(test)) => return run_test(test).await,
        Some(AuthSubcommand::Login(login)) => run_login(login).await.map(|()| None),
        Some(AuthSubcommand::AddEndpoint(add)) => run_add_endpoint(&add).await.map(|()| None),
    }?;
    Ok(AuthOutput {
        stdout,
        failure: None,
    })
}

pub(crate) async fn execute_models(args: ModelsArgs) -> Result<Option<String>, Diagnostic> {
    let no_daemon = args.no_daemon || crate::cli::no_daemon_from_env();
    match args.action {
        None => run_models_list(args.provider.as_deref(), args.json, no_daemon).await,
        Some(ModelsSubcommand::Default(default_args)) => {
            run_models_default(&default_args, args.json).await
        }
        Some(ModelsSubcommand::ProbeTools {
            model,
            allow_charge,
        }) => {
            if !allow_charge {
                return Err(Diagnostic::new(
                    ExitKind::UsageOrCheck,
                    "models.consent_required",
                    "Missing --allow-charge.",
                    "The provider may charge for one request, even on timeout.",
                    "Pass --allow-charge only if you accept that cost.",
                ));
            }
            let model = probe_model(&model).ok_or_else(|| Diagnostic::new(
                ExitKind::UsageOrCheck, "models.invalid_probe", "Invalid tool check model or settings.",
                "A check requires one model. Nothing was submitted.",
                r#"Pass endpoint/model or a JSON object such as '{"model":"local/reviewer","effort":"low"}'."#,
            ))?;
            let consent = ProbeConsent::AllowCharge;
            let report = if no_daemon {
                SharedRuntime::new()
                    .with_run_credentials(false, None)
                    .probe_tools(model, consent)
                    .await
            } else {
                let daemon = ensure_running(&ServiceConfig::default())
                    .await
                    .map_err(|err| map_service_error(&err))?;
                agent_mcp::probe_tools(&daemon, &model, consent).await
            }
            .map_err(|error| Diagnostic::new(
                ExitKind::Provider, format!("models.{}", error.code.tag()), error.message,
                "The check did not return a result. A lost reply can still cost money.",
                "Correct the cause. Retry with --allow-charge only if you accept another possible charge.",
            ))?;
            render_probe(&report, args.json).map(Some)
        }
    }
}

fn probe_model(raw: &str) -> Option<RoleBindingSpec> {
    let raw = raw.trim();
    let model = if raw.starts_with('{') {
        // Decode the original text into the binding to preserve duplicate-key
        // errors. A paid check also rejects explicit nulls instead of silently
        // substituting defaults for those settings.
        let model = serde_json::from_str::<RoleBindingSpec>(raw).ok()?;
        if serde_json::from_str::<serde_json::Map<String, Value>>(raw)
            .ok()?
            .values()
            .any(Value::is_null)
        {
            return None;
        }
        model
    } else if raw.starts_with(['[', '"']) {
        return None;
    } else {
        RoleBindingSpec::model_only(raw)
    };
    let selector = model.model();
    BrokerConfig::selector_parts(selector)?;
    (!selector.chars().any(char::is_control) && !selector.contains("://")).then_some(model)
}

fn render_probe(report: &ToolProbeReport, as_json: bool) -> Result<String, Diagnostic> {
    let invalid_report = |_| {
        Diagnostic::new(
            ExitKind::Runtime,
            "models.invalid_report",
            "Could not format the tool check result.",
            "The check finished and may have cost money.",
            "Review the model settings before authorizing another check.",
        )
    };
    if as_json {
        return serde_json::to_string_pretty(report)
            .map(|json| format!("{json}\n"))
            .map_err(invalid_report);
    }
    let outcome = match report.outcome {
        ToolProbeOutcome::Supported => "supported",
        ToolProbeOutcome::Unsupported => "unsupported",
        ToolProbeOutcome::Inconclusive => "inconclusive",
    };
    let settings = serde_json::to_string(&report.effective_settings).map_err(invalid_report)?;
    Ok(format!(
        "{}: tool calling {outcome}\neffective settings: {settings}\ncached: {}\n",
        report.model, report.cached
    ))
}

fn missing_setup_key(failure: &HostError) -> Option<&str> {
    let HostError::Parse { error, .. } = failure else {
        return None;
    };
    if error.facts.get(&ErrorFact::Reason)?.as_str()? != "provider_auth" {
        return None;
    }
    error.facts.get(&ErrorFact::Name)?.as_str()
}

/// Offer the console for a missing setup key. A live failure can follow writes.
pub(crate) async fn maybe_recover_interactively(
    failure: &HostError,
    error_format: ErrorFormat,
) -> Option<String> {
    let key_env = missing_setup_key(failure)?;
    if error_format != ErrorFormat::Text
        || !io::stdin().is_terminal()
        || !io::stderr().is_terminal()
    {
        return None;
    }
    let store = CredentialStore::open_default();
    let provider = store.provider(key_env).ok()?;
    let entry = provider.entry().clone();

    eprintln!(
        "credential missing: {} requires `{}`.",
        entry.display_name, entry.key_env
    );
    eprint!(
        "Open Runvil Credentials Console in your browser to configure {} now? [Y/n] ",
        entry.display_name
    );
    let _ = io::stderr().flush();

    let mut reply = String::new();
    if io::stdin().lock().read_line(&mut reply).is_err() {
        return None;
    }
    let trimmed = reply.trim();
    if !trimmed.is_empty()
        && !trimmed.eq_ignore_ascii_case("y")
        && !trimmed.eq_ignore_ascii_case("yes")
    {
        return None;
    }

    let opts = ConsoleOptions {
        focus: Some(entry.id.clone()),
        open_browser: true,
        display_version: Some(agent_host::DISPLAY_VERSION.to_owned()),
        on_change: Some(daemon_change_notifier()),
        ..ConsoleOptions::default()
    };
    if run_console(&store, opts).await.is_err() {
        return None;
    }
    let has_key = provider.resolve().ok().and_then(|r| r.key).is_some();
    has_key.then_some(entry.id)
}

async fn load_local_service_summary() -> Option<LocalServiceSummary> {
    let cfg = ServiceConfig::default();
    let status = service_status(&cfg).await.ok()?;
    let (running, port, mcp_url) = status.daemon.as_ref().map_or_else(
        || (false, cfg.effective_port(), status.mcp_url.clone()),
        |daemon| (true, daemon.port, daemon.mcp_url()),
    );
    Some(LocalServiceSummary {
        installed: status.installed,
        running,
        port,
        mcp_url,
        mcp_snippet: cursor_http_mcp_snippet(port),
    })
}

async fn notify_daemon_reload() {
    if let Err(err) = reload_daemon(&run_dir()).await {
        eprintln!("warning: live daemon reload failed: {err}");
    }
}

fn daemon_change_notifier() -> ChangeNotifier {
    ChangeNotifier::new(|| async {
        reload_daemon(&run_dir())
            .await
            .map(|_| ())
            .map_err(|err| err.to_string())
    })
}

async fn run_ui(args: AuthUiArgs) -> Result<(), Diagnostic> {
    let store = CredentialStore::open_default();
    let options = ConsoleOptions {
        focus: args.focus,
        open_browser: !args.no_open,
        local_service: load_local_service_summary().await,
        display_version: Some(agent_host::DISPLAY_VERSION.to_owned()),
        on_change: Some(daemon_change_notifier()),
        ..ConsoleOptions::default()
    };
    run_console(&store, options).await.map_err(map_auth_error)
}

fn run_status(args: &AuthStatusArgs) -> Result<Option<String>, Diagnostic> {
    let store = CredentialStore::open_default();
    let providers = store.list_status().map_err(map_auth_error)?;
    if args.json {
        let payload = StatusReport {
            storage_kind: store.storage_kind(),
            storage_label: store.storage_kind().label(),
            providers,
        };
        let text = serde_json::to_string_pretty(&payload).unwrap_or_else(|_| String::from("{}"));
        return Ok(Some(format!("{text}\n")));
    }

    let mut out = String::new();
    let _ = writeln!(out, "keystore: {}", store.storage_kind().label());
    let _ = writeln!(
        out,
        "{:<12} {:<18} {:<24} {:<10} HINT",
        "ID", "PROVIDER", "ENV VAR", "SOURCE"
    );
    for row in &providers {
        let src = match row.source {
            CredentialSource::Env => "env",
            CredentialSource::Keyring => "keyring",
            CredentialSource::Vault => "vault",
            CredentialSource::Memory => "memory",
            CredentialSource::Unset => "unset",
            CredentialSource::Custom => "custom",
        };
        let hint = row.hint.as_deref().unwrap_or("-");
        let _ = writeln!(
            out,
            "{:<12} {:<18} {:<24} {:<10} {hint}",
            row.id, row.display_name, row.key_env, src
        );
    }
    Ok(Some(out))
}

async fn run_set(mut args: AuthSetArgs) -> Result<(), Diagnostic> {
    let store = CredentialStore::open_default();
    let provider = store.provider(&args.provider).map_err(map_auth_error)?;
    let entry = provider.entry().clone();
    // A Hub token is bound to its saved root. If HF_ENDPOINT selects a
    // mirror, save the same root that receives the verification request.
    if entry.kind == agent_auth::ProviderKind::Asset && args.url.is_none() {
        args.url = Some(provider.resolve().map_err(map_auth_error)?.base_url.into());
    }
    let from_stdin = args.stdin || !io::stdin().is_terminal();
    let prompt = format!(
        "Paste {} ({}) [input hidden]: ",
        entry.display_name, entry.key_env
    );
    let raw = read_secret_line(&prompt, from_stdin).map_err(map_auth_error)?;

    if args.verify {
        let url = match &args.url {
            Some(url) => url.clone(),
            None => provider.resolve().map_err(map_auth_error)?.base_url.into(),
        };
        let outcome = verify_credential(&entry, &raw, &url)
            .await
            .map_err(map_auth_error)?;
        if !outcome.is_valid() {
            return Err(Diagnostic::new(
                ExitKind::Provider,
                "provider.auth_failed",
                verify_message(&outcome),
                "The provider credentials could not be verified.",
                format!(
                    "Generate a fresh key at {} and retry `runvil auth set {}`.",
                    entry.console_url, entry.id
                ),
            ));
        }
    }

    let (settings_storage, key_storage) = match args.url.as_deref() {
        Some(url) => provider.set_key_and_base_url(&raw, url),
        None => provider.set_key(&raw).map(|kind| (None, kind)),
    }
    .map_err(map_auth_error)?;
    eprintln!(
        "saved: {} ({}) stored in {}",
        entry.display_name,
        entry.key_env,
        format_storage_locations(settings_storage, Some(key_storage))
    );
    notify_daemon_reload().await;
    Ok(())
}

async fn run_remove(args: &AuthRemoveArgs) -> Result<(), Diagnostic> {
    let store = CredentialStore::open_default();
    let provider = store.provider(&args.provider).map_err(map_auth_error)?;
    let entry = provider.entry();
    let is_custom = provider.is_custom();
    let removed = if is_custom {
        provider.remove_custom_endpoint()
    } else {
        provider.clear_key()
    }
    .map_err(map_auth_error)?;
    if removed {
        if is_custom {
            eprintln!(
                "removed: custom endpoint `{}` ({})",
                entry.id, entry.key_env
            );
        } else {
            eprintln!("removed: {} ({})", entry.display_name, entry.key_env);
        }
        notify_daemon_reload().await;
    } else {
        eprintln!(
            "unchanged: no stored key found for {} ({})",
            entry.display_name, entry.key_env
        );
    }
    Ok(())
}

async fn run_add_endpoint(args: &AuthAddEndpointArgs) -> Result<(), Diagnostic> {
    let dialect = match args.dialect.trim().to_ascii_lowercase().as_str() {
        "openai" => Dialect::OpenAi,
        "openai-responses" => Dialect::OpenAiResponses,
        "anthropic" => Dialect::Anthropic,
        "gemini" => Dialect::Gemini,
        other => {
            return Err(Diagnostic::new(
                ExitKind::UsageOrCheck,
                "auth.invalid_input",
                format!("unsupported custom endpoint dialect `{other}`"),
                "Dialect must be openai, openai-responses, anthropic, or gemini.",
                "Choose a wire dialect with `--dialect`. See `runvil auth add-endpoint --help`.",
            ));
        }
    };
    let secret = if args.stdin {
        Some(read_secret_line("", true).map_err(map_auth_error)?)
    } else {
        None
    };
    let store = CredentialStore::open_default();
    let saved = store
        .upsert_custom_endpoint(
            &args.id,
            args.name.as_deref().unwrap_or(""),
            &args.url,
            dialect,
            secret.as_deref(),
        )
        .map_err(map_auth_error)?;
    eprintln!(
        "saved: custom endpoint `{}` -> {} ({}, use `--model {}/<model>`)",
        saved.entry.id,
        saved.entry.base_url,
        format_storage_locations(Some(saved.settings_storage), saved.key_storage),
        saved.entry.id
    );
    notify_daemon_reload().await;
    Ok(())
}

fn format_storage_locations(
    settings_storage: Option<agent_auth::StorageKind>,
    key_storage: Option<agent_auth::StorageKind>,
) -> String {
    match (settings_storage, key_storage) {
        (Some(settings), Some(key)) if settings != key => {
            format!("settings in {}, key in {}", settings.label(), key.label())
        }
        (Some(settings), Some(_) | None) => settings.label().to_owned(),
        (None, Some(key)) => key.label().to_owned(),
        (None, None) => String::from("unchanged"),
    }
}

fn render_test_rows(rows: &[TestRow], as_json: bool) -> String {
    if as_json {
        let json = serde_json::to_string_pretty(rows).unwrap_or_else(|_| String::from("[]"));
        return format!("{json}\n");
    }
    if rows.is_empty() {
        return String::from("no configured credentials found (run `runvil auth` to add keys)\n");
    }
    let mut out = String::new();
    for row in rows {
        let tag = if row.outcome.is_valid() { "ok" } else { "FAIL" };
        let _ = writeln!(
            out,
            "[{tag:<4}] {:<16} ({}) - {}",
            row.display_name,
            row.key_env,
            verify_message(&row.outcome)
        );
    }
    out
}

async fn run_test(args: AuthTestArgs) -> Result<AuthOutput, Diagnostic> {
    let store = CredentialStore::open_default();
    let targets: Vec<Provider> = if let Some(query) = args.provider.as_deref() {
        let provider = store.provider(query).map_err(map_auth_error)?;
        vec![provider]
    } else {
        store.providers().map_err(map_auth_error)?
    };

    let mut rows = Vec::new();
    for provider in &targets {
        let entry = provider.entry();
        let resolved = match provider.resolve() {
            Ok(resolved) => resolved,
            Err(err) => {
                if args.provider.is_some() {
                    return Err(map_auth_error(err));
                }
                rows.push(TestRow {
                    id: entry.id.clone(),
                    display_name: entry.display_name.clone(),
                    key_env: entry.key_env.clone(),
                    source: CredentialSource::Unset,
                    outcome: VerifyOutcome::Unreachable {
                        message: err.message,
                    },
                });
                continue;
            }
        };
        let Some(secret) = resolved.key else {
            if args.provider.is_some() {
                return Err(Diagnostic::new(
                    ExitKind::Provider,
                    "provider.auth_failed",
                    format!(
                        "{} (`{}`) is not configured",
                        entry.display_name, entry.key_env
                    ),
                    "The provider credentials are not configured.",
                    format!(
                        "Run `runvil login {}` or `runvil auth set {}` first.",
                        entry.id, entry.id
                    ),
                ));
            }
            continue;
        };
        let outcome = verify_credential(entry, secret.expose_secret(), resolved.base_url.url())
            .await
            .map_err(map_auth_error)?;
        rows.push(TestRow {
            id: entry.id.clone(),
            display_name: entry.display_name.clone(),
            key_env: entry.key_env.clone(),
            source: resolved.source,
            outcome,
        });
    }

    let failure = rows.iter().any(|row| !row.outcome.is_valid()).then(|| {
        Diagnostic::new(
            ExitKind::Provider,
            "provider.auth_failed",
            "one or more configured API keys failed verification",
            "The provider credentials could not be verified.",
            "Check provider availability or run `runvil auth` to replace rejected credentials.",
        )
    });
    Ok(AuthOutput {
        stdout: Some(render_test_rows(&rows, args.json)),
        failure,
    })
}

async fn run_login(args: AuthLoginArgs) -> Result<(), Diagnostic> {
    let entry = find_provider(&args.provider).map_err(map_auth_error)?;
    if entry.id != "openrouter" {
        return Err(Diagnostic::new(
            ExitKind::UsageOrCheck,
            "auth.oauth_unsupported",
            format!(
                "`{}` uses dashboard API keys rather than browser OAuth PKCE",
                entry.display_name
            ),
            "This provider requires an API key created in its web console.",
            format!(
                "Run `runvil auth --focus {}` (opens {} in one click) or `runvil auth set {}`.",
                entry.id, entry.console_url, entry.id
            ),
        ));
    }
    let store = CredentialStore::open_default();
    let kind = login_openrouter_pkce(&store, !args.no_open)
        .await
        .map_err(map_auth_error)?;
    eprintln!(
        "saved: OpenRouter (OPENROUTER_API_KEY) minted and stored in {}",
        kind.label()
    );
    notify_daemon_reload().await;
    Ok(())
}

fn verify_message(outcome: &VerifyOutcome) -> String {
    match outcome {
        VerifyOutcome::Valid { message }
        | VerifyOutcome::ValidRateLimited { message }
        | VerifyOutcome::InvalidCredentials { message, .. }
        | VerifyOutcome::Unreachable { message } => message.clone(),
    }
}

fn map_auth_error(error: Error) -> Diagnostic {
    let reason = error.facts.get(&ErrorFact::Reason).and_then(Value::as_str);
    match (error.code, reason) {
        (ErrorCode::Canceled, _) => Diagnostic::new(
            ExitKind::Canceled,
            "auth.canceled",
            error.message,
            "Login canceled.",
            "Run `runvil login` to start again.",
        ),
        (ErrorCode::Io, _) => Diagnostic::new(
            ExitKind::Runtime,
            "auth.io_error",
            error.message,
            "Local credential I/O failed.",
            "Check local storage, terminal and socket permissions.",
        ),
        (_, Some("unknown_provider")) => Diagnostic::new(
            ExitKind::UsageOrCheck,
            "auth.unknown_provider",
            error.message,
            "Unknown credential provider identifier.",
            format!(
                "Pass one of the supported providers ({}).",
                catalog()
                    .iter()
                    .map(|e| e.id.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        ),
        (
            ErrorCode::InvalidValue,
            Some(
                "invalid_secret"
                | "invalid_url"
                | "invalid_role"
                | "invalid_endpoint_id"
                | "invalid_config"
                | "empty_secret"
                | "config_too_large"
                | "edit_too_large",
            ),
        ) => Diagnostic::new(
            ExitKind::UsageOrCheck,
            "auth.invalid_input",
            error.message,
            "Invalid credential or provider setting.",
            "Correct the reported setting and retry.",
        ),
        _ => Diagnostic::new(
            ExitKind::Provider,
            "auth.store_error",
            error.message,
            "Credential storage or OAuth exchange failed.",
            "Run `runvil auth status` to inspect your credential store.",
        ),
    }
}

async fn run_models_list(
    provider_filter: Option<&str>,
    as_json: bool,
    no_daemon: bool,
) -> Result<Option<String>, Diagnostic> {
    let store = CredentialStore::open_default();
    let providers = if no_daemon {
        discover_models(&store, provider_filter)
            .await
            .map_err(map_auth_error)?
    } else {
        let daemon = ensure_running(&ServiceConfig::default())
            .await
            .map_err(|err| map_service_error(&err))?;
        let token = SecretString::new(&daemon.token).map_err(map_auth_error)?;
        let config = GatewayConfig::from_url(&daemon.base_url())
            .map_err(map_auth_error)?
            .with_token(token);
        let broker = GatewayBroker::new(config).map_err(map_auth_error)?;
        let list = broker
            .fetch_models(provider_filter, Some(true))
            .await
            .map_err(map_auth_error)?;
        group_gateway_models(&store, list)
    };
    Ok(Some(render_models_list(&providers, as_json)))
}

fn group_gateway_models(store: &CredentialStore, list: ModelsListResponse) -> Vec<ProviderModels> {
    let mut grouped: BTreeMap<String, Vec<DiscoveredModel>> = BTreeMap::new();
    for entry in list.data {
        let provider_id = entry.owned_by.unwrap_or_else(|| {
            let server = entry.runvil.id().server();
            if server == "openai-responses" {
                String::from("openai")
            } else {
                server.to_owned()
            }
        });
        grouped
            .entry(provider_id)
            .or_default()
            .push(DiscoveredModel::from_descriptor(entry.id, &entry.runvil));
    }

    grouped
        .into_iter()
        .map(|(provider_id, models)| {
            let display_name = store
                .provider(&provider_id)
                .ok()
                .map(|p| p.entry().display_name.clone())
                .or_else(|| {
                    find_provider(&provider_id)
                        .ok()
                        .map(|e| e.display_name.clone())
                })
                .unwrap_or_else(|| provider_id.clone());
            ProviderModels {
                provider_id,
                display_name,
                models,
                error: None,
            }
        })
        .collect()
}

fn render_models_list(providers: &[ProviderModels], as_json: bool) -> String {
    if as_json {
        let text = serde_json::to_string_pretty(providers).unwrap_or_else(|_| String::from("[]"));
        return format!("{text}\n");
    }
    if providers.is_empty() {
        return String::from(
            "no configured model providers found (run `runvil login` to add API keys)\n",
        );
    }
    let mut out = String::new();
    for prov in providers {
        if let Some(ref err) = prov.error {
            let _ = writeln!(
                out,
                "# {} ({}) - error: {err}",
                prov.display_name, prov.provider_id
            );
            continue;
        }
        let _ = writeln!(
            out,
            "# {} ({} model{})",
            prov.display_name,
            prov.models.len(),
            if prov.models.len() == 1 { "" } else { "s" }
        );
        for m in &prov.models {
            let ctx = m
                .context
                .map_or_else(|| String::from("-"), |c| format!("{c}"));
            let dep = match &m.deprecation {
                Some(dep) => match &dep.replacement {
                    Some(rep) => format!(" [{} -> {rep}]", dep.status),
                    None => format!(" [{}]", dep.status),
                },
                None => String::new(),
            };
            let _ = writeln!(
                out,
                "  {:<44} {:<28} kind={:<10} context={ctx}{dep}",
                m.slug, m.display_name, m.kind
            );
        }
    }
    out
}

async fn run_models_default(
    args: &ModelsDefaultArgs,
    as_json: bool,
) -> Result<Option<String>, Diagnostic> {
    let store = CredentialStore::open_default();
    if args.clear {
        store.set_default_model(None).map_err(map_auth_error)?;
        notify_daemon_reload().await;
        eprintln!("cleared: default model unset");
        return Ok(None);
    }
    if let Some(ref model_slug) = args.model {
        store
            .set_default_model(Some(model_slug))
            .map_err(map_auth_error)?;
        notify_daemon_reload().await;
        eprintln!("saved: default model -> `{model_slug}`");
        return Ok(None);
    }
    let val = store.default_model().map_err(map_auth_error)?;
    if as_json {
        let payload = serde_json::json!({ "default": val });
        return Ok(Some(format!("{payload}\n")));
    }
    Ok(Some(format!(
        "default: {}\n",
        val.as_deref().unwrap_or("(unset)")
    )))
}

#[cfg(test)]
mod tests {
    use runvil_types::{Error, ErrorCode, ErrorFact};
    use serde_json::Value;

    use super::{ExitKind, HostError, map_auth_error, missing_setup_key};

    #[test]
    fn only_missing_setup_keys_allow_interactive_retry() {
        let error = |reason: &str| {
            let mut err = Error::new(ErrorCode::InvalidValue, "test", "test");
            err.facts.insert(ErrorFact::Reason, Value::from(reason));
            err.facts.insert(ErrorFact::Name, Value::from("TEST_KEY"));
            Box::new(err)
        };
        let setup = |reason| HostError::Parse {
            error: error(reason),
            notes: vec![],
            extra_facts: vec![],
        };
        assert_eq!(missing_setup_key(&setup("provider_auth")), Some("TEST_KEY"));
        assert_eq!(missing_setup_key(&setup("provider_rejected_key")), None);
        let live = HostError::Runtime {
            error: error("provider_auth"),
            notes: vec![],
            extra_facts: vec![],
        };
        assert_eq!(missing_setup_key(&live), None);
    }

    #[test]
    fn canceled_login_reports_cancellation() {
        let diagnostic = map_auth_error(Error::canceled());
        assert_eq!(diagnostic.code(), "auth.canceled");
        assert_eq!(diagnostic.exit_kind(), ExitKind::Canceled);
    }
}
