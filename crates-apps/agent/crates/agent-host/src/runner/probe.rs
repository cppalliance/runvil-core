//! Shares explicitly authorized tool checks across callers of one Host.

use std::sync::{Arc, Mutex, PoisonError};

use runvil_context::{InferenceRequest, chat_has_tools};
use runvil_host::client::{Dialect, Model, ProbeConsent, ToolProbeOutcome};
use runvil_types::{Error, ErrorCode, InferenceOptions, ModelDescriptor, ModelId};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::watch;
use tokio::task::JoinSet;

use super::{ModelOptions, RoleBindingSpec, SharedRuntime, broker, gateway};

/// Reports the evidence from a basic tool check, not a guarantee about other requests.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ToolProbeReport {
    /// Full deployment selector, including the endpoint.
    pub model: String,
    /// Settings after resolving defaults and relative effort.
    pub effective_settings: InferenceOptions,
    /// What the finished reply established for these settings.
    pub outcome: ToolProbeOutcome,
    /// True for an earlier saved result. Callers sharing a live attempt see false.
    pub cached: bool,
}

// Identify what the provider tested, without retaining credentials or private URLs.
// A display rename must not trigger another potentially billable request.
struct Key {
    deployment: ModelId,
    endpoint: [u8; 32],
    credential: Option<[u8; 32]>,
    dialect: Dialect,
    profile: ModelDescriptor,
    settings: InferenceOptions,
}

impl PartialEq for Key {
    fn eq(&self, other: &Self) -> bool {
        self.deployment == other.deployment
            && self.endpoint == other.endpoint
            && self.credential == other.credential
            && self.dialect == other.dialect
            && self.settings == other.settings
            && self.profile.same_route(&other.profile)
    }
}

impl Eq for Key {}

impl Key {
    fn new(model: &Model, deployment: &ModelId, settings: &InferenceOptions) -> Self {
        let endpoint = model.endpoint();
        Self {
            deployment: deployment.clone(),
            endpoint: Sha256::digest(endpoint.base_url().url().as_bytes()).into(),
            credential: endpoint
                .key()
                .map(|key| Sha256::digest(key.expose_secret().as_bytes()).into()),
            dialect: model.dialect(),
            profile: model.model_info().clone(),
            settings: settings.clone(),
        }
    }
}

type Check = Result<ToolProbeOutcome, Error>;
type Reply = watch::Receiver<Option<Check>>;

#[derive(Default)]
struct Registry {
    closed: bool,
    tasks: JoinSet<()>,
    entries: Vec<(Key, Reply)>,
}

#[derive(Clone, Default)]
pub(super) struct ProbeCache(Arc<Mutex<Registry>>);

fn confirmed(reply: &Reply) -> Option<ToolProbeOutcome> {
    match reply.borrow().as_ref() {
        Some(Ok(outcome @ (ToolProbeOutcome::Supported | ToolProbeOutcome::Unsupported))) => {
            Some(*outcome)
        }
        _ => None,
    }
}

impl ProbeCache {
    fn registry(&self) -> std::sync::MutexGuard<'_, Registry> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn clear(&self) {
        let mut registry = self.registry();
        registry.entries.clear();
        while registry.tasks.try_join_next().is_some() {}
    }

    pub(super) fn may_block(&self, request: &InferenceRequest) -> bool {
        chat_has_tools(request.messages(), request.tools())
            && self.registry().entries.iter().any(|(key, reply)| {
                &key.deployment == request.model()
                    && confirmed(reply) == Some(ToolProbeOutcome::Unsupported)
            })
    }

    pub(super) fn check_request(
        &self,
        model: &Model,
        request: &InferenceRequest,
    ) -> Result<(), Error> {
        if !chat_has_tools(request.messages(), request.tools()) {
            return Ok(());
        }
        // Keep the full deployment path, including a RunPod endpoint ID, but
        // compare the resolved server rather than the caller's alias.
        let requested = request.model();
        let slug = format!("{}/{}", requested.server(), requested.name());
        let deployment = broker::logical_id(&slug, model.model_info().id().server())?;
        let key = Key::new(model, &deployment, request.options());
        if self.registry().entries.iter().any(|(saved, reply)| {
            saved == &key && confirmed(reply) == Some(ToolProbeOutcome::Unsupported)
        }) {
            return Err(Error::setup(
                "unsupported_setting",
                format!(
                    "{}/{}: the provider rejected tools for these settings; change the model or settings",
                    key.deployment.server(),
                    key.deployment.name()
                ),
            ));
        }
        Ok(())
    }

    // The registry, not the first caller, owns the send. Dropping one
    // receiver cannot cancel a request the provider may already have billed.
    fn join_or_start(
        &self,
        model: Model,
        key: Key,
        consent: ProbeConsent,
    ) -> Result<(Reply, bool), Error> {
        let mut registry = self.registry();
        if registry.closed {
            return Err(Error::canceled());
        }
        while registry.tasks.try_join_next().is_some() {}
        // The registry's receiver never advances. A published error or
        // inconclusive answer expires even before the sender is dropped.
        registry.entries.retain(|(_, reply)| {
            matches!(reply.has_changed(), Ok(false)) || confirmed(reply).is_some()
        });
        if let Some((_, reply)) = registry.entries.iter().find(|(saved, _)| *saved == key) {
            return Ok((reply.clone(), confirmed(reply).is_some()));
        }
        let (send, reply) = watch::channel(None);
        let settings = key.settings.clone();
        registry.entries.push((key, reply.clone()));
        registry.tasks.spawn(async move {
            let result = model.probe_tools(&settings, consent).await;
            send.send_replace(Some(result));
        });
        Ok((reply, false))
    }
}

impl SharedRuntime {
    /// Checks tool calling for one model using this Host's credentials.
    ///
    /// Ask the operator before each invocation. A provider may charge for
    /// one request even if the caller disconnects or the reply times out.
    /// Runtime clones share pending checks and definitive results for the
    /// same deployment, endpoint, provider API, credentials, model profile
    /// and effective settings. Success confirms basic tool calling only.
    ///
    /// The provider check has 120 seconds, including the wait for quota.
    /// A timeout returns `Ok` with [`ToolProbeOutcome::Inconclusive`] unless
    /// the provider already rejected the request. Later calls sharing the
    /// quota automatically wait out any remaining cooldown.
    /// A caller that stops waiting leaves the shared attempt running. A retry
    /// joins a pending attempt, reuses a definitive result or starts one new
    /// request. Errors and inconclusive results are never reused.
    ///
    /// # Errors
    /// Returns a configuration error for offline use, an invalid selector or
    /// incompatible settings. Authentication and transport failures are
    /// returned separately. Obtain new consent before retrying.
    ///
    /// # Examples
    /// ```text
    /// let model = RoleBindingSpec::new(
    ///     "local/reviewer", ModelBindingOptions::new().with_effort("low")
    /// )?;
    /// let report = runtime.probe_tools(model, ProbeConsent::AllowCharge).await?;
    /// let effort = report.effective_settings.effort.as_ref().map(|level| level.as_str());
    /// ```
    pub async fn probe_tools(
        &self,
        model: RoleBindingSpec,
        consent: ProbeConsent,
    ) -> Result<ToolProbeReport, Error> {
        check_probe_input(self, &model)?;
        let options = self
            .resolve_options(ModelOptions::default(), self.redactor())
            .await?;
        probe_with_options(self, model, consent, &options).await
    }
}

/// Checks tool calling with credentials reloaded for this gateway request.
///
/// Authenticate and obtain consent for each request. Changing credentials
/// prevents reuse of a previous check. The same timeout and retry rules as
/// [`SharedRuntime::probe_tools`] apply.
///
/// # Errors
/// Returns the errors of [`SharedRuntime::probe_tools`] or a credential store error.
/// Correct the cause before asking for consent again.
///
/// # Examples
/// ```text
/// let report = agent_host::gateway_probe_tools(&runtime, model, ProbeConsent::AllowCharge).await?;
/// ```
pub async fn gateway_probe_tools(
    runtime: &SharedRuntime,
    model: RoleBindingSpec,
    consent: ProbeConsent,
) -> Result<ToolProbeReport, Error> {
    check_probe_input(runtime, &model)?;
    let policy = runtime.credentials.clone();
    let options = tokio::task::spawn_blocking(move || {
        let (_, _, resolved) = gateway::resolve_secrets(policy.as_ref())?;
        Ok::<_, Error>(ModelOptions {
            endpoints: resolved.endpoints,
            invalid_endpoint_urls: resolved.invalid_endpoint_urls,
            ..ModelOptions::default()
        })
    })
    .await
    .map_err(|_| Error::specific(ErrorCode::Internal, "credential lookup failed"))??;
    probe_with_options(runtime, model, consent, &options).await
}

fn check_probe_input(runtime: &SharedRuntime, model: &RoleBindingSpec) -> Result<(), Error> {
    if runtime.current_application().is_some_and(|app| !app.live) {
        return Err(Error::setup("offline", "a tool check requires a live Host"));
    }
    let slug = model.model();
    if broker::direct_parts(slug).is_none()
        || slug.contains("://")
        || slug.chars().any(char::is_control)
    {
        return Err(Error::invalid_request("expected one endpoint/model"));
    }
    model.options().validate_pending(None)
}

async fn probe_with_options(
    runtime: &SharedRuntime,
    spec: RoleBindingSpec,
    consent: ProbeConsent,
    options: &ModelOptions,
) -> Result<ToolProbeReport, Error> {
    let (endpoint, upstream) = broker::resolve_endpoint(options, spec.model())?;
    let id = broker::logical_id(spec.model(), upstream.server())?;
    let model = runtime.pool.client(endpoint)?.model(upstream.name())?;
    let info = model.model_info();
    info.validate_chat()?;
    let settings = InferenceOptions::from(spec.options()).resolve_for(info, true)?;
    let key = Key::new(&model, &id, &settings);
    let (mut reply, cached) = runtime.probes.join_or_start(model, key, consent)?;
    let outcome = reply
        .wait_for(Option::is_some)
        .await
        .map_err(|_| Error::canceled())?
        .clone()
        .ok_or_else(Error::canceled)??;
    Ok(ToolProbeReport {
        model: format!("{}/{}", id.server(), id.name()),
        effective_settings: settings,
        outcome,
        cached,
    })
}

/// Counts provider checks still running, even after their callers disconnect.
#[must_use]
pub fn active_tool_probes(runtime: &SharedRuntime) -> u64 {
    let mut registry = runtime.probes.registry();
    while registry.tasks.try_join_next().is_some() {}
    registry.tasks.len() as u64
}

/// Stops accepting checks, cancels local attempts and releases waiting callers.
///
/// The provider may still process and bill a request it already received.
pub async fn shutdown_probes(runtime: &SharedRuntime) {
    let mut tasks = {
        let mut registry = runtime.probes.registry();
        registry.closed = true;
        std::mem::take(&mut registry.tasks)
    };
    tasks.shutdown().await;
}

#[cfg(test)]
mod tests;
