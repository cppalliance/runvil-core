//! Configured direct inference. Resolve every route before acquiring transport.

use std::collections::BTreeMap;
use std::fmt;
use std::num::{NonZeroU32, NonZeroU64};
use std::sync::Arc;
use std::time::Duration;

use runvil_types::{
    BoxFuture, Error, ErrorCode, ErrorFact, InferenceBroker, InferenceRequest, InferenceResponse,
    ModelCatalog, ModelDescriptor, ModelId, ModelRole, ModelSelection, StreamEventSink, with_fact,
};

use crate::direct::{ModelLimits, local_info, verified_info};
use crate::{BaseUrl, BrokerPool, DirectClient, Endpoint};

/// Direct endpoints and the models a Host wants to serve. A selector is
/// `endpoint/upstream-model`. Only the first slash separates the endpoint.
/// Each setter replaces the previous value for that choice.
#[derive(Clone)]
pub struct BrokerConfig {
    endpoints: Vec<Endpoint>,
    model: Option<String>,
    roles: BTreeMap<ModelRole, String>,
    limits: Option<(Duration, NonZeroU64)>,
    profiles: BTreeMap<ModelId, ModelDescriptor>,
    model_limits: BTreeMap<ModelId, ModelLimits>,
}

impl fmt::Debug for BrokerConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BrokerConfig")
            .field("endpoints", &self.endpoints.len())
            .field("has_selection", &self.model.is_some())
            .field("roles", &self.roles.keys())
            .field("limits", &self.limits)
            .field("profiles", &self.profiles.len())
            .field("model_limits", &self.model_limits.len())
            .finish()
    }
}

impl BrokerConfig {
    /// Start from resolved endpoints. Select at least one model or role
    /// before calling [`Broker::new`]. Unused endpoints are ignored.
    #[must_use]
    pub fn new(endpoints: Vec<Endpoint>) -> Self {
        Self {
            endpoints,
            model: None,
            roles: BTreeMap::new(),
            limits: None,
            profiles: BTreeMap::new(),
            model_limits: BTreeMap::new(),
        }
    }

    /// Set the model used when the default role has no explicit binding.
    #[must_use]
    pub fn with_model(mut self, selector: impl Into<String>) -> Self {
        self.model = Some(selector.into());
        self
    }

    /// Bind one role. Leave the remaining bindings to the Harness.
    #[must_use]
    pub fn with_role(mut self, role: ModelRole, selector: impl Into<String>) -> Self {
        self.roles.insert(role, selector.into());
        self
    }

    /// Install a verified deployment snapshot for its exact [`ModelId`].
    /// A [`DirectClient::fetch_models`] entry already includes pinned facts
    /// for fields omitted by discovery. A custom snapshot describes the entire
    /// deployment, including its verified switches and active levels.
    /// For a local boolean chat template, follow [`DirectClient::with_model_info`].
    /// [`Broker::new`] checks the template against the selected route.
    /// Select the route separately with [`Self::with_model`] or [`Self::with_role`].
    /// Unselected profiles are ignored. Local limits apply last.
    #[must_use]
    pub fn with_model_info(mut self, info: ModelDescriptor) -> Self {
        self.profiles.insert(info.id().clone(), info);
        self
    }

    /// Supply a verified deployment window or lower a known one.
    /// Use [`Self::resolve_model`] for the exact endpoint and upstream ID.
    #[must_use]
    pub fn with_context_window(mut self, id: ModelId, window: NonZeroU32) -> Self {
        self.model_limits.entry(id).or_default().context = Some(window);
        self
    }

    /// Supply a local generation limit or lower a known one.
    #[must_use]
    pub fn with_max_output(mut self, id: ModelId, limit: NonZeroU32) -> Self {
        self.model_limits.entry(id).or_default().output = Some(limit);
        self
    }

    /// Change the timeout per receive and the cap per response for every
    /// route. The defaults are 120 seconds and 16 MiB.
    #[must_use]
    pub fn with_request_limits(mut self, receive_timeout: Duration, max_bytes: NonZeroU64) -> Self {
        self.limits = Some((receive_timeout, max_bytes));
        self
    }

    /// Resolve one selector without opening a connection. Use this to check a
    /// deployment before continuing a recorded run. The returned [`ModelId`]
    /// names the endpoint and the exact upstream model. On the stock RunPod
    /// root `runpod/a/team/m` selects deployment `a` and model `team/m`.
    /// With a configured root the entire `a/team/m` is the upstream name.
    ///
    /// # Errors
    /// Rejects unknown, ambiguous or malformed routes and missing remote keys.
    pub fn resolve_model(&self, selector: &str) -> Result<(Endpoint, ModelId), Error> {
        let (id, model) = Self::selector_parts(selector)
            .ok_or_else(|| Error::setup("provider_config", "expected an endpoint/model slug"))?;
        let mut matches = self
            .endpoints
            .iter()
            .filter(|ep| canonical(ep.id()).eq_ignore_ascii_case(id));
        let Some(endpoint) = matches.next() else {
            return Err(Error::setup(
                "provider_config",
                format!("unknown direct endpoint `{id}`"),
            ));
        };
        if matches.next().is_some() {
            return Err(conflict(
                "multiple endpoints share a provider name or alias",
            ));
        }
        if endpoint.key().is_none() && !endpoint.base_url().is_loopback() {
            let key_env = endpoint.provider().key_env.as_str();
            let err = Error::setup("provider_auth", format!(
                "direct model `{selector}` requires `{key_env}` in the environment or credential store"
            )).with_prose("The model backend credentials are not configured.");
            return Err(with_fact(
                with_fact(err, ErrorFact::Name, key_env),
                ErrorFact::Path,
                selector,
            ));
        }
        let mut route = endpoint.clone();
        let mut upstream = model;
        if endpoint.provider().name == "runpod"
            && endpoint.base_url().url() == "https://api.runpod.ai/v2"
        {
            let (deployment, name) = model.split_once('/').unwrap_or_default();
            let deployment = deployment.trim();
            upstream = name.trim();
            if deployment.is_empty()
                || upstream.is_empty()
                || !deployment
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
            {
                return Err(Error::setup(
                    "provider_config",
                    "configure a RunPod base URL or use runpod/<ENDPOINT_ID>/<MODEL>",
                )
                .with_prose("The model backend endpoint URL is incomplete."));
            }
            let url = BaseUrl::new(&format!("https://api.runpod.ai/v2/{deployment}/openai/v1"))?;
            route = Endpoint::new(
                endpoint.id(),
                Arc::clone(endpoint.provider()),
                url,
                endpoint.key().cloned(),
            )?;
        }
        let id = ModelId::new(route.id(), upstream)
            .map_err(|error| with_fact(error, ErrorFact::Reason, "provider_config"))?;
        Ok((route, id))
    }

    /// Split a direct selector and normalize known endpoint aliases. This
    /// works without credentials, including while validating archived routes.
    #[must_use]
    pub fn selector_parts(selector: &str) -> Option<(&str, &str)> {
        let (id, name) = selector.trim().split_once('/')?;
        let id = canonical(id.trim());
        let name = name.trim();
        (!id.is_empty() && !name.is_empty()).then_some((id, name))
    }
}

fn canonical(id: &str) -> &str {
    if id.eq_ignore_ascii_case("google") {
        "gemini"
    } else if id.eq_ignore_ascii_case("unsloth-studio")
        || id.eq_ignore_ascii_case("unsloth-desktop")
    {
        "unsloth"
    } else {
        id
    }
}

fn conflict(detail: &'static str) -> Error {
    Error::setup("replay_route", detail)
}

/// One immutable selection of direct models. Share it via `Arc` across
/// ordinary and journaled runs. [`InferenceBroker::models`] returns the
/// configured catalog in model ID order, without contacting any provider.
/// For live discovery use [`DirectClient::fetch_models`] instead.
///
/// Each request selects an exact model, including its endpoint. On
/// HTTP 401 or 403 the error facts name `provider_rejected_key` as the
/// reason, the key variable as `Name` and the original selector as `Path`.
/// Correct the credential before starting another run. A failure during
/// chat does not imply that replaying earlier tool calls is safe.
pub struct Broker {
    pool: BrokerPool,
    selection: ModelSelection,
    routes: BTreeMap<ModelId, Route>,
    catalog: ModelCatalog,
    limits: Option<(Duration, NonZeroU64)>,
}

struct Route {
    selector: String,
    client: DirectClient,
}

impl fmt::Debug for Broker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Broker")
            .field("models", &self.routes.len())
            .finish_non_exhaustive()
    }
}

impl Broker {
    /// Validate all requested models and roles, then acquire shared HTTP and
    /// pacing resources. The default role takes precedence over the selected
    /// model, followed by the first catalog entry.
    ///
    /// # Errors
    /// Returns a setup error on an empty selection, invalid endpoint, missing
    /// remote key, incompatible template settings or two deployments that
    /// would have the same model ID.
    pub fn new(config: BrokerConfig) -> Result<Self, Error> {
        Resolved::new(config)?.connect(&BrokerPool::default())
    }

    /// Prepare a replacement for subsequent runs in the same pool. Existing
    /// runs retain their endpoints, limits and credentials through retries.
    ///
    /// # Errors
    /// Validation errors are the same as [`Self::new`]. The current broker
    /// stays unchanged; report a failed refresh to the requesting run.
    pub fn reconfigured(&self, config: BrokerConfig) -> Result<Self, Error> {
        Resolved::new(config)?.connect(&self.pool)
    }

    /// Inspect validated destinations in catalog order. Each item gives the
    /// original selector, resolved model ID and effective endpoint. When
    /// aliases select the same route, this method and credential errors use
    /// the selected model's spelling, then the first role in `ModelRole`
    /// order. Persist only nonsecret route identities, never credentials
    /// or private paths.
    pub fn routes(&self) -> impl Iterator<Item = (&str, &ModelId, &Endpoint)> {
        self.routes
            .iter()
            .map(|(id, route)| (route.selector.as_str(), id, route.client.endpoint()))
    }
}

// Resolve all identities before touching shared state. In particular, an
// unchanged default needs neither a new catalog nor another pool lookup.
struct Resolved {
    targets: BTreeMap<ModelId, Target>,
    selection: ModelSelection,
    limits: Option<(Duration, NonZeroU64)>,
}

struct Target {
    selector: String,
    endpoint: Endpoint,
    info: ModelDescriptor,
}

impl Resolved {
    fn new(mut config: BrokerConfig) -> Result<Self, Error> {
        let model = config.model.take();
        let roles = std::mem::take(&mut config.roles);
        let mut targets = BTreeMap::<ModelId, Target>::new();
        let mut register = |selector: String| {
            let (endpoint, id) = config.resolve_model(&selector)?;
            if let Some(previous) = targets.get(&id) {
                if previous.endpoint != endpoint {
                    return Err(conflict(
                        "multiple deployments share the same model identity",
                    ));
                }
            } else {
                let mut info = match config.profiles.remove(&id) {
                    Some(profile) => verified_info(&endpoint, &id, profile)?,
                    None => local_info(&endpoint, id.clone()),
                };
                config
                    .model_limits
                    .remove(&id)
                    .unwrap_or_default()
                    .apply(&mut info);
                targets.insert(
                    id.clone(),
                    Target {
                        selector,
                        endpoint,
                        info,
                    },
                );
            }
            Ok(id)
        };
        let selected_model = model.map(&mut register).transpose()?;
        let role_models = roles
            .into_iter()
            .map(|(role, selector)| Ok((role, register(selector)?)))
            .collect::<Result<_, Error>>()?;
        if targets.is_empty() {
            return Err(Error::setup(
                "provider_config",
                "select a model or bind a role",
            ));
        }

        Ok(Self {
            targets,
            selection: ModelSelection {
                selected_model,
                role_models,
            },
            limits: config.limits,
        })
    }

    fn matches(&self, active: &Broker) -> bool {
        self.limits == active.limits
            && self.selection.selected_model == active.selection.selected_model
            && self.selection.role_models == active.selection.role_models
            && self.targets.len() == active.routes.len()
            && self.targets.iter().all(|(id, target)| {
                active.routes.get(id).is_some_and(|route| {
                    route.selector == target.selector
                        && route.client.endpoint() == &target.endpoint
                        && route.client.model_info() == &target.info
                })
            })
    }

    fn connect(self, pool: &BrokerPool) -> Result<Broker, Error> {
        let mut routes = BTreeMap::new();
        let mut infos = Vec::with_capacity(self.targets.len());
        for (id, target) in self.targets {
            let mut client = pool.client_for(target.endpoint, target.info)?;
            if let Some((timeout, cap)) = self.limits {
                client = client.with_request_limits(timeout, cap);
            }
            infos.push(client.model_info().clone());
            routes.insert(
                id,
                Route {
                    selector: target.selector,
                    client,
                },
            );
        }
        Ok(Broker {
            pool: pool.clone(),
            selection: self.selection,
            catalog: ModelCatalog::new(infos)?,
            routes,
            limits: self.limits,
        })
    }
}

impl BrokerPool {
    /// Prepare a shared snapshot. Pass `None` for a request-local override,
    /// or the current default to reuse its `Arc` when its effective settings
    /// and credentials match. Serialize the default from reading credentials
    /// through publishing the returned value. Release that gate before chat.
    ///
    /// # Errors
    /// As for [`Broker::new`]. Reject the requesting run on failure; a
    /// previously issued snapshot is for runs already in progress.
    pub fn prepare(
        &self,
        config: BrokerConfig,
        current: Option<&Arc<Broker>>,
    ) -> Result<Arc<Broker>, Error> {
        let next = Resolved::new(config)?;
        if let Some(active) = current
            && self.shares_transport(&active.pool)
            && next.matches(active)
        {
            return Ok(Arc::clone(active));
        }
        next.connect(self).map(Arc::new)
    }
}

impl InferenceBroker for Broker {
    fn model_selection(&self) -> ModelSelection {
        self.selection.clone()
    }

    fn models(&self) -> BoxFuture<'static, Result<ModelCatalog, Error>> {
        let catalog = self.catalog.clone();
        Box::pin(async move { Ok(catalog) })
    }

    fn supports_streaming(&self) -> bool {
        true
    }

    fn infer(
        &self,
        request: InferenceRequest,
        on_event: Option<StreamEventSink>,
    ) -> BoxFuture<'static, Result<InferenceResponse, Error>> {
        let Some(route) = self.routes.get(request.model()) else {
            return Box::pin(async move {
                Err(Error::specific(
                    ErrorCode::Unavailable,
                    format!(
                        "no direct provider client configured for `{}/{}`",
                        request.model().server(),
                        request.model().name()
                    ),
                ))
            });
        };
        let reply = route.client.infer(request, on_event);
        let selector = route.selector.clone();
        Box::pin(async move {
            reply.await.map_err(|error| {
                if error
                    .facts
                    .get(&ErrorFact::Reason)
                    .is_some_and(|reason| reason == "provider_rejected_key")
                {
                    with_fact(error, ErrorFact::Path, selector)
                } else {
                    error
                }
            })
        })
    }
}

#[cfg(test)]
#[path = "broker-tests.rs"]
mod tests;
