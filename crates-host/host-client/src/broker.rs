//! Configured direct inference. Resolve every route before acquiring transport.

use std::collections::BTreeMap;
use std::fmt;
use std::num::{NonZeroU32, NonZeroU64};
use std::sync::Arc;
use std::time::Duration;

use runvil_context::{InferenceBroker, InferenceRequest, InferenceResponse};
use runvil_types::{
    BoxFuture, Error, ErrorCode, ErrorFact, ModelBindingOptions, ModelCatalog, ModelDescriptor,
    ModelId, ModelRole, ModelRoleMember, ModelSelection, RoleAssignment, StreamEventSink,
    with_fact,
};

use crate::direct::{ModelConfig, ModelLimits};
use crate::transport::{DEFAULT_MAX_RESPONSE_BYTES, DEFAULT_RECEIVE_TIMEOUT};
use crate::{BaseUrl, BrokerPool, Dialect, Endpoint, Model, provider_by_name};

/// A model selection passed to [`BrokerConfig::with_model`] or
/// [`BrokerConfig::with_role`]: either an `<endpoint>/<model>` selector string
/// or a configured [`Model`] handle.
#[derive(Debug, Clone)]
pub enum ModelChoice {
    /// A user-supplied `<endpoint>/<model>` selector string.
    Selector(String),
    /// A preconfigured [`Model`] handle.
    Model(Model),
}

impl From<String> for ModelChoice {
    fn from(selector: String) -> Self {
        Self::Selector(selector)
    }
}

impl From<&str> for ModelChoice {
    fn from(selector: &str) -> Self {
        Self::Selector(selector.to_owned())
    }
}

impl From<&String> for ModelChoice {
    fn from(selector: &String) -> Self {
        Self::Selector(selector.clone())
    }
}

impl From<Model> for ModelChoice {
    fn from(model: Model) -> Self {
        Self::Model(model)
    }
}

/// Direct endpoints and the models a Host wants to serve. A selector is
/// `endpoint/upstream-model`. Only the first slash separates the endpoint.
/// Each setter replaces the previous value for that choice.
///
/// Keep a [`BrokerPool`] across runs. Here `original` and `rotated` are
/// endpoints for the same Gemini service with different keys:
///
/// ```text
/// let pool = BrokerPool::default();
/// let flash = pool.client(original.clone())?.model("gemini-3.8-flash")?;
/// let config = BrokerConfig::new(vec![original])
///     .with_context_window(flash.model_id().clone(), window)
///     .with_model(flash)
///     .with_role(ModelRole::new("fast")?, "gemini/gemini-3.5-flash-lite")
///     .with_request_limits(receive_timeout, max_bytes);
/// let current = pool.prepare(config.clone(), None)?;
/// let next = pool.prepare(config.with_endpoints(vec![rotated]), Some(&current))?;
/// ```
///
/// In `next`, Flash Lite uses the new key. Flash keeps its original endpoint and
/// key until you supply a new [`Model`]. Calls in flight use `current`'s
/// settings. Two choices with the same [`ModelId`] must agree on the
/// endpoint, deployment settings and HTTP limits.
///
/// - [`Self::with_request_limits`] sets HTTP defaults for string selectors:
///   120 seconds per receive and 16 MiB per response unless changed.
///   A handle keeps its own [`Model::with_request_limits`] settings.
/// - [`Self::with_context_window`] and [`Self::with_max_output`] apply to
///   both forms by exact model ID. Each replaces the corresponding local
///   token cap, keeping the other cap and respecting the deployment ceiling.
#[derive(Clone, Default)]
pub struct BrokerConfig {
    endpoints: Vec<Endpoint>,
    catalog: Vec<ModelChoice>,
    model: Option<ModelChoice>,
    roles: BTreeMap<ModelRole, RoleAssignment<(ModelChoice, ModelBindingOptions)>>,
    limits: Option<(Duration, NonZeroU64)>,
    profiles: BTreeMap<ModelId, ModelDescriptor>,
    model_limits: BTreeMap<ModelId, ModelLimits>,
}

impl fmt::Debug for BrokerConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BrokerConfig")
            .field("endpoints", &self.endpoints.len())
            .field("catalog", &self.catalog.len())
            .field("has_selection", &self.model.is_some())
            .field("roles", &self.roles.keys())
            .field("limits", &self.limits)
            .field("profiles", &self.profiles.len())
            .field("model_limits", &self.model_limits.len())
            .finish()
    }
}

impl BrokerConfig {
    /// Starts from resolved endpoints. Unused endpoints are ignored.
    ///
    /// A configuration may register catalog deployments with
    /// [`Self::with_catalog_model`] or [`Self::with_catalog_models`], bind
    /// roles with [`Self::with_model`] and [`Self::with_role`], or leave both
    /// empty for model-free runs.
    #[must_use]
    pub fn new(endpoints: Vec<Endpoint>) -> Self {
        Self::default().with_endpoints(endpoints)
    }

    /// Supplies or replaces the endpoint list used to resolve string selectors.
    #[must_use]
    pub fn with_endpoints(mut self, endpoints: Vec<Endpoint>) -> Self {
        self.endpoints = endpoints;
        self
    }

    /// Registers one deployment into the broker's [`ModelCatalog`] without
    /// binding any role or default selection.
    ///
    /// # Examples
    /// ```text
    /// let config = BrokerConfig::default().with_catalog_model("openai/gpt-5.4-mini");
    /// let (selection, catalog) = config.local_models()?;
    /// assert!(selection.selected_model.is_none());
    /// assert_eq!(catalog.models().len(), 1);
    /// ```
    #[must_use]
    pub fn with_catalog_model(mut self, choice: impl Into<ModelChoice>) -> Self {
        self.catalog.push(choice.into());
        self
    }

    /// Registers multiple deployments into the broker's [`ModelCatalog`]
    /// without binding any role or default selection.
    ///
    /// # Examples
    /// ```text
    /// let config = BrokerConfig::default()
    ///     .with_catalog_models(["openai/gpt-5.4-mini", "anthropic/claude-sonnet-4-6"]);
    /// let (selection, catalog) = config.local_models()?;
    /// assert!(selection.roles.is_empty());
    /// assert_eq!(catalog.models().len(), 2);
    /// ```
    #[must_use]
    pub fn with_catalog_models<I, C>(mut self, choices: I) -> Self
    where
        I: IntoIterator<Item = C>,
        C: Into<ModelChoice>,
    {
        self.catalog.extend(choices.into_iter().map(Into::into));
        self
    }

    /// Set the model used when the default role has no explicit binding.
    #[must_use]
    pub fn with_model(mut self, choice: impl Into<ModelChoice>) -> Self {
        self.model = Some(choice.into());
        self
    }

    /// Bind one role. Leave the remaining bindings to the Harness.
    #[must_use]
    pub fn with_role(self, role: ModelRole, choice: impl Into<ModelChoice>) -> Self {
        self.with_role_options(role, choice, ModelBindingOptions::new())
    }

    /// Binds one role together with caller-supplied [`ModelBindingOptions`]
    /// defaults applied before Lua overrides.
    ///
    /// # Examples
    /// ```text
    /// let config = BrokerConfig::default().with_role_options(
    ///     ModelRole::new("writer")?,
    ///     "openai/gpt-5.4-mini",
    ///     ModelBindingOptions::new().with_effort("high"),
    /// );
    /// let (selection, _) = config.local_models()?;
    /// assert!(!selection.roles["writer"].as_scalar().unwrap().options.is_empty());
    /// ```
    #[must_use]
    pub fn with_role_options(
        mut self,
        role: ModelRole,
        choice: impl Into<ModelChoice>,
        options: ModelBindingOptions,
    ) -> Self {
        self.roles
            .insert(role, RoleAssignment::Scalar((choice.into(), options)));
        self
    }

    /// Replaces a role with an ordered list of choices and invocation defaults.
    /// Keeps duplicates and empty lists. The default role requires a scalar.
    #[must_use]
    pub fn with_role_list<C: Into<ModelChoice>>(
        mut self,
        role: ModelRole,
        members: impl IntoIterator<Item = (C, ModelBindingOptions)>,
    ) -> Self {
        let members = members
            .into_iter()
            .map(|(choice, options)| (choice.into(), options))
            .collect();
        self.roles.insert(role, RoleAssignment::List(members));
        self
    }

    /// Install a verified deployment snapshot for its exact [`ModelId`].
    /// A [`Client::fetch_models`](crate::Client::fetch_models) entry already
    /// includes pinned facts for fields omitted by discovery. A custom snapshot
    /// describes the entire deployment, including its verified switches and
    /// active levels. For a local boolean chat template, follow
    /// [`Model::with_model_info`]. [`Self::build`] checks the template against
    /// the selected route. Unselected profiles are ignored. Local limits apply
    /// last.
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

    /// Change the default timeout per receive and cap per response for string
    /// selections. The defaults are 120 seconds and 16 MiB. Preconfigured
    /// [`Model`] handles keep their own request limits.
    #[must_use]
    pub fn with_request_limits(mut self, receive_timeout: Duration, max_bytes: NonZeroU64) -> Self {
        self.limits = Some((receive_timeout, max_bytes));
        self
    }

    /// Resolve every configured choice and build a standalone [`Broker`].
    ///
    /// # Errors
    /// As for [`Broker::new`].
    pub fn build(self) -> Result<Broker, Error> {
        Broker::new(self)
    }

    /// Returns the configured choices and their effective descriptors without
    /// looking up credentials, building clients or contacting a provider.
    /// Explicit endpoints take precedence. For a missing endpoint, a selector
    /// may name a built-in provider from [`crate::ALL_PROVIDERS`] or its
    /// OpenAI Responses route. [`Self::build`] still requires configured
    /// endpoints and credentials for remote routes.
    ///
    /// # Errors
    /// Rejects unknown or ambiguous routes, malformed selectors and
    /// conflicting deployment settings as in [`Self::build`].
    pub fn local_models(&self) -> Result<(ModelSelection, ModelCatalog), Error> {
        let resolved = Resolved::new(self, Resolution::Local)?;
        let catalog = resolved.catalog()?;
        Ok((resolved.selection, catalog))
    }

    fn into_live(self) -> Result<Resolved, Error> {
        Resolved::new(&self, Resolution::Live)
    }

    /// Resolve one live selector without opening a connection. The returned [`ModelId`]
    /// names the endpoint and the exact upstream model. On the stock RunPod
    /// root `runpod/a/team/m` selects deployment `a` and model `team/m`.
    /// With a configured root the entire `a/team/m` is the upstream name.
    ///
    /// # Errors
    /// Rejects unknown, ambiguous or malformed routes and missing remote keys.
    pub fn resolve_model(&self, selector: &str) -> Result<(Endpoint, ModelId), Error> {
        resolve_endpoint_model(&self.endpoints, selector)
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

pub(crate) fn resolve_endpoint_model(
    endpoints: &[Endpoint],
    selector: &str,
) -> Result<(Endpoint, ModelId), Error> {
    resolve_route(endpoints, selector, Resolution::Live)
}

#[derive(Clone, Copy)]
enum Resolution {
    Local,
    Live,
}

fn local_builtin(id: &str) -> Result<Option<Endpoint>, Error> {
    let responses = id.eq_ignore_ascii_case(Dialect::OpenAiResponses.as_str());
    let Some(provider) = provider_by_name(if responses { "openai" } else { id }) else {
        return Ok(None);
    };
    let endpoint = Endpoint::from_provider(provider, None)?;
    Ok(if responses {
        endpoint.responses_sibling()
    } else {
        Some(endpoint)
    })
}

fn resolve_route(
    endpoints: &[Endpoint],
    selector: &str,
    resolution: Resolution,
) -> Result<(Endpoint, ModelId), Error> {
    let (id, model) = BrokerConfig::selector_parts(selector)
        .ok_or_else(|| Error::setup("provider_config", "expected an endpoint/model slug"))?;
    let mut matches = endpoints
        .iter()
        .filter(|ep| canonical(ep.id()).eq_ignore_ascii_case(id));
    let endpoint = match matches.next() {
        Some(endpoint) => Some(endpoint.clone()),
        None => match resolution {
            Resolution::Local => local_builtin(id)?,
            Resolution::Live => None,
        },
    }
    .ok_or_else(|| Error::setup("provider_config", format!("unknown direct endpoint `{id}`")))?;
    if matches.next().is_some() {
        return Err(conflict(
            "multiple endpoints share a provider name or alias",
        ));
    }
    if matches!(resolution, Resolution::Live) {
        require_route_credentials(&endpoint, selector)?;
    }
    let mut route = endpoint;
    let mut upstream = model;
    if route.provider().name == "runpod" && route.base_url().url() == "https://api.runpod.ai/v2" {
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
            route.id(),
            Arc::clone(route.provider()),
            url,
            route.key().cloned(),
        )?;
    }
    let id = ModelId::new(route.id(), upstream)
        .map_err(|error| with_fact(error, ErrorFact::Reason, "provider_config"))?;
    Ok((route, id))
}

fn require_route_credentials(endpoint: &Endpoint, selector: &str) -> Result<(), Error> {
    if endpoint.key().is_none() && !endpoint.base_url().is_loopback() {
        let key_env = endpoint.provider().key_env.as_str();
        let err = Error::setup(
            "provider_auth",
            format!(
                "direct model `{selector}` requires `{key_env}` in the environment or credential store"
            ),
        )
        .with_prose("The model backend credentials are not configured.");
        return Err(with_fact(
            with_fact(err, ErrorFact::Name, key_env),
            ErrorFact::Path,
            selector,
        ));
    }
    Ok(())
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
    Error::setup("ambiguous_route", detail)
}

/// One immutable selection of direct models. Share it via `Arc` across
/// ordinary and journaled runs. [`InferenceBroker::catalog`] returns the
/// configured catalog in model ID order, without contacting any provider.
/// For live discovery use [`Client::fetch_models`](crate::Client::fetch_models)
/// instead.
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
}

struct Route {
    selector: Arc<str>,
    model: Model,
}

impl fmt::Debug for Broker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Broker")
            .field("models", &self.routes.len())
            .finish_non_exhaustive()
    }
}

impl Broker {
    /// Start building a [`Broker`] from configured [`Model`] handles,
    /// `<endpoint>/<model>` selector strings, or both.
    #[must_use]
    pub fn builder() -> BrokerConfig {
        BrokerConfig::default()
    }

    /// Validates all requested catalog deployments, models and roles, then
    /// acquires shared HTTP and pacing resources. The default role takes
    /// precedence over the selected model; when neither is set, `default`
    /// stays unbound.
    ///
    /// # Errors
    /// Returns a setup error on an invalid endpoint, missing remote key,
    /// incompatible template settings or two deployments that would have the
    /// same model ID.
    pub fn new(config: BrokerConfig) -> Result<Self, Error> {
        config.into_live()?.connect(&BrokerPool::default())
    }

    /// Prepare a replacement for subsequent runs in the same pool. Existing
    /// runs retain their endpoints, limits and credentials through retries.
    ///
    /// # Errors
    /// Validation errors are the same as [`Self::new`]. The current broker
    /// stays unchanged; report a failed refresh to the requesting run.
    pub fn reconfigured(&self, config: BrokerConfig) -> Result<Self, Error> {
        config.into_live()?.connect(&self.pool)
    }

    /// Retrieve a configured [`Model`] handle for the exact `id`, sharing this
    /// broker's connection pool, pacing, credentials, limits and selector.
    ///
    /// # Errors
    /// Returns [`ErrorCode::Unavailable`] if `id` is not configured in this
    /// broker.
    pub fn model(&self, id: &ModelId) -> Result<Model, Error> {
        self.routes
            .get(id)
            .map(|route| route.model.clone())
            .ok_or_else(|| unavailable_model(id))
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
            .map(|(id, route)| (route.selector.as_ref(), id, route.model.endpoint()))
    }
}

fn unavailable_model(id: &ModelId) -> Error {
    Error::specific(
        ErrorCode::Unavailable,
        format!(
            "no direct provider client configured for `{}/{}`",
            id.server(),
            id.name()
        ),
    )
}

// Resolve all identities before touching shared state. In particular, an
// unchanged default needs neither a new catalog nor another pool lookup.
struct Resolved {
    targets: BTreeMap<ModelId, Target>,
    selection: ModelSelection,
}

struct Target {
    selector: Arc<str>,
    endpoint: Endpoint,
    config: ModelConfig,
    request_limits: (Duration, u64),
}

impl Resolved {
    fn new(config: &BrokerConfig, resolution: Resolution) -> Result<Self, Error> {
        let default_request_limits = config.limits.map_or(
            (DEFAULT_RECEIVE_TIMEOUT, DEFAULT_MAX_RESPONSE_BYTES),
            |(t, b)| (t, b.get()),
        );
        let mut targets = BTreeMap::<ModelId, Target>::new();
        let mut register = |choice: &ModelChoice| -> Result<ModelId, Error> {
            let (selector, endpoint, id, model_config, request_limits) = match choice {
                ModelChoice::Selector(selector) => {
                    let (endpoint, id) = resolve_route(&config.endpoints, selector, resolution)?;
                    let base = match config.profiles.get(&id) {
                        Some(profile) => ModelConfig::verified(&endpoint, &id, profile.clone())?,
                        None => ModelConfig::local(&endpoint, id.clone()),
                    };
                    let model_config = base.with_overrides(
                        &endpoint,
                        &id,
                        None,
                        config.model_limits.get(&id).copied(),
                    )?;
                    (
                        Arc::from(selector.as_str()),
                        endpoint,
                        id,
                        model_config,
                        default_request_limits,
                    )
                }
                ModelChoice::Model(model) => {
                    let endpoint = model.endpoint().clone();
                    let id = model.model_id().clone();
                    let selector: Arc<str> = model
                        .selector()
                        .cloned()
                        .unwrap_or_else(|| Arc::from(format!("{}/{}", id.server(), id.name())));
                    if matches!(resolution, Resolution::Live) {
                        require_route_credentials(&endpoint, &selector)?;
                    }
                    let model_config = model.config().with_overrides(
                        &endpoint,
                        &id,
                        config.profiles.get(&id),
                        config.model_limits.get(&id).copied(),
                    )?;
                    (selector, endpoint, id, model_config, model.request_limits())
                }
            };
            if let Some(previous) = targets.get(&id) {
                if previous.endpoint != endpoint
                    || previous.config != model_config
                    || previous.request_limits != request_limits
                {
                    return Err(conflict(
                        "multiple deployments share the same model identity",
                    ));
                }
            } else {
                targets.insert(
                    id.clone(),
                    Target {
                        selector,
                        endpoint,
                        config: model_config,
                        request_limits,
                    },
                );
            }
            Ok(id)
        };
        let selected_model = config.model.as_ref().map(&mut register).transpose()?;
        let roles = config
            .roles
            .iter()
            .map(|(role, assignment)| {
                let mut resolve = |(choice, options): &(ModelChoice, ModelBindingOptions)| {
                    register(choice).map(|id| ModelRoleMember {
                        id,
                        options: options.clone(),
                    })
                };
                let resolved = match assignment {
                    RoleAssignment::Scalar(member) => RoleAssignment::Scalar(resolve(member)?),
                    RoleAssignment::List(_) if role.is_default() => {
                        return Err(Error::setup(
                            "provider_config",
                            "default requires a scalar model",
                        ));
                    }
                    RoleAssignment::List(members) => RoleAssignment::List(
                        members
                            .iter()
                            .enumerate()
                            .map(|(i, member)| {
                                resolve(member).map_err(|mut err| {
                                    err.message = format!("{role}[{}]: {}", i + 1, err.message);
                                    err
                                })
                            })
                            .collect::<Result<_, _>>()?,
                    ),
                };
                Ok((role.clone(), resolved))
            })
            .collect::<Result<_, Error>>()?;
        for choice in &config.catalog {
            let _ = register(choice)?;
        }

        Ok(Self {
            targets,
            selection: ModelSelection {
                selected_model,
                roles,
            },
        })
    }

    fn matches(&self, active: &Broker) -> bool {
        self.selection == active.selection
            && self.targets.len() == active.routes.len()
            && self.targets.iter().all(|(id, target)| {
                active.routes.get(id).is_some_and(|route| {
                    route.selector == target.selector
                        && route.model.endpoint() == &target.endpoint
                        && route.model.config() == &target.config
                        && route.model.request_limits() == target.request_limits
                })
            })
    }

    fn catalog(&self) -> Result<ModelCatalog, Error> {
        ModelCatalog::new(
            self.targets
                .values()
                .map(|target| target.config.effective().clone()),
        )
    }

    fn connect(self, pool: &BrokerPool) -> Result<Broker, Error> {
        let catalog = self.catalog()?;
        let mut routes = BTreeMap::new();
        for (id, target) in self.targets {
            let client = pool.route_client(target.endpoint, target.request_limits)?;
            let model =
                Model::rebind_to_client(client, target.config, Arc::clone(&target.selector));
            routes.insert(
                id,
                Route {
                    selector: target.selector,
                    model,
                },
            );
        }
        Ok(Broker {
            pool: pool.clone(),
            selection: self.selection,
            catalog,
            routes,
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
        let next = config.into_live()?;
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

    fn catalog(&self) -> ModelCatalog {
        self.catalog.clone()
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
            let error = unavailable_model(request.model());
            return Box::pin(std::future::ready(Err(error)));
        };
        match route.model.prepare_request(request) {
            Ok(prepared) => route.model.dispatch_prepared(prepared, on_event),
            Err(error) => Box::pin(std::future::ready(Err(error))),
        }
    }
}

#[cfg(test)]
#[path = "broker-tests.rs"]
mod tests;
