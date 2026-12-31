//! Agent model selection, direct broker snapshots and Brave Search.

use std::collections::{BTreeMap, HashSet};
use std::env;
use std::fmt;
use std::num::NonZeroU64;
use std::sync::Arc;
use std::time::Duration;

use runvil_context::{InferenceBroker, OfflineBroker};
use runvil_host::client::{
    Broker, BrokerConfig, BrokerPool, DEFAULT_BRAVE_BASE_URL, Endpoint, GatewayConfig, RateLimit,
    WebSearchResource,
};
use runvil_types::{
    Error, ErrorCode, ErrorFact, ModelCatalog, ModelId, ModelRole, ModelSelection, SecretString,
    with_fact,
};
use url::Url;

use crate::progress::RunCancel;
use crate::redact::Redactor;

pub(super) const MODEL_RECEIVE_TIMEOUT: Duration = Duration::from_secs(300);
pub(super) const MODEL_MAX_RESPONSE_BYTES: NonZeroU64 = {
    let Some(bytes) = NonZeroU64::new(16 * 1024 * 1024) else {
        panic!("16 MiB response cap is non-zero");
    };
    bytes
};

/// Model routing, role bindings, and web-search configuration supplied by the caller.
#[derive(Clone, Default, PartialEq)]
pub struct ModelOptions {
    /// Run with [`OfflineBroker`] (zero model calls).
    pub offline: bool,
    /// Explicit `--model` override (`<endpoint>/<model>`).
    pub model: Option<String>,
    /// Explicit `--role` CLI overrides (`role_name -> <endpoint>/<model>`).
    pub role_models: BTreeMap<String, String>,
    /// Stored role bindings from the credential store (`role_name -> <provider>/<model>`).
    pub stored_role_models: BTreeMap<String, String>,
    /// Explicit `--brave-key` override for direct Brave Search.
    pub brave_key: Option<String>,
    /// Effective Brave API root for this run, including an environment override.
    pub stored_brave_url: Option<String>,
    /// Explicit `--search-rps` positive finite rate limit override.
    pub search_rps: Option<f64>,
    /// Resolved direct routes, selected by the first segment of a model slug.
    pub endpoints: Vec<Endpoint>,
    /// Routes that must fail locally instead of falling back to another server.
    pub invalid_endpoint_urls: Vec<String>,
    /// Hub root and optional bearer token from the startup credential snapshot.
    pub hub: Option<(String, Option<SecretString>)>,
}

impl fmt::Debug for ModelOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ModelOptions")
            .field("offline", &self.offline)
            .field("explicit_model", &self.model.is_some())
            .field("roles", &self.role_models.len())
            .field("stored_roles", &self.stored_role_models.len())
            .field("endpoints", &self.endpoints.len())
            .field("search_rps", &self.search_rps)
            .finish_non_exhaustive()
    }
}

impl ModelOptions {
    // Standalone callers use the environment at the first live lookup.
    pub(super) fn capture_brave_env(&mut self, read: impl Fn(&str) -> Option<String>) {
        self.brave_key = self.brave_key.take().or_else(|| read("BRAVE_API_KEY"));
        self.stored_brave_url =
            read("BRAVE_SEARCH_BASE_URL").or_else(|| self.stored_brave_url.take());
    }

    pub(super) fn resolve_credentials(
        &mut self,
        store: &runvil_host::keys::KeyStore,
        no_keyring: bool,
    ) -> Result<(), Error> {
        self.resolve_credentials_with(store, no_keyring, non_empty_env)
    }

    pub(super) fn resolve_credentials_with(
        &mut self,
        store: &runvil_host::keys::KeyStore,
        no_keyring: bool,
        read_env: impl Fn(&str) -> Option<String>,
    ) -> Result<(), Error> {
        if self.offline {
            return Ok(());
        }
        let explicit_key = self.brave_key.clone();
        if explicit_key.as_deref() == Some("") {
            let err = runvil_types::SecretString::new("")
                .map_err(|err| with_fact(err, ErrorFact::Reason, "brave_auth"));
            err?;
        }
        let caller_url = self.stored_brave_url.clone();
        let resolved_env = |name: &str| match name {
            "BRAVE_API_KEY" if explicit_key.is_some() => explicit_key.clone(),
            "BRAVE_SEARCH_BASE_URL" => read_env(name).or_else(|| caller_url.clone()),
            _ => read_env(name),
        };
        let lookup = if no_keyring {
            store.resolver().environment_only()
        } else {
            store.resolver()
        };
        let resolved = lookup.with_environment(resolved_env).resolve()?;
        self.hub = resolved
            .huggingface
            .as_ref()
            .map(|hub| (hub.base_url.url().to_owned(), hub.token.clone()));
        self.endpoints.clone_from(&resolved.endpoints);
        self.invalid_endpoint_urls
            .clone_from(&resolved.invalid_endpoint_urls);
        if let Some(error) = resolved.endpoint_error("brave") {
            if explicit_key.is_some() || resolved.brave_key_configured() {
                return Err(brave_base_url_error(error.clone()));
            }
            self.brave_key = None;
            self.stored_brave_url = None;
        } else if let Some(brave) = resolved.brave() {
            if explicit_key.is_none() {
                self.brave_key = brave.key.as_ref().map(|s| s.expose_secret().to_owned());
            }
            if self.brave_key.is_some() {
                self.stored_brave_url = Some(brave.base_url.url().to_owned());
            }
        }
        if no_keyring {
            return Ok(());
        }
        let explicit = self.model.is_some() || read_env("RUNVIL_MODEL").is_some();
        for (role, target) in &resolved.role_models {
            if role != "default" || !explicit {
                self.stored_role_models
                    .entry(role.clone())
                    .or_insert_with(|| target.clone());
            }
        }
        Ok(())
    }

    pub(super) fn add_secrets(&self, redactor: &mut Redactor) {
        if let Some((_, Some(token))) = &self.hub {
            redactor.add_secret(token.expose_secret());
        }
        if let Some(key) = &self.brave_key {
            redactor.add_secret(key);
        }
        for key in self.endpoints.iter().filter_map(|ep| ep.key()) {
            redactor.add_secret(key.expose_secret());
        }
    }
}

pub(super) struct BrokerResolution {
    pub(super) broker: Arc<dyn InferenceBroker>,
    pub(super) model_origin: Option<String>,
    pub(super) web_search: Option<WebSearchResource>,
}

pub(super) fn resolve_broker(
    options: &ModelOptions,
    raw_model: Option<&str>,
    search_rps: Option<f64>,
    redactor: &mut Redactor,
    pool: &BrokerPool,
    default: Option<tokio::sync::MutexGuard<'_, Option<Arc<Broker>>>>,
    cancel: Option<&RunCancel>,
) -> Result<BrokerResolution, Error> {
    if options.offline {
        parse_role_entries(&options.role_models)?;
        return Ok(BrokerResolution {
            broker: Arc::new(OfflineBroker),
            model_origin: None,
            web_search: None,
        });
    }

    let current = default.as_deref().and_then(Option::as_ref);
    let broker = prepare_broker(options, raw_model, redactor, pool, current)?;
    // API paths can contain secrets. Trace only the validated HTTP(S) origin.
    let model_origin = broker
        .routes()
        .next()
        .and_then(|(_, _, endpoint)| Url::parse(endpoint.base_url().url()).ok())
        .map(|url| url.origin().ascii_serialization());
    let web_search = direct_search(options, search_rps, redactor)?;
    // Publish only after every part of this run's configuration succeeded.
    if let Some(mut slot) = default {
        let next = Arc::clone(&broker);
        if let Some(cancel) = cancel {
            // Drop the old broker after releasing the cancellation lock.
            cancel.while_active(|| slot.replace(next))?;
        } else {
            *slot = Some(next);
        }
    }
    Ok(BrokerResolution {
        broker,
        model_origin,
        web_search,
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal helper combining resolved run options, daemon snapshot, and gateway config"
)]
pub(super) fn resolve_gateway_broker(
    options: &ModelOptions,
    raw_model: Option<&str>,
    search_rps: Option<f64>,
    redactor: &mut Redactor,
    pool: &BrokerPool,
    gateway_config: GatewayConfig,
    daemon_catalog: &ModelCatalog,
    daemon_selection: &ModelSelection,
) -> Result<BrokerResolution, Error> {
    if options.offline {
        parse_role_entries(&options.role_models)?;
        return Ok(BrokerResolution {
            broker: Arc::new(OfflineBroker),
            model_origin: None,
            web_search: None,
        });
    }

    let mut merged = options.clone();
    for (role, id) in &daemon_selection.role_models {
        merged
            .stored_role_models
            .entry(role.as_str().to_owned())
            .or_insert_with(|| format!("{}/{}", id.server(), id.name()));
    }
    if raw_model.is_none()
        && let Some(id) = &daemon_selection.selected_model
    {
        merged
            .stored_role_models
            .entry(String::from("default"))
            .or_insert_with(|| format!("{}/{}", id.server(), id.name()));
    }

    let (selection, catalog) = match prepare_broker(&merged, raw_model, redactor, pool, None) {
        Ok(direct) => (
            direct.model_selection(),
            merge_catalogs(&direct.catalog(), daemon_catalog)?,
        ),
        Err(err)
            if matches!(
                err.facts
                    .get(&ErrorFact::Reason)
                    .and_then(serde_json::Value::as_str),
                Some("provider_auth" | "provider_config")
            ) =>
        {
            // When the daemon already knows the selected server(s) (for example
            // from its own environment, keyring, or custom endpoint config),
            // defer credential checks to the daemon instead of rejecting locally.
            let local_cfg =
                direct_config(&merged, raw_model, &merged.role_models, Resolution::Local)?;
            let (selection, local_catalog) = local_cfg.local_models()?;
            if selection_covered_by_daemon(&selection, daemon_catalog) {
                (selection, merge_catalogs(&local_catalog, daemon_catalog)?)
            } else {
                return Err(err);
            }
        }
        Err(err) => return Err(err),
    };

    let model_origin = Url::parse(gateway_config.base_url().url())
        .ok()
        .map(|url| url.origin().ascii_serialization());
    let broker = pool.gateway(
        gateway_config
            .with_request_limits(MODEL_RECEIVE_TIMEOUT, MODEL_MAX_RESPONSE_BYTES)
            .with_catalog(catalog)
            .with_model_selection(selection),
    )?;
    let web_search = direct_search(options, search_rps, redactor)?;
    Ok(BrokerResolution {
        broker: Arc::new(broker),
        model_origin,
        web_search,
    })
}

fn selection_covered_by_daemon(selection: &ModelSelection, daemon_catalog: &ModelCatalog) -> bool {
    let daemon_servers: HashSet<&str> = daemon_catalog
        .models()
        .iter()
        .map(|m| m.id().server())
        .collect();
    if daemon_servers.is_empty() {
        return false;
    }
    selection
        .selected_model
        .iter()
        .chain(selection.role_models.values())
        .all(|id| daemon_servers.contains(id.server()))
}

pub(super) fn missing_gateway_servers(
    options: &ModelOptions,
    raw_model: Option<&str>,
    daemon_selection: &ModelSelection,
    daemon_catalog: &ModelCatalog,
) -> Vec<String> {
    let mut merged = options.clone();
    for (role, id) in &daemon_selection.role_models {
        merged
            .stored_role_models
            .entry(role.as_str().to_owned())
            .or_insert_with(|| format!("{}/{}", id.server(), id.name()));
    }
    if raw_model.is_none()
        && let Some(id) = &daemon_selection.selected_model
    {
        merged
            .stored_role_models
            .entry(String::from("default"))
            .or_insert_with(|| format!("{}/{}", id.server(), id.name()));
    }
    let Ok(local_cfg) = direct_config(&merged, raw_model, &merged.role_models, Resolution::Local)
    else {
        return Vec::new();
    };
    let Ok((selection, _)) = local_cfg.local_models() else {
        return Vec::new();
    };
    let daemon_servers: HashSet<&str> = daemon_catalog
        .models()
        .iter()
        .map(|m| m.id().server())
        .collect();
    let mut missing: Vec<String> = selection
        .selected_model
        .iter()
        .chain(selection.role_models.values())
        .map(|id| id.server().to_owned())
        .filter(|server| !daemon_servers.contains(server.as_str()))
        .collect();
    missing.sort();
    missing.dedup();
    missing
}

pub(super) fn merge_catalogs(
    primary: &ModelCatalog,
    extra: &ModelCatalog,
) -> Result<ModelCatalog, Error> {
    let mut seen: HashSet<ModelId> = HashSet::new();
    let mut descriptors = Vec::new();
    for model in primary
        .models()
        .iter()
        .chain(extra.models().iter())
        .cloned()
    {
        if seen.insert(model.id().clone()) {
            descriptors.push(model);
        }
    }
    ModelCatalog::new(descriptors)
}

pub(super) fn prepare_broker(
    options: &ModelOptions,
    raw_model: Option<&str>,
    redactor: &mut Redactor,
    pool: &BrokerPool,
    current: Option<&Arc<Broker>>,
) -> Result<Arc<Broker>, Error> {
    let config = direct_config(options, raw_model, &options.role_models, Resolution::Live)?;
    let broker = pool.prepare(config, current)?;
    for (_, _, endpoint) in broker.routes() {
        if let Some(key) = endpoint.key() {
            redactor.add_secret(key.expose_secret());
        }
    }
    Ok(broker)
}

#[cfg(test)]
pub(super) fn local_models(
    defaults: &ModelOptions,
    raw_model: Option<&str>,
    roles: &BTreeMap<String, String>,
) -> Result<(runvil_types::ModelSelection, runvil_types::ModelCatalog), Error> {
    let config = direct_config(defaults, raw_model, roles, Resolution::Local)?;
    config.local_models()
}

pub(super) fn parse_role_entries(
    raw_roles: &BTreeMap<String, String>,
) -> Result<Vec<(ModelRole, String)>, Error> {
    let mut out = Vec::with_capacity(raw_roles.len());
    for (role_str, target) in raw_roles {
        let trimmed_target = target.trim();
        if trimmed_target.is_empty() {
            continue;
        }
        let Some(role) = ModelRole::ALL
            .into_iter()
            .find(|r| r.as_str().eq_ignore_ascii_case(role_str.trim()))
        else {
            let err = Error::setup(
                "provider_config",
                format!(
                    "unknown model role `{role_str}` (expected default, strong, small, fast, or creative)"
                ),
            )
            .with_prose(ErrorCode::InvalidValue.prose());
            return Err(with_fact(err, ErrorFact::Reason, "provider_config"));
        };
        out.push((role, trimmed_target.to_owned()));
    }
    Ok(out)
}

#[derive(Clone, Copy)]
enum Resolution {
    Local,
    Live,
}

fn direct_config(
    options: &ModelOptions,
    raw_model: Option<&str>,
    role_models: &BTreeMap<String, String>,
    resolution: Resolution,
) -> Result<BrokerConfig, Error> {
    let cli_roles = parse_role_entries(role_models)?;
    let stored_roles = parse_role_entries(&options.stored_role_models)?;
    let stored = stored_roles.iter().filter(|(role, _)| {
        (*role != ModelRole::Default || raw_model.is_none())
            && !cli_roles.iter().any(|(r, _)| r == role)
    });
    let mut config = match resolution {
        Resolution::Local => {
            // Keep custom names, dialects and deployment roots. Core can
            // describe built-ins without reading environment keys or a vault.
            let endpoints = options.endpoints.iter().map(|ep| {
                Endpoint::new(
                    ep.id(),
                    Arc::clone(ep.provider()),
                    ep.base_url().clone(),
                    None,
                )
            });
            BrokerConfig::new(endpoints.collect::<Result<_, _>>()?)
        }
        Resolution::Live => {
            let selectors = raw_model.into_iter().chain(
                cli_roles
                    .iter()
                    .chain(stored.clone())
                    .map(|(_, slug)| slug.as_str()),
            );
            fresh_config(options, selectors)?
        }
    };
    if let Some(slug) = raw_model {
        check_endpoint_url(options, slug)?;
        config = config.with_model(slug);
    }
    let mut has_selection = raw_model.is_some() || !cli_roles.is_empty();
    let mut fallback = None;
    for (role, slug) in stored {
        // Skip an unavailable optional role only if another route works.
        // A conflicting endpoint or deployment must always fail the run.
        let check = match resolution {
            Resolution::Live => inspect_route(options, &config, slug).map(|_| ()),
            Resolution::Local => check_endpoint_url(options, slug).and_then(|()| {
                config
                    .clone()
                    .with_role(*role, slug)
                    .local_models()
                    .map(|_| ())
            }),
        };
        if let Err(err) = check {
            if *role == ModelRole::Default
                || err
                    .facts
                    .get(&ErrorFact::Reason)
                    .is_some_and(|r| r == "ambiguous_route")
            {
                return Err(err);
            }
            fallback.get_or_insert(err);
            continue;
        }
        config = config.with_role(*role, slug);
        has_selection = true;
    }
    for (role, slug) in cli_roles {
        check_endpoint_url(options, &slug)?;
        config = config.with_role(role, slug);
    }
    if !has_selection {
        return Err(fallback.unwrap_or_else(|| Error::setup(
            "provider_config",
            "Select a live model with `--model <endpoint>/<model>`, RUNVIL_MODEL or a role binding, or pass `--offline` for a model-free run.",
        )));
    }
    Ok(config)
}

pub(super) fn direct_parts(slug: &str) -> Option<(&str, &str)> {
    BrokerConfig::selector_parts(slug)
}

pub(super) fn canonical_server(id: &str) -> &str {
    runvil_host::keys::catalog()
        .iter()
        .find(|entry| {
            entry
                .aliases
                .iter()
                .any(|alias| alias.eq_ignore_ascii_case(id))
        })
        .map_or(id, |entry| entry.id.as_str())
}

fn limited_config(endpoints: Vec<Endpoint>) -> BrokerConfig {
    BrokerConfig::new(endpoints)
        .with_request_limits(MODEL_RECEIVE_TIMEOUT, MODEL_MAX_RESPONSE_BYTES)
}

fn fresh_config<'a>(
    options: &ModelOptions,
    selectors: impl IntoIterator<Item = &'a str>,
) -> Result<BrokerConfig, Error> {
    let servers = selectors
        .into_iter()
        .filter_map(|slug| direct_parts(slug).map(|(id, _)| id));
    Ok(limited_config(snapshot_endpoints(options, servers)?))
}

pub(super) fn snapshot_endpoints<'a>(
    options: &ModelOptions,
    servers: impl IntoIterator<Item = &'a str>,
) -> Result<Vec<Endpoint>, Error> {
    let mut endpoints = options.endpoints.clone();
    // Standalone callers may supply just a built-in slug and an environment
    // key. A resolved endpoint, even one missing a key, takes precedence.
    for id in servers {
        if !endpoints
            .iter()
            .any(|ep| canonical_server(ep.id()).eq_ignore_ascii_case(id))
            && !invalid_url(options, id)
            && let Some(spec) = runvil_host::client::provider_by_name(id)
        {
            let key = non_empty_env(&spec.key_env)
                .map(SecretString::new)
                .transpose()?;
            endpoints.push(Endpoint::from_provider(spec, key)?);
        }
    }
    Ok(endpoints)
}

fn inspect_route(
    options: &ModelOptions,
    config: &BrokerConfig,
    slug: &str,
) -> Result<(Endpoint, ModelId), Error> {
    check_endpoint_url(options, slug)?;
    config.resolve_model(slug)
}

fn invalid_url(options: &ModelOptions, id: &str) -> bool {
    options
        .invalid_endpoint_urls
        .iter()
        .any(|bad| canonical_server(bad).eq_ignore_ascii_case(id))
}

fn check_endpoint_url(options: &ModelOptions, slug: &str) -> Result<(), Error> {
    if let Some((id, _)) = direct_parts(slug)
        && invalid_url(options, id)
    {
        return Err(Error::setup(
            "provider_config",
            format!("invalid base URL for endpoint `{id}`"),
        ));
    }
    Ok(())
}

#[cfg(test)]
pub(super) fn resolve_endpoint(
    options: &ModelOptions,
    slug: &str,
) -> Result<(Endpoint, ModelId), Error> {
    inspect_route(options, &fresh_config(options, [slug])?, slug)
}

pub(super) fn resolve_search_rps(cli_rps: Option<f64>) -> Result<Option<f64>, Error> {
    resolve_search_rps_with(cli_rps, non_empty_env)
}

pub(super) fn resolve_search_rps_with(
    cli_rps: Option<f64>,
    read_env: impl Fn(&str) -> Option<String>,
) -> Result<Option<f64>, Error> {
    if let Some(rps) = cli_rps {
        RateLimit::per_second(rps).map_err(|mut err| {
            err.message =
                format!("invalid --search-rps value: {rps:?} (must be a positive finite number)");
            with_fact(err, ErrorFact::Reason, "cli_search_rps")
        })?;
        return Ok(Some(rps));
    }
    let Some(raw) = read_env("RUNVIL_SEARCH_RPS") else {
        return Ok(None);
    };
    let Ok(rps) = raw.parse::<f64>() else {
        return Err(env_rps_error(format!(
            "invalid RUNVIL_SEARCH_RPS value: {raw:?} (must be a positive finite number)"
        )));
    };
    if !rps.is_finite() {
        return Err(env_rps_error(format!(
            "invalid RUNVIL_SEARCH_RPS value: {raw:?} (must be a positive finite number)"
        )));
    }
    if rps <= 0.0 {
        return Err(env_rps_error(format!(
            "RUNVIL_SEARCH_RPS must be greater than 0, got {raw:?}"
        )));
    }
    RateLimit::per_second(rps).map_err(|mut err| {
        err.message = format!("RUNVIL_SEARCH_RPS value out of range: {raw:?}");
        with_fact(err, ErrorFact::Reason, "env_search_rps")
    })?;
    Ok(Some(rps))
}

fn env_rps_error(message: String) -> Error {
    Error::setup("env_search_rps", message).with_prose(ErrorCode::InvalidValue.prose())
}

pub(super) fn brave_base_url_error(mut err: Error) -> Error {
    err.message = format!("invalid BRAVE_SEARCH_BASE_URL: {}", err.message);
    let err = with_fact(err, ErrorFact::Name, DEFAULT_BRAVE_BASE_URL);
    with_fact(err, ErrorFact::Reason, "brave_base_url")
}

pub(super) fn direct_search(
    options: &ModelOptions,
    search_rps: Option<f64>,
    redactor: &mut Redactor,
) -> Result<Option<WebSearchResource>, Error> {
    let Some(raw_key) = options.brave_key.as_deref() else {
        return Ok(None);
    };
    let secret = SecretString::new(raw_key)
        .map_err(|err| with_fact(err, ErrorFact::Reason, "brave_auth"))?;
    redactor.add_secret(secret.expose_secret());
    let mut resource = WebSearchResource::brave(secret);
    if let Some(base_url) = options.stored_brave_url.as_deref() {
        resource = resource
            .with_base_url(base_url)
            .map_err(brave_base_url_error)?;
    }
    apply_max_rps(resource, search_rps).map(Some)
}

fn apply_max_rps(
    resource: WebSearchResource,
    search_rps: Option<f64>,
) -> Result<WebSearchResource, Error> {
    let Some(rps) = search_rps else {
        return Ok(resource);
    };
    resource
        .with_max_rps(rps)
        .map_err(|err| with_fact(err, ErrorFact::Reason, "cli_search_rps"))
}

pub(super) fn non_empty_env(name: &str) -> Option<String> {
    env::var(name).ok().filter(|value| !value.is_empty())
}

#[cfg(test)]
mod tests {
    use runvil_context::InferenceRequest;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    use super::*;

    async fn request_error(
        broker: &dyn InferenceBroker,
        listener: &TcpListener,
        delay: u64,
        response: &[u8],
    ) -> Error {
        let model = broker.model_selection().selected_model.unwrap();
        let mut reply = broker.infer(InferenceRequest::prompt(model, "hi"), None);
        let mut paused = false;
        let serve = async {
            let (stream, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(stream);
            let mut line = String::new();
            stream.read_line(&mut line).await.unwrap();
            assert!(line.starts_with("POST /v1/chat/completions "));
            let mut length = None;
            loop {
                line.clear();
                assert_ne!(stream.read_line(&mut line).await.unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = Some(value.trim().parse::<usize>().unwrap());
                }
            }
            stream
                .read_exact(&mut vec![0; length.unwrap()])
                .await
                .unwrap();
            // A paused clock can jump to the client deadline while the OS
            // still has loopback I/O pending. Simulate only the server delay.
            if delay != 0 {
                tokio::time::pause();
                paused = true;
                tokio::time::sleep(Duration::from_secs(delay)).await;
            }
            stream.write_all(response).await.unwrap();
            stream
        };
        let error = tokio::select! {
            result = &mut reply => result.unwrap_err(),
            _stream = serve => reply.await.unwrap_err(),
        };
        if paused {
            tokio::time::resume();
        }
        error
    }

    #[tokio::test]
    async fn fresh_and_deferred_keep_agent_limits_and_recovery_facts() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let resolved = runvil_host::keys::KeyStore::in_memory()
            .resolver()
            .environment_only()
            .with_environment(|key| match key {
                "OPENAI_BASE_URL" => Some(format!("http://{}/v1", listener.local_addr().unwrap())),
                "OPENAI_API_KEY" => Some("secret-echo".into()),
                _ => None,
            })
            .resolve()
            .unwrap();
        let options = ModelOptions {
            endpoints: resolved.endpoints,
            role_models: BTreeMap::from([("fast".into(), "openai/fast".into())]),
            ..Default::default()
        };
        let pool = BrokerPool::default();
        let mut redactor = Redactor::default();
        let fresh = resolve_broker(
            &options,
            Some("OPENAI/team/model"),
            None,
            &mut redactor,
            &pool,
            None,
            None,
        )
        .unwrap();
        assert_eq!(redactor.redact_str("secret-echo"), "[REDACTED]");
        let deferred: Arc<dyn InferenceBroker> = prepare_broker(
            &options,
            Some("openai/team/model"),
            &mut redactor,
            &pool,
            None,
        )
        .unwrap();
        assert_eq!(deferred.catalog().models().len(), 2);
        for (broker, slug) in [
            (fresh.broker, "OPENAI/team/model"),
            (deferred, "openai/team/model"),
        ] {
            let rejected = b"HTTP/1.1 403 Forbidden\r\nConnection: close\r\nContent-Length: 11\r\n\r\nsecret-echo";
            let error = request_error(&*broker, &listener, 0, rejected).await;
            assert_eq!(
                error
                    .facts
                    .get(&ErrorFact::Reason)
                    .and_then(serde_json::Value::as_str),
                Some("provider_rejected_key"),
                "{error:?}"
            );
            assert_eq!(error.facts[&ErrorFact::Name], "OPENAI_API_KEY");
            assert_eq!(error.facts[&ErrorFact::Path], slug);
            assert!(!format!("{error:?}").contains("secret-echo"));

            let oversized = b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\nContent-Length: 16777217\r\n\r\n";
            let error = request_error(&*broker, &listener, 0, oversized).await;
            assert_eq!(error.code, ErrorCode::MalformedResponse, "{error:?}");
            assert!(error.message.contains("16777216-byte limit"));

            let error = request_error(&*broker, &listener, 301, rejected).await;
            assert_eq!(error.code, ErrorCode::Timeout);
        }
    }

    #[tokio::test]
    async fn optional_routes_can_fail_but_search_must_succeed_before_publication() {
        let pool = BrokerPool::default();
        let default_broker = tokio::sync::Mutex::new(None);
        let mut options = ModelOptions {
            endpoints: runvil_host::keys::KeyStore::in_memory()
                .resolver()
                .environment_only()
                .with_environment(|_| None)
                .resolve()
                .unwrap()
                .endpoints,
            invalid_endpoint_urls: vec!["gemini".into()],
            stored_role_models: BTreeMap::from([
                ("default".into(), "unsloth/model".into()),
                ("strong".into(), "openai/needs-key".into()),
                ("fast".into(), "google/bad-url".into()),
            ]),
            brave_key: Some(String::new()),
            ..Default::default()
        };
        let mut redactor = Redactor::default();
        let error = resolve_broker(
            &options,
            None,
            None,
            &mut redactor,
            &pool,
            Some(default_broker.lock().await),
            None,
        )
        .err()
        .unwrap();
        assert_eq!(error.facts[&ErrorFact::Reason], "brave_auth");
        assert!(default_broker.try_lock().unwrap().is_none());
        options.brave_key = None;
        let resolved = resolve_broker(
            &options,
            None,
            None,
            &mut redactor,
            &pool,
            Some(default_broker.lock().await),
            None,
        )
        .unwrap();
        let roles = resolved.broker.model_selection().role_models;
        assert_eq!(roles.len(), 1);
        assert_eq!(roles[&ModelRole::Default].server(), "unsloth");
        assert!(default_broker.try_lock().unwrap().is_some());
    }

    #[test]
    fn current_runpod_deployments_must_be_valid_and_unambiguous() {
        let mut options = ModelOptions {
            endpoints: runvil_host::keys::KeyStore::in_memory()
                .resolver()
                .environment_only()
                .with_environment(|name| (name == "RUNPOD_API_KEY").then(|| "key".to_owned()))
                .resolve()
                .unwrap()
                .endpoints,
            ..Default::default()
        };
        let pool = BrokerPool::default();
        let live = |options: &ModelOptions, slug: &str| {
            prepare_broker(options, Some(slug), &mut Redactor::default(), &pool, None)
        };
        let local = |options: &ModelOptions, slug: &str| {
            local_models(options, Some(slug), &options.role_models)
        };
        for slug in ["runpod//team/model", "runpod/../model", "runpod/model"] {
            assert!(local(&options, slug).is_err());
            assert!(live(&options, slug).is_err());
        }
        let slug = "runpod/a/team/model";
        let (roles, _) = local(&options, slug).unwrap();
        let id = roles.selected_model.as_ref().unwrap();
        assert_eq!(id.name(), "team/model");
        assert_eq!(
            live(&options, slug)
                .unwrap()
                .model_selection()
                .selected_model
                .as_ref(),
            Some(id)
        );

        options
            .stored_role_models
            .insert("fast".into(), "runpod/b/team/model".into());
        assert!(local(&options, slug).is_err());
        assert!(live(&options, slug).is_err());
    }
}
