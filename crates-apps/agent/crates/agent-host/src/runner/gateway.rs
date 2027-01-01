//! Live-reloading gateway model discovery, lossless inference, and
//! rate-limited web search backed by [`SharedRuntime`].

use std::collections::{BTreeMap, HashSet};
use std::num::NonZeroU64;
use std::sync::{Arc, PoisonError};
use std::time::Duration;

use runvil_context::{InferenceBroker as _, InferenceRequest, InferenceResponse};
use runvil_host::client::{
    Broker, BrokerConfig, BrokerPool, Endpoint, ModelsListResponse, SearchRequest, SearchResults,
    WebSearchClient, WebSearchResource,
};
use runvil_host::keys::{KeyStore, ModelSourceState, ProviderKind, ResolvedSecrets};
use runvil_types::{
    Error, ErrorCode, ErrorFact, ModelCatalog, ModelDescriptor, ModelId, ModelRole, ModelSelection,
    StreamEventSink, with_fact,
};

use super::broker::{
    MODEL_MAX_RESPONSE_BYTES, MODEL_RECEIVE_TIMEOUT, brave_base_url_error, canonical_server,
    non_empty_env, resolve_search_rps,
};
use super::precedence::{RoleLayers, resolve_role_bindings};
use super::{CredentialPolicy, SharedRuntime};
use crate::redact::Redactor;

const DISCOVER_TIMEOUT: Duration = Duration::from_secs(12);
const MAX_MODELS_BYTES: NonZeroU64 = {
    let Some(bytes) = NonZeroU64::new(8 * 1024 * 1024) else {
        panic!("8 MiB models response cap is non-zero");
    };
    bytes
};

struct ModelsSnapshot {
    targets: Vec<Endpoint>,
    selection: ModelSelection,
    local_descriptors: Vec<ModelDescriptor>,
    responses_only: bool,
}

impl SharedRuntime {
    /// Lists models and selection metadata for `GET /v1/models`.
    ///
    /// Reads current credentials, custom endpoints, and role bindings on each
    /// call so edits saved via `runvil auth` or `runvil login` apply without
    /// restarting `runvil serve`. When `discover` is `true`, queries each
    /// configured provider's `/models` endpoint in parallel through the shared
    /// [`BrokerPool`]. When `discover` is `false`, returns local descriptors
    /// for configured selections without making outbound requests.
    ///
    /// # Errors
    /// Returns [`Error`] for an invalid or unknown `provider` filter,
    /// unreadable credential storage, invalid provider URLs, or (when an
    /// explicit `provider` filter is supplied) upstream discovery failures.
    pub async fn gateway_models(
        &self,
        provider: Option<&str>,
        discover: bool,
    ) -> Result<ModelsListResponse, Error> {
        let provider_filter = match provider {
            Some(raw) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
                    return Err(Error::invalid_request(
                        "provider filter must be non-blank without control characters",
                    ));
                }
                Some(trimmed.to_owned())
            }
            None => None,
        };

        let policy = self.credentials.clone();
        let filter_for_lookup = provider_filter.clone();
        let snapshot = tokio::task::spawn_blocking(move || {
            resolve_models_snapshot(policy.as_ref(), filter_for_lookup.as_deref())
        })
        .await
        .map_err(|_| Error::specific(ErrorCode::Internal, "credential lookup task failed"))??;

        let mut descriptors = Vec::new();
        let mut seen = HashSet::new();

        if discover && !snapshot.targets.is_empty() {
            let explicit_filter = provider_filter.is_some();
            let mut tasks = tokio::task::JoinSet::new();
            for endpoint in snapshot.targets {
                let provider_id = endpoint.id().to_owned();
                let client = match self.pool.client(endpoint) {
                    Ok(client) => client.with_request_limits(DISCOVER_TIMEOUT, MAX_MODELS_BYTES),
                    Err(err) => {
                        if explicit_filter {
                            return Err(err);
                        }
                        continue;
                    }
                };
                tasks.spawn(async move { (provider_id, client.fetch_route_models().await) });
            }

            let mut per_provider: Vec<(String, Vec<ModelDescriptor>)> = Vec::new();
            while let Some(joined) = tasks.join_next().await {
                let (provider_id, outcome) = joined.map_err(|_| {
                    Error::specific(ErrorCode::Internal, "model discovery task failed")
                })?;
                match outcome {
                    Ok(models) => per_provider.push((provider_id, models)),
                    Err(err) if explicit_filter => return Err(err),
                    Err(_) => {}
                }
            }
            per_provider.sort_by(|a, b| a.0.cmp(&b.0));

            for (_, models) in per_provider {
                for descriptor in models {
                    if snapshot.responses_only && descriptor.id().server() != "openai-responses" {
                        continue;
                    }
                    if seen.insert(descriptor.id().clone()) {
                        descriptors.push(descriptor);
                    }
                }
            }
        }

        for descriptor in snapshot.local_descriptors {
            if seen.insert(descriptor.id().clone()) {
                descriptors.push(descriptor);
            }
        }

        let catalog = ModelCatalog::new(descriptors)?;
        Ok(ModelsListResponse::from_catalog(&catalog).with_selection(snapshot.selection))
    }

    /// Runs one lossless inference turn for `POST /runvil/v1/infer` through
    /// this runtime's shared [`BrokerPool`].
    ///
    /// Resolves current credentials and endpoints on demand so credential or
    /// custom-endpoint updates take effect without restarting `runvil serve`,
    /// while sharing HTTP connections and per-credential rate-limit pacing
    /// with concurrent `/mcp` jobs and gateway requests.
    ///
    /// # Errors
    /// Returns [`Error`] for missing or invalid credentials, unknown endpoints,
    /// request validation errors, or upstream transport/provider failures.
    pub async fn gateway_infer(
        &self,
        request: InferenceRequest,
        on_event: Option<StreamEventSink>,
    ) -> Result<InferenceResponse, Error> {
        let slug = format!("{}/{}", request.model().server(), request.model().name());
        let policy = self.credentials.clone();
        let pool = self.pool.clone();
        let (broker, resolved_id, redactor) = tokio::task::spawn_blocking(move || {
            prepare_gateway_broker(policy.as_ref(), &pool, &slug)
        })
        .await
        .map_err(|_| Error::specific(ErrorCode::Internal, "credential lookup task failed"))??;

        let request = if *request.model() == resolved_id {
            request
        } else {
            request.with_model(resolved_id)?
        };

        broker.infer(request, on_event).await.map_err(|mut err| {
            err.message = redactor.redact_str(&err.message).into_owned();
            err
        })
    }

    /// Executes a rate-limited Brave web search for `POST /runvil/v1/search`.
    ///
    /// Resolves current Brave Search credentials and base URL on demand and
    /// enforces shared per-key RPS pacing through a single [`WebSearchClient`]
    /// owned by this runtime.
    ///
    /// # Errors
    /// Returns [`Error`] for invalid search arguments, missing or invalid
    /// Brave credentials/URL, transport/timeout errors, or upstream failures.
    pub async fn gateway_search(&self, request: &SearchRequest) -> Result<SearchResults, Error> {
        request.validate()?;

        let policy = self.credentials.clone();
        let app_search_rps = self
            .application
            .as_ref()
            .and_then(|app| app.model.search_rps);
        let (resource, redactor) = tokio::task::spawn_blocking(move || {
            resolve_gateway_search(policy.as_ref(), app_search_rps)
        })
        .await
        .map_err(|_| Error::specific(ErrorCode::Internal, "credential lookup task failed"))??;

        let client = self.web_search_client()?;
        client.search(&resource, request).await.map_err(|mut err| {
            err.message = redactor.redact_str(&err.message).into_owned();
            err
        })
    }

    fn web_search_client(&self) -> Result<WebSearchClient, Error> {
        let mut slot = self
            .search_client
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(client) = slot.as_ref() {
            return Ok(client.clone());
        }
        let client = WebSearchClient::try_new()?;
        *slot = Some(client.clone());
        Ok(client)
    }
}

fn open_store(policy: Option<&CredentialPolicy>) -> (KeyStore, bool) {
    match policy {
        Some(p) if p.no_keyring => (KeyStore::in_memory(), true),
        Some(p) => {
            let store = match &p.vault {
                Some(dir) => KeyStore::open_vault_only(dir.clone()),
                None => KeyStore::open_default(),
            };
            (store, false)
        }
        None => (KeyStore::open_default(), false),
    }
}

fn resolve_secrets(
    policy: Option<&CredentialPolicy>,
) -> Result<(KeyStore, bool, ResolvedSecrets), Error> {
    let (store, no_keyring) = open_store(policy);
    let lookup = if no_keyring {
        store.resolver().environment_only()
    } else {
        store.resolver()
    };
    let resolved = lookup
        .resolve()
        .map_err(|err| with_fact(err, ErrorFact::Reason, "credential_store"))?;
    Ok((store, no_keyring, resolved))
}

fn resolve_models_snapshot(
    policy: Option<&CredentialPolicy>,
    provider_filter: Option<&str>,
) -> Result<ModelsSnapshot, Error> {
    let (store, no_keyring, resolved) = resolve_secrets(policy)?;

    let (targets, filter_owner, responses_only) = if let Some(raw) = provider_filter {
        let responses_only = raw.eq_ignore_ascii_case("openai-responses");
        let lookup = if responses_only { "openai" } else { raw };
        let prov = store.provider(lookup)?;
        if prov.entry().kind != ProviderKind::Model {
            return Ok(ModelsSnapshot {
                targets: Vec::new(),
                selection: ModelSelection::default(),
                local_descriptors: Vec::new(),
                responses_only: false,
            });
        }
        let canonical_id = prov.entry().id.clone();
        let mut targets = Vec::new();
        for source in resolved.model_sources() {
            if source.entry.id == canonical_id {
                match &source.state {
                    ModelSourceState::Ready(endpoint) => targets.push(endpoint.clone()),
                    ModelSourceState::Unconfigured => {}
                    ModelSourceState::Invalid(err) => return Err(err.clone()),
                }
                break;
            }
        }
        (targets, Some(canonical_id), responses_only)
    } else {
        let targets = resolved
            .model_sources()
            .iter()
            .filter_map(|source| match &source.state {
                ModelSourceState::Ready(endpoint) => Some(endpoint.clone()),
                ModelSourceState::Unconfigured | ModelSourceState::Invalid(_) => None,
            })
            .collect();
        (targets, None, false)
    };

    let (selection, local_descriptors) = build_selection_and_locals(
        &resolved,
        no_keyring,
        filter_owner.as_deref(),
        responses_only,
    );

    Ok(ModelsSnapshot {
        targets,
        selection,
        local_descriptors,
        responses_only,
    })
}

fn build_selection_and_locals(
    resolved: &ResolvedSecrets,
    no_keyring: bool,
    filter_owner: Option<&str>,
    responses_only: bool,
) -> (ModelSelection, Vec<ModelDescriptor>) {
    let base_config = BrokerConfig::new(resolved.endpoints.clone());
    let env_model = non_empty_env("RUNVIL_MODEL");
    let stored_roles: BTreeMap<String, String> = if no_keyring {
        BTreeMap::new()
    } else {
        resolved
            .role_models
            .iter()
            .filter(|(raw_role, slug)| {
                !slug.trim().is_empty()
                    && ModelRole::ALL
                        .into_iter()
                        .any(|r| r.as_str().eq_ignore_ascii_case(raw_role.trim()))
            })
            .map(|(role, slug)| (role.clone(), slug.trim().to_owned()))
            .collect()
    };
    let bindings = resolve_role_bindings(&RoleLayers {
        host_default_model: env_model.as_deref(),
        stored_roles: Some(&stored_roles),
        ..RoleLayers::default()
    })
    .unwrap_or_default();

    let mut selection = ModelSelection::default();
    let mut local_descriptors = Vec::new();
    let mut seen = HashSet::new();

    let mut register_slug = |slug: &str| -> Option<ModelId> {
        let local_id = base_config
            .resolve_model(slug)
            .ok()
            .map(|(_, id)| id)
            .or_else(|| {
                BrokerConfig::selector_parts(slug)
                    .and_then(|(server, name)| ModelId::new(server, name).ok())
            })?;

        if let Ok((_, catalog)) = base_config.clone().with_model(slug).local_models() {
            for descriptor in catalog.models() {
                if matches_filter(descriptor.id().server(), filter_owner, responses_only)
                    && seen.insert(descriptor.id().clone())
                {
                    local_descriptors.push(descriptor.clone());
                }
            }
        }
        Some(local_id)
    };

    if let Some(binding) = &bindings.selected_model
        && let Some(id) = register_slug(&binding.slug)
    {
        selection.selected_model = Some(id);
    }

    for (&role, binding) in &bindings.role_models {
        if let Some(id) = register_slug(&binding.slug) {
            if role == ModelRole::Default && selection.selected_model.is_none() {
                selection.selected_model = Some(id.clone());
            }
            selection.role_models.insert(role, id);
        }
    }

    (selection, local_descriptors)
}

fn matches_filter(server: &str, filter_owner: Option<&str>, responses_only: bool) -> bool {
    let Some(owner) = filter_owner else {
        return true;
    };
    if responses_only {
        return server == "openai-responses";
    }
    if owner == "openai" {
        return server == "openai" || server == "openai-responses";
    }
    server == owner
}

fn prepare_gateway_broker(
    policy: Option<&CredentialPolicy>,
    pool: &BrokerPool,
    slug: &str,
) -> Result<(Arc<Broker>, ModelId, Redactor), Error> {
    let (_, _, resolved) = resolve_secrets(policy)?;

    if let Some((server, _)) = BrokerConfig::selector_parts(slug)
        && resolved
            .invalid_endpoint_urls
            .iter()
            .any(|bad| canonical_server(bad).eq_ignore_ascii_case(canonical_server(server)))
    {
        return Err(Error::setup(
            "provider_config",
            format!("invalid base URL for endpoint `{server}`"),
        ));
    }

    let mut redactor = Redactor::from_env(None);
    for key in resolved.endpoints.iter().filter_map(Endpoint::key) {
        redactor.add_secret(key.expose_secret());
    }

    let config = BrokerConfig::new(resolved.endpoints)
        .with_request_limits(MODEL_RECEIVE_TIMEOUT, MODEL_MAX_RESPONSE_BYTES)
        .with_model(slug);
    let broker = pool.prepare(config, None)?;
    for (_, _, endpoint) in broker.routes() {
        if let Some(key) = endpoint.key() {
            redactor.add_secret(key.expose_secret());
        }
    }

    let resolved_id = broker
        .routes()
        .next()
        .map(|(_, id, _)| id.clone())
        .ok_or_else(|| {
            Error::specific(ErrorCode::Internal, "prepared gateway broker had no route")
        })?;

    Ok((broker, resolved_id, redactor))
}

fn resolve_gateway_search(
    policy: Option<&CredentialPolicy>,
    app_search_rps: Option<f64>,
) -> Result<(WebSearchResource, Redactor), Error> {
    let (_, _, resolved) = resolve_secrets(policy)?;

    if let Some(error) = resolved.endpoint_error("brave")
        && resolved.brave_key_configured()
    {
        return Err(brave_base_url_error(error.clone()));
    }

    let Some(brave) = resolved.brave() else {
        return Err(missing_brave_key_error());
    };
    let Some(key) = brave.key.clone() else {
        return Err(missing_brave_key_error());
    };

    let mut redactor = Redactor::from_env(None);
    redactor.add_secret(key.expose_secret());

    let mut resource = WebSearchResource::brave(key)
        .with_base_url(brave.base_url.url())
        .map_err(brave_base_url_error)?;

    if let Some(rps) = resolve_search_rps(app_search_rps)? {
        resource = resource
            .with_max_rps(rps)
            .map_err(|err| with_fact(err, ErrorFact::Reason, "cli_search_rps"))?;
    }

    Ok((resource, redactor))
}

fn missing_brave_key_error() -> Error {
    with_fact(
        Error::new(
            ErrorCode::Unavailable,
            "web_search: Brave Search API key is not configured",
            "Web search is not configured on this daemon.",
        ),
        ErrorFact::Reason,
        "brave_auth",
    )
}
