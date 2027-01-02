//! Agent model selection, direct broker snapshots and Brave Search.

use std::collections::{BTreeMap, HashSet};
use std::env;
use std::fmt;
use std::num::NonZeroU64;
use std::sync::Arc;
use std::time::Duration;

use runvil_context::{InferenceBroker, InferenceRequest, InferenceResponse, OfflineBroker};
use runvil_host::client::{
    Broker, BrokerConfig, BrokerPool, DEFAULT_BRAVE_BASE_URL, Endpoint, GatewayConfig, RateLimit,
    WebSearchResource,
};
use runvil_types::{
    BoxFuture, Error, ErrorCode, ErrorFact, ModelCatalog, ModelDescriptor, ModelId, ModelRole,
    ModelRoleMember, ModelSelection, RoleAssignment as Selection, SecretString, StreamEventSink,
    with_fact,
};
use url::Url;

use super::precedence::{
    BindingRequirement, ResolvedRoleBindings, RoleLayers,
    parse_role_entries as parse_precedence_roles, resolve_role_bindings,
};
use super::probe::ProbeCache;
use super::{RoleAssignment, RoleBindingSpec, SharedRuntime, role_spec};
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
    /// Explicit `--role` CLI or MCP `roles` overrides.
    pub role_models: BTreeMap<String, RoleAssignment>,
    /// Workspace `runvil.toml` `[models]` role bindings.
    pub workspace_roles: BTreeMap<String, RoleAssignment>,
    /// Stored default model from the credential store (`<provider>/<model>`).
    pub stored_default_model: Option<String>,
    /// Explicit `<endpoint>/<model>` deployments registered into `ModelCatalog`
    /// independently of bound roles.
    pub catalog_models: Vec<String>,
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
            .field("workspace_roles", &self.workspace_roles.len())
            .field("stored_default_model", &self.stored_default_model.is_some())
            .field("catalog_models", &self.catalog_models.len())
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
        if !explicit && self.stored_default_model.is_none() {
            self.stored_default_model
                .clone_from(&resolved.default_model);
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

// Agent pins identify deployments. The direct client identifies upstream models,
// which can have a shorter name even on the same server.
pub(super) struct DirectBroker {
    inner: Arc<Broker>,
    probes: ProbeCache,
    destinations: BTreeMap<ModelId, ModelId>,
    selection: ModelSelection,
    catalog: ModelCatalog,
}

impl DirectBroker {
    fn prepare(
        pool: &BrokerPool,
        probes: ProbeCache,
        config: BrokerConfig,
        current: Option<&Arc<Self>>,
        redactor: &mut Redactor,
    ) -> Result<Arc<Self>, Error> {
        let inner = pool.prepare(config, current.map(|active| &active.inner))?;
        for (_, _, endpoint) in inner.routes() {
            if let Some(key) = endpoint.key() {
                redactor.add_secret(key.expose_secret());
            }
        }
        if let Some(active) = current
            && Arc::ptr_eq(&inner, &active.inner)
        {
            return Ok(Arc::clone(active));
        }

        // Translate the client's validated snapshot as a whole, after it has
        // rejected conflicting endpoints, profiles and upstream identities.
        let mut ids = BTreeMap::new();
        let mut descriptors = Vec::new();
        for (slug, upstream, _) in inner.routes() {
            let info = logical_descriptor(slug, inner.model(upstream)?.model_info())?;
            ids.insert(upstream, info.id().clone());
            descriptors.push(info);
        }
        let mut selection = inner.model_selection();
        if let Some(id) = &mut selection.selected_model {
            id.clone_from(&ids[id]);
        }
        for assignment in selection.roles.values_mut() {
            let members = match assignment {
                Selection::Scalar(member) => std::slice::from_mut(member),
                Selection::List(members) => members.as_mut_slice(),
            };
            for member in members {
                member.id.clone_from(&ids[&member.id]);
            }
        }
        let catalog = ModelCatalog::new(descriptors)?;
        let destinations = ids
            .into_iter()
            .map(|(upstream, id)| (id, upstream.clone()))
            .collect();
        Ok(Arc::new(Self {
            inner,
            probes,
            destinations,
            selection,
            catalog,
        }))
    }

    pub(super) fn routes(&self) -> impl Iterator<Item = (&str, &ModelId, &Endpoint)> {
        self.inner.routes()
    }

    fn provider_request(&self, request: InferenceRequest) -> Result<InferenceRequest, Error> {
        // Never retry by upstream name: a missing a/m can be the upstream
        // name of another deployment b/a/m.
        let upstream = self.destinations.get(request.model()).ok_or_else(|| {
            Error::specific(
                ErrorCode::Unavailable,
                format!(
                    "no direct provider client configured for `{}/{}`",
                    request.model().server(),
                    request.model().name()
                ),
            )
        })?;
        provider_request(&self.inner, upstream, request, &self.probes)
    }
}

impl InferenceBroker for DirectBroker {
    fn model_selection(&self) -> ModelSelection {
        self.selection.clone()
    }

    fn catalog(&self) -> ModelCatalog {
        self.catalog.clone()
    }

    fn supports_streaming(&self) -> bool {
        self.inner.supports_streaming()
    }

    fn infer(
        &self,
        request: InferenceRequest,
        on_event: Option<StreamEventSink>,
    ) -> BoxFuture<'static, Result<InferenceResponse, Error>> {
        match self.provider_request(request) {
            Ok(request) => self.inner.infer(request, on_event),
            Err(error) => Box::pin(std::future::ready(Err(error))),
        }
    }
}

pub(super) fn provider_request(
    broker: &Broker,
    upstream: &ModelId,
    request: InferenceRequest,
    probes: &ProbeCache,
) -> Result<InferenceRequest, Error> {
    let same_id = request.model() == upstream;
    if same_id && !probes.may_block(&request) {
        return Ok(request);
    }
    // Check the frozen selection against this route before constructing the
    // provider turn. Only effective settings belong on the wire.
    let model = broker.model(upstream)?;
    let mut info = model.model_info().clone();
    info.id.clone_from(request.model());
    let resolved = request.resolve_for(&info)?;
    probes.check_request(&model, &resolved)?;
    if same_id {
        return Ok(resolved);
    }
    InferenceRequest::new(
        upstream.clone(),
        resolved.projection().clone(),
        resolved.tools().to_vec(),
        resolved.options().clone(),
    )
}

pub(super) fn resolve_broker(
    options: &ModelOptions,
    raw_model: Option<&str>,
    search_rps: Option<f64>,
    redactor: &mut Redactor,
    runtime: &SharedRuntime,
    default: Option<tokio::sync::MutexGuard<'_, Option<Arc<DirectBroker>>>>,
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
    let broker = prepare_broker(options, raw_model, redactor, runtime, current)?;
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

pub(super) fn gateway_bindings(
    options: &ModelOptions,
    raw_model: Option<&str>,
    daemon_selection: &ModelSelection,
) -> Result<ResolvedRoleBindings, Error> {
    resolve_role_bindings(&RoleLayers {
        request_model: options.model.as_deref(),
        request_roles: Some(&options.role_models),
        workspace_roles: Some(&options.workspace_roles),
        host_default_model: raw_model,
        stored_default_model: options.stored_default_model.as_deref(),
        daemon_selection: Some(daemon_selection),
    })
}

pub(super) fn resolve_gateway_broker(
    options: &ModelOptions,
    bindings: &ResolvedRoleBindings,
    search_rps: Option<f64>,
    redactor: &mut Redactor,
    pool: &BrokerPool,
    gateway_config: GatewayConfig,
    daemon_catalog: &ModelCatalog,
) -> Result<BrokerResolution, Error> {
    let (selection, catalog) =
        resolve_gateway_snapshot(options, bindings, daemon_catalog, redactor, pool)?;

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

enum GatewayTarget {
    Local(ModelId),
    Daemon {
        id: ModelId,
        descriptor: Option<Box<ModelDescriptor>>,
    },
}

fn resolve_gateway_snapshot(
    options: &ModelOptions,
    bindings: &ResolvedRoleBindings,
    daemon_catalog: &ModelCatalog,
    redactor: &mut Redactor,
    pool: &BrokerPool,
) -> Result<(ModelSelection, ModelCatalog), Error> {
    let all_selectors = bindings
        .all_slugs()
        .chain(options.catalog_models.iter().map(String::as_str));
    let live_base = fresh_config(options, all_selectors)?;
    let local_base = keyless_local_config(options)?;
    let daemon_servers: HashSet<&str> = daemon_catalog
        .models()
        .iter()
        .map(|m| m.id().server())
        .collect();

    let mut local_slugs = Vec::new();
    let mut selection = ModelSelection::default();
    let mut extra_descriptors = BTreeMap::new();
    // Register local deployments independently of role shape. A single role
    // can interleave local and daemon routes, including repeated deployments.
    let mut register = |slug: &str| -> Result<ModelId, Error> {
        match resolve_gateway_target(
            options,
            &live_base,
            &local_base,
            daemon_catalog,
            &daemon_servers,
            slug,
        )? {
            GatewayTarget::Local(id) => {
                local_slugs.push(slug.to_owned());
                Ok(id)
            }
            GatewayTarget::Daemon { id, descriptor } => {
                if let Some(info) = descriptor {
                    extra_descriptors.entry(id.clone()).or_insert(*info);
                }
                Ok(id)
            }
        }
    };
    selection.selected_model = bindings
        .selected_model
        .as_deref()
        .map(&mut register)
        .transpose()?;
    for (role, binding) in &bindings.role_models {
        let mut resolve = |spec: &RoleBindingSpec| {
            register(spec.model()).map(|id| ModelRoleMember {
                id,
                options: spec.options().clone(),
            })
        };
        let assignment = match &binding.assignment {
            RoleAssignment::Scalar(spec) => match resolve(spec) {
                Ok(member) => Selection::Scalar(member),
                Err(err)
                    if binding.requirement(role) == BindingRequirement::Optional
                        && !is_ambiguous_route(&err) =>
                {
                    continue;
                }
                Err(err) => return Err(err),
            },
            RoleAssignment::List(members) => Selection::List(
                members
                    .iter()
                    .enumerate()
                    .map(|(i, spec)| resolve(spec).map_err(|e| role_spec::indexed(e, role, i)))
                    .collect::<Result<_, _>>()?,
            ),
        };
        selection.roles.insert(role.clone(), assignment);
    }
    for slug in options
        .catalog_models
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
    {
        register(slug)?;
    }
    let local_config = live_base.with_catalog_models(local_slugs);
    // Only the projected catalog is used here. The gateway checks its own
    // credentials and probe results at the time of the actual provider call.
    let local_broker =
        DirectBroker::prepare(pool, ProbeCache::default(), local_config, None, redactor)?;

    let mut catalog = merge_catalogs(&local_broker.catalog, daemon_catalog)?;
    if !extra_descriptors.is_empty() {
        let extra = ModelCatalog::new(extra_descriptors.into_values())?;
        catalog = merge_catalogs(&catalog, &extra)?;
    }
    Ok((selection, catalog))
}

fn resolve_gateway_target(
    options: &ModelOptions,
    live_base: &BrokerConfig,
    local_base: &BrokerConfig,
    daemon_catalog: &ModelCatalog,
    daemon_servers: &HashSet<&str>,
    slug: &str,
) -> Result<GatewayTarget, Error> {
    check_endpoint_url(options, slug)?;
    match live_base.resolve_model(slug) {
        Ok((_, id)) => logical_id(slug, id.server()).map(GatewayTarget::Local),
        Err(err)
            if matches!(
                err.facts
                    .get(&ErrorFact::Reason)
                    .and_then(serde_json::Value::as_str),
                Some("provider_auth" | "provider_config")
            ) =>
        {
            if let Some((raw_server, name)) = direct_parts(slug) {
                let canonical = canonical_server(raw_server);
                let server = daemon_servers
                    .iter()
                    .copied()
                    .find(|existing| existing.eq_ignore_ascii_case(canonical))
                    .unwrap_or(canonical);
                if let Ok(id) = logical_id(slug, server) {
                    if daemon_catalog.get(&id).is_some() {
                        return Ok(GatewayTarget::Daemon {
                            id,
                            descriptor: None,
                        });
                    }
                    if daemon_servers.contains(server) {
                        let descriptor = local_descriptor(local_base, slug)
                            .filter(|info| info.id() == &id)
                            .unwrap_or_else(|| {
                                ModelDescriptor::new(
                                    id.clone(),
                                    format!("Gateway model `{server}/{name}`"),
                                    None,
                                    None,
                                )
                            });
                        return Ok(GatewayTarget::Daemon {
                            id,
                            descriptor: Some(Box::new(descriptor)),
                        });
                    }
                }
            }
            Err(err)
        }
        Err(err) => Err(err),
    }
}

pub(super) fn missing_gateway_servers(
    options: &ModelOptions,
    bindings: &ResolvedRoleBindings,
    daemon_catalog: &ModelCatalog,
) -> Vec<String> {
    let local = BrokerConfig::new(options.endpoints.clone());
    let daemon_servers: HashSet<&str> = daemon_catalog
        .models()
        .iter()
        .map(|m| m.id().server())
        .collect();
    let mut missing: Vec<String> = bindings
        .all_slugs()
        .chain(options.catalog_models.iter().map(String::as_str))
        .filter(|slug| local.resolve_model(slug).is_err())
        .filter_map(|slug| {
            direct_parts(slug).map(|(server, _)| canonical_server(server).to_owned())
        })
        .filter(|server| {
            !daemon_servers
                .iter()
                .any(|existing| existing.eq_ignore_ascii_case(server))
        })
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
    runtime: &SharedRuntime,
    current: Option<&Arc<DirectBroker>>,
) -> Result<Arc<DirectBroker>, Error> {
    let config = direct_config(options, raw_model, &options.role_models, Resolution::Live)?;
    DirectBroker::prepare(
        &runtime.pool,
        runtime.probes.clone(),
        config,
        current,
        redactor,
    )
}

#[cfg(test)]
pub(super) fn local_models(
    defaults: &ModelOptions,
    raw_model: Option<&str>,
    roles: &BTreeMap<String, RoleAssignment>,
) -> Result<(runvil_types::ModelSelection, runvil_types::ModelCatalog), Error> {
    let config = direct_config(defaults, raw_model, roles, Resolution::Local)?;
    config.local_models()
}

pub(super) fn parse_role_entries(
    raw_roles: &BTreeMap<String, RoleAssignment>,
) -> Result<Vec<(ModelRole, RoleAssignment)>, Error> {
    parse_precedence_roles(raw_roles)
}

#[derive(Clone, Copy)]
enum Resolution {
    #[cfg(test)]
    Local,
    Live,
}

fn keyless_local_config(options: &ModelOptions) -> Result<BrokerConfig, Error> {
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
    Ok(BrokerConfig::new(endpoints.collect::<Result<_, _>>()?))
}

fn is_ambiguous_route(err: &Error) -> bool {
    err.facts
        .get(&ErrorFact::Reason)
        .is_some_and(|reason| reason == "ambiguous_route")
}

fn direct_config(
    options: &ModelOptions,
    raw_model: Option<&str>,
    role_models: &BTreeMap<String, RoleAssignment>,
    resolution: Resolution,
) -> Result<BrokerConfig, Error> {
    let bindings = resolve_role_bindings(&RoleLayers {
        request_model: options.model.as_deref(),
        request_roles: Some(role_models),
        workspace_roles: Some(&options.workspace_roles),
        host_default_model: raw_model,
        stored_default_model: options.stored_default_model.as_deref(),
        daemon_selection: None,
    })?;
    let mut config = match resolution {
        #[cfg(test)]
        Resolution::Local => keyless_local_config(options)?,
        Resolution::Live => {
            let selectors = bindings
                .all_slugs()
                .chain(options.catalog_models.iter().map(String::as_str));
            fresh_config(options, selectors)?
        }
    };
    if let Some(slug) = &bindings.selected_model {
        check_endpoint_url(options, slug)?;
        config = config.with_model(slug);
    }
    for (role, binding) in bindings.role_models {
        config = match binding.assignment {
            RoleAssignment::Scalar(spec) => {
                check_endpoint_url(options, spec.model())?;
                config.with_role_options(role, spec.model(), spec.options().clone())
            }
            RoleAssignment::List(members) => {
                for (i, spec) in members.iter().enumerate() {
                    check_endpoint_url(options, spec.model())
                        .map_err(|e| role_spec::indexed(e, &role, i))?;
                }
                config.with_role_list(
                    role,
                    members.iter().map(|s| (s.model(), s.options().clone())),
                )
            }
        };
    }
    for raw_slug in &options.catalog_models {
        let slug = raw_slug.trim();
        if slug.is_empty() {
            continue;
        }
        check_endpoint_url(options, slug)?;
        config = config.with_catalog_model(slug);
    }
    Ok(config)
}

pub(super) fn direct_parts(slug: &str) -> Option<(&str, &str)> {
    BrokerConfig::selector_parts(slug)
}

pub(super) fn logical_id(slug: &str, server: &str) -> Result<ModelId, Error> {
    let (_, name) = direct_parts(slug)
        .ok_or_else(|| Error::setup("provider_config", "expected an endpoint/model slug"))?;
    ModelId::new(canonical_server(server), name)
        .map_err(|error| with_fact(error, ErrorFact::Reason, "provider_config"))
}

fn logical_descriptor(slug: &str, upstream: &ModelDescriptor) -> Result<ModelDescriptor, Error> {
    Ok(ModelDescriptor {
        id: logical_id(slug, upstream.id().server())?,
        ..upstream.clone()
    })
}

pub(super) fn local_descriptor(config: &BrokerConfig, slug: &str) -> Option<ModelDescriptor> {
    let (_, catalog) = config.clone().with_model(slug).local_models().ok()?;
    logical_descriptor(slug, catalog.models().first()?).ok()
}

pub(super) fn canonical_server(id: &str) -> &str {
    runvil_host::keys::catalog()
        .iter()
        .find(|entry| {
            entry.id.eq_ignore_ascii_case(id)
                || entry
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
#[path = "deployment_tests.rs"]
mod deployment_tests;

#[cfg(test)]
mod tests {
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
            role_models: BTreeMap::from([(
                "fast".into(),
                runvil_types::RoleAssignment::Scalar("openai/fast".into()),
            )]),
            ..Default::default()
        };
        let runtime = SharedRuntime::new();
        let mut redactor = Redactor::default();
        let fresh = resolve_broker(
            &options,
            Some("OPENAI/team/model"),
            None,
            &mut redactor,
            &runtime,
            None,
            None,
        )
        .unwrap();
        assert_eq!(redactor.redact_str("secret-echo"), "[REDACTED]");
        let deferred: Arc<dyn InferenceBroker> = prepare_broker(
            &options,
            Some("openai/team/model"),
            &mut redactor,
            &runtime,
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
        let runtime = SharedRuntime::new();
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
            stored_default_model: Some("unsloth/model".into()),
            brave_key: Some(String::new()),
            ..Default::default()
        };
        let mut redactor = Redactor::default();
        let error = resolve_broker(
            &options,
            None,
            None,
            &mut redactor,
            &runtime,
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
            &runtime,
            Some(default_broker.lock().await),
            None,
        )
        .unwrap();
        let roles = resolved.broker.model_selection().roles;
        assert_eq!(roles.len(), 1);
        assert_eq!(roles["default"].as_scalar().unwrap().id.server(), "unsloth");
        assert!(default_broker.try_lock().unwrap().is_some());

        // Optional non-default daemon roles with missing credentials or bad URLs are skipped.
        let daemon_selection = ModelSelection {
            selected_model: None,
            roles: BTreeMap::from([
                (
                    ModelRole::new("strong").unwrap(),
                    Selection::Scalar(ModelRoleMember {
                        id: ModelId::new("openai", "needs-key").unwrap(),
                        options: runvil_types::ModelBindingOptions::new(),
                    }),
                ),
                (
                    ModelRole::new("fast").unwrap(),
                    Selection::Scalar(ModelRoleMember {
                        id: ModelId::new("google", "bad-url").unwrap(),
                        options: runvil_types::ModelBindingOptions::new(),
                    }),
                ),
            ]),
        };
        let gw = resolve_gateway_broker(
            &options,
            &gateway_bindings(&options, None, &daemon_selection).unwrap(),
            None,
            &mut redactor,
            &runtime.pool,
            GatewayConfig::from_url("http://127.0.0.1:8190").unwrap(),
            &ModelCatalog::default(),
        )
        .unwrap();
        let gw_roles = gw.broker.model_selection().roles;
        assert_eq!(gw_roles.len(), 1);
        assert_eq!(
            gw_roles["default"].as_scalar().unwrap().id.server(),
            "unsloth"
        );
    }

    #[test]
    fn request_default_excludes_shadowed_models_from_both_catalogs() {
        let store = runvil_host::keys::KeyStore::in_memory();
        store
            .upsert_custom_endpoint(
                "local",
                "Test",
                "http://localhost:9988/v1",
                runvil_host::client::Dialect::OpenAi,
                None,
            )
            .unwrap();
        let mut options = ModelOptions {
            endpoints: store
                .resolver()
                .with_environment(|_| None)
                .resolve()
                .unwrap()
                .endpoints,
            role_models: BTreeMap::from([(
                " Default ".into(),
                RoleAssignment::Scalar("local/good".into()),
            )]),
            ..Default::default()
        };
        let runtime = SharedRuntime::new();
        let mut redactor = Redactor::default();
        for (model, catalog) in [
            ("missing/m", vec![]),
            ("local/other", vec![]),
            ("local/other", vec!["local/other".to_owned()]),
        ] {
            options.model = Some(model.into());
            options.catalog_models = catalog;
            let direct = prepare_broker(&options, None, &mut redactor, &runtime, None).unwrap();
            let bindings = gateway_bindings(&options, None, &ModelSelection::default()).unwrap();
            assert_eq!(bindings.all_slugs().collect::<Vec<_>>(), ["local/good"]);
            let daemon = ModelCatalog::default();
            assert!(missing_gateway_servers(&options, &bindings, &daemon).is_empty());
            let (selection, models) = resolve_gateway_snapshot(
                &options,
                &bindings,
                &daemon,
                &mut redactor,
                &runtime.pool,
            )
            .unwrap();
            assert_eq!(selection, direct.model_selection());
            assert_eq!(models, direct.catalog());
            assert_eq!(models.models().len(), 1 + options.catalog_models.len());
            assert_eq!(
                selection.roles["default"].as_scalar().unwrap().id.name(),
                "good"
            );
        }
        options.role_models.insert(
            " Default ".into(),
            RoleAssignment::Scalar("missing/m".into()),
        );
        assert!(prepare_broker(&options, None, &mut redactor, &runtime, None).is_err());
        let bindings = gateway_bindings(&options, None, &ModelSelection::default()).unwrap();
        assert_eq!(
            missing_gateway_servers(&options, &bindings, &ModelCatalog::default()),
            ["missing"]
        );
        assert!(
            resolve_gateway_snapshot(
                &options,
                &bindings,
                &ModelCatalog::default(),
                &mut redactor,
                &runtime.pool
            )
            .is_err()
        );
    }

    #[test]
    fn gateway_keeps_runpod_deployment_in_nested_selector() {
        let options = ModelOptions {
            endpoints: runvil_host::keys::KeyStore::in_memory()
                .resolver()
                .environment_only()
                .with_environment(|name| (name == "RUNPOD_API_KEY").then(|| "key".to_owned()))
                .resolve()
                .unwrap()
                .endpoints,
            model: Some("RUNPOD/a/team/m".into()),
            ..Default::default()
        };
        let bindings = gateway_bindings(&options, None, &ModelSelection::default()).unwrap();
        let (selection, catalog) = resolve_gateway_snapshot(
            &options,
            &bindings,
            &ModelCatalog::default(),
            &mut Redactor::default(),
            &BrokerPool::default(),
        )
        .unwrap();
        let id = ModelId::new("runpod", "a/team/m").unwrap();
        assert_eq!(selection.selected_model.as_ref(), Some(&id));
        assert!(catalog.get(&id).is_some());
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
        let runtime = SharedRuntime::new();
        let live = |options: &ModelOptions, slug: &str| {
            prepare_broker(
                options,
                Some(slug),
                &mut Redactor::default(),
                &runtime,
                None,
            )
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
            Some(&ModelId::new("runpod", "a/team/model").unwrap())
        );

        options.role_models.insert(
            "fast".into(),
            runvil_types::RoleAssignment::Scalar("runpod/b/team/model".into()),
        );
        assert!(local(&options, slug).is_err());
        assert!(live(&options, slug).is_err());
    }

    #[test]
    fn gateway_retry_keeps_order_options_and_empty_overrides_across_discovery() {
        let options = ModelOptions {
            endpoints: runvil_host::keys::KeyStore::in_memory()
                .resolver()
                .environment_only()
                .with_environment(|_| None)
                .resolve()
                .unwrap()
                .endpoints,
            role_models: BTreeMap::from([("optional".into(), RoleAssignment::List(vec![]))]),
            workspace_roles: BTreeMap::from([(
                "optional".into(),
                RoleAssignment::List(vec!["unused/m".into()]),
            )]),
            ..Default::default()
        };
        let member = |server: &str, options| ModelRoleMember {
            id: ModelId::new(server, "m").unwrap(),
            options,
        };
        let low = member(
            "unsloth",
            runvil_types::ModelBindingOptions::new().with_effort("low"),
        );
        let remote = member("remote", runvil_types::ModelBindingOptions::new());
        let high = member(
            "unsloth",
            runvil_types::ModelBindingOptions::new().with_effort("high"),
        );
        let role = ModelRole::new("clerks").unwrap();
        let mut daemon = ModelSelection::default();
        daemon.roles.insert(
            role.clone(),
            Selection::List(vec![low.clone(), remote.clone(), high]),
        );
        let bindings = gateway_bindings(&options, None, &daemon).unwrap();
        assert_eq!(
            bindings.all_slugs().collect::<Vec<_>>(),
            ["unsloth/m", "remote/m", "unsloth/m"]
        );
        assert_eq!(
            bindings.clone().into_role_map()["optional"],
            RoleAssignment::List(vec![])
        );
        let pool = BrokerPool::default();
        let route = |bindings: &ResolvedRoleBindings, catalog: &ModelCatalog| {
            resolve_gateway_broker(
                &options,
                bindings,
                None,
                &mut Redactor::default(),
                &pool,
                GatewayConfig::from_url("http://127.0.0.1:8190").unwrap(),
                catalog,
            )
        };
        let empty = ModelCatalog::default();
        let err = route(&bindings, &empty).err().unwrap();
        assert!(err.message.contains("clerks[2]"), "{err}");
        assert_eq!(
            missing_gateway_servers(&options, &bindings, &empty),
            ["remote"]
        );
        let extra = ModelCatalog::new([ModelDescriptor::new(
            remote.id.clone(),
            "Remote",
            None,
            None,
        )])
        .unwrap();
        let catalog = merge_catalogs(&empty, &extra).unwrap();
        let broker = route(&bindings, &catalog).unwrap().broker;
        assert_eq!(broker.catalog().models().len(), 2);
        let selection = broker.model_selection();
        assert_eq!(selection.roles[&role], daemon.roles[&role]);
        assert_eq!(selection.roles["optional"], Selection::List(vec![]));
        let wire = serde_json::to_value(&selection).unwrap();
        assert_eq!(
            wire["role_lists"]["clerks"][1]["id"],
            serde_json::to_value(&remote.id).unwrap()
        );
        assert_eq!(
            serde_json::from_value::<ModelSelection>(wire).unwrap(),
            selection
        );
        for n in [0, 1, 100] {
            daemon
                .roles
                .insert(role.clone(), Selection::List(vec![low.clone(); n]));
            let bindings = gateway_bindings(&options, None, &daemon).unwrap();
            let broker = route(&bindings, &catalog).unwrap().broker;
            assert_eq!(broker.model_selection().roles[&role], daemon.roles[&role]);
        }
    }

    #[test]
    fn gateway_fallback_canonicalizes_aliases_and_deduplicates_unlisted_daemon_models() {
        let daemon_catalog = ModelCatalog::new([ModelDescriptor::new(
            ModelId::new("gemini", "existing").unwrap(),
            "Existing",
            None,
            None,
        )])
        .unwrap();
        let options = ModelOptions {
            model: Some("GOOGLE/unlisted".into()),
            role_models: BTreeMap::from([(
                "fast".into(),
                runvil_types::RoleAssignment::Scalar("GEMINI/unlisted".into()),
            )]),
            catalog_models: vec!["gemini/unlisted".into()],
            ..Default::default()
        };
        let bindings = gateway_bindings(&options, None, &ModelSelection::default()).unwrap();
        assert!(missing_gateway_servers(&options, &bindings, &daemon_catalog).is_empty());
        let resolved = resolve_gateway_broker(
            &options,
            &bindings,
            None,
            &mut Redactor::default(),
            &BrokerPool::default(),
            GatewayConfig::from_url("http://127.0.0.1:8190").unwrap(),
            &daemon_catalog,
        )
        .unwrap();
        let expected_id = ModelId::new("gemini", "unlisted").unwrap();
        assert_eq!(
            resolved.broker.model_selection().selected_model.as_ref(),
            Some(&expected_id)
        );
        assert_eq!(
            resolved.broker.model_selection().roles["fast"]
                .as_scalar()
                .unwrap()
                .id,
            expected_id
        );
        assert!(resolved.broker.catalog().get(&expected_id).is_some());
        assert_eq!(resolved.broker.catalog().models().len(), 2);
    }
}
