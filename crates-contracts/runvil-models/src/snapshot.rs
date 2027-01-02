//! Keeps live bindings and catalog pins separate from completed dispatches.

use crate::resolution::assignment;
use crate::{
    ModelDeclarationSite, ModelRequirement, ModelRequirements, lookup_catalog_model,
    resolve_model_selection,
};
use runvil_types::{
    Error, ErrorCode, ModelBinding, ModelBindingOptions, ModelBindings, ModelCatalog,
    ModelDescriptor, ModelRole, ModelSelection, ModelTarget, RoleAssignment, ThinkingSupport,
};
use std::sync::Arc;

const LIST_UNSUPPORTED: &str = "ordered model lists can be inspected but cannot be executed yet";

/// Reports one startup requirement that the supplied models cannot satisfy.
#[derive(Debug)]
pub struct ModelGap<'a> {
    /// Declared job or implicit default.
    pub role: ModelRole,
    /// Declaration that imposed the constraint, or `None` for the implicit default.
    pub site: Option<&'a ModelDeclarationSite>,
    /// Specific mismatch for the startup report.
    pub reason: String,
}

/// Pairs a catalog with the roles and settings active at one checkpoint.
#[derive(Clone, Debug, Default)]
pub struct ModelSnapshot {
    catalog: ModelCatalog,
    selection: ModelSelection,
    requirements: Arc<ModelRequirements>,
    bindings: Arc<ModelBindings>,
}

impl ModelSnapshot {
    /// Captures choices without refusing a replay for an unusable live assignment.
    /// Check membership before installation and inspect gaps only at startup.
    #[must_use]
    pub fn new(
        catalog: ModelCatalog,
        selection: ModelSelection,
        requirements: Arc<ModelRequirements>,
    ) -> Self {
        let mut bindings = ModelBindings::default();
        let default = ModelRole::default_role();
        let implicit = (!requirements.contains(ModelRole::DEFAULT)).then_some(&default);
        for role in requirements.roles().chain(implicit) {
            if requirements
                .get(role.as_str())
                .is_some_and(ModelRequirement::multiple)
            {
                continue;
            }
            let Some((id, opts)) = assignment(&selection, role, |r| requirements.fallback_of(r))
            else {
                continue;
            };
            let Some(info) = catalog.get(id) else {
                continue;
            };
            let base = anonymous(role, &requirements);
            bindings.push(rebuild_binding(
                &base,
                Some(info.clone()),
                opts.cloned().unwrap_or_default(),
            ));
        }
        Self {
            catalog,
            selection,
            requirements,
            bindings: Arc::new(bindings),
        }
    }

    /// Returns a replacement after checking membership, leaving per-use checks for dispatch.
    ///
    /// # Errors
    /// Returns the first missing assignment. The current snapshot stays usable.
    pub fn replacement(
        &self,
        catalog: ModelCatalog,
        selection: ModelSelection,
    ) -> Result<Self, Error> {
        resolve_model_selection(&catalog, &selection)?;
        if let Some(role) = self
            .requirements
            .iter()
            .find(|(_, req)| req.multiple())
            .map(|(role, _)| role)
            .or_else(|| {
                selection.roles.iter().find_map(|(role, value)| {
                    matches!(value, RoleAssignment::List(_)).then_some(role)
                })
            })
        {
            return Err(Error::setup(
                "invalid_value",
                format!("role `{role}`: {LIST_UNSUPPORTED}"),
            ));
        }
        Ok(Self::new(
            catalog,
            selection,
            Arc::clone(&self.requirements),
        ))
    }

    /// Returns the ordered discovery results.
    #[must_use]
    pub fn catalog(&self) -> &ModelCatalog {
        &self.catalog
    }

    /// Returns the original choices for recording, before following fallbacks.
    #[must_use]
    pub fn selection(&self) -> &ModelSelection {
        &self.selection
    }

    /// Shares the role bindings with every section initialized from this snapshot.
    #[must_use]
    pub fn bindings(&self) -> &Arc<ModelBindings> {
        &self.bindings
    }

    /// Lists startup gaps in role order, checking prompt constraints before caller options.
    #[must_use]
    pub fn gaps(&self) -> Vec<ModelGap<'_>> {
        let mut gaps = Vec::new();
        for (role, req) in self.requirements.iter() {
            if req.multiple()
                || matches!(
                    self.selection.roles.get(role),
                    Some(RoleAssignment::List(_))
                )
            {
                gaps.push(ModelGap {
                    role: role.clone(),
                    site: Some(&req.locations()[0]),
                    reason: LIST_UNSUPPORTED.to_owned(),
                });
                continue;
            }
            let minimum = req.min_context();
            let thinking = req.thinking();
            let Some(bound) = self.bindings.binding(role.as_str()) else {
                let reason = req.fallback().map_or_else(
                    || "no model assigned".to_owned(),
                    |fallback| format!("no model assigned (fallback '{fallback}' is also unbound)"),
                );
                gaps.push(ModelGap {
                    role: role.clone(),
                    site: Some(&req.locations()[0]),
                    reason,
                });
                continue;
            };
            // Report the window gap at its own site. It must not mask an
            // independent thinking or caller-settings failure.
            let settings = bound.clone().with_minimum_context(None);
            let info = bound.render_info();
            let mut gap = |site, reason: std::fmt::Arguments<'_>| {
                gaps.push(ModelGap {
                    role: role.clone(),
                    site: Some(site),
                    reason: reason.to_string(),
                });
            };
            if let Some(minimum) = minimum
                && info.context().is_none_or(|ctx| ctx < minimum)
            {
                let site = req.min_context_site().unwrap_or(&req.locations()[0]);
                let actual = info
                    .context()
                    .map_or_else(|| "none".to_owned(), |ctx| ctx.to_string());
                gap(
                    site,
                    format_args!(
                        "requires a context of at least {minimum} tokens; \
                        the model filling it provides {actual}"
                    ),
                );
            }
            let mode = info.thinking();
            // A switchable deployment can still require an active default
            // level or budget to honor the prompt's switch.
            let mut role_thinking_failed = false;
            if let Some(on) = thinking
                && let Err(error) = settings
                    .clone()
                    .with_binding_options(ModelBindingOptions::new())
                    .effective_options(false)
            {
                role_thinking_failed = true;
                let site = req.thinking_site().unwrap_or(&req.locations()[0]);
                let mismatch = match (on, mode) {
                    (true, Some(ThinkingSupport::Never)) => Some("Never"),
                    (false, Some(ThinkingSupport::Always)) => Some("Always"),
                    (_, None) => Some("none"),
                    _ => None,
                };
                if let Some(actual) = mismatch {
                    gap(
                        site,
                        format_args!(
                            "requires 'thinking: {on}'; \
                            the thinking capability of the model filling it is {actual}"
                        ),
                    );
                } else {
                    gap(site, format_args!("requires 'thinking: {on}'; {error}"));
                }
            }

            if !role_thinking_failed
                && !bound.binding_options().is_empty()
                && let Err(error) = settings.effective_options(false)
            {
                gap(&req.locations()[0], format_args!("{error}"));
            }
        }
        for (role, value) in &self.selection.roles {
            if matches!(value, RoleAssignment::List(_))
                && !self.requirements.contains(role.as_str())
            {
                gaps.push(ModelGap {
                    role: role.clone(),
                    site: None,
                    reason: LIST_UNSUPPORTED.to_owned(),
                });
            }
        }
        if !self.requirements.contains(ModelRole::DEFAULT)
            && let Some(binding) = self.bindings.binding(ModelRole::DEFAULT)
            && !binding.binding_options().is_empty()
            && let Err(error) = binding.effective_options(false)
        {
            gaps.push(ModelGap {
                role: ModelRole::default_role(),
                site: None,
                reason: error.to_string(),
            });
        }
        gaps
    }

    /// Returns the active role or an anonymous default after an empty replacement.
    #[must_use]
    pub fn default_binding(&self) -> ModelBinding {
        self.bindings
            .binding(ModelRole::DEFAULT)
            .cloned()
            .unwrap_or_else(|| anonymous(&ModelRole::default_role(), &self.requirements))
    }

    /// Starts a chain with the active default and any initial invocation overrides.
    /// Only the invocation survives a change of deployment or caller settings.
    #[must_use]
    pub fn initial_default(&self, startup: &ModelBindings) -> Option<ModelBinding> {
        let current = self.bindings.binding(ModelRole::DEFAULT)?.clone();
        Some(match startup.binding(ModelRole::DEFAULT) {
            Some(base) => current.with_invocation(base.invocation().clone()),
            None => current,
        })
    }

    /// Looks up a declared role or the implicit default.
    ///
    /// # Errors
    /// Rejects unknown names and unassigned roles.
    pub fn get(&self, name: &str) -> Result<ModelBinding, Error> {
        if name != ModelRole::DEFAULT && !self.requirements.contains(name) {
            let valid = self.requirements.valid_role_names().join(", ");
            return Err(Error::setup(
                "invalid_value",
                format!("unknown model role `{name}` (valid roles for this prompt: {valid})"),
            ));
        }
        self.bindings
            .binding(name)
            .cloned()
            .ok_or_else(|| Error::phrased(ErrorCode::ModelRequired))
    }

    fn resolve<'a>(
        &'a self,
        base: &ModelBinding,
    ) -> Result<(&'a ModelDescriptor, ModelBindingOptions), Error> {
        match base.target() {
            ModelTarget::Role { role } => {
                if self
                    .requirements
                    .get(role.as_str())
                    .is_some_and(ModelRequirement::multiple)
                {
                    return Err(Error::setup(
                        "invalid_value",
                        format!("role `{role}`: {LIST_UNSUPPORTED}"),
                    ));
                }
                let (id, options) =
                    assignment(&self.selection, role, |r| self.requirements.fallback_of(r))
                        .ok_or_else(|| Error::phrased(ErrorCode::ModelRequired))?;
                Ok((
                    lookup_catalog_model(&self.catalog, id, Some(role))?,
                    options.cloned().unwrap_or_default(),
                ))
            }
            ModelTarget::Catalog { id } => Ok((
                lookup_catalog_model(&self.catalog, id, None)?,
                base.binding_options().clone(),
            )),
            _ => Err(Error::phrased(ErrorCode::ModelRequired)),
        }
    }

    /// Reconstructs a chain selection without checking its Lua overrides.
    /// Missing assignments become anonymous until the next selection.
    #[must_use]
    pub fn reconstruct(&self, base: &ModelBinding) -> ModelBinding {
        match self.resolve(base) {
            Ok((info, opts)) => rebuild_binding(base, Some(info.clone()), opts),
            Err(_) => rebuild_binding(
                base,
                None,
                if base.target().as_role().is_some() {
                    ModelBindingOptions::new()
                } else {
                    base.binding_options().clone()
                },
            ),
        }
    }

    /// Uses the answered deployment for accounting even after a replacement.
    #[must_use]
    pub fn completed(&self, base: &ModelBinding, dispatch: ModelDescriptor) -> ModelBinding {
        let opts = match base.target() {
            ModelTarget::Role { role } => self
                .bindings
                .binding(role.as_str())
                .map(|b| b.binding_options().clone())
                .unwrap_or_default(),
            _ => base.binding_options().clone(),
        };
        rebuild_binding(base, Some(dispatch), opts)
    }

    /// Applies resets and overrides before checking the resulting selection.
    ///
    /// # Errors
    /// Returns a lookup or settings error without changing the saved handle.
    pub fn configure(
        &self,
        base: &ModelBinding,
        changes: ModelBindingOptions,
        reset_thinking: bool,
    ) -> Result<ModelBinding, Error> {
        let (info, opts) = self.resolve(base)?;
        rebuild_binding(base, Some(info.clone()), opts)
            .configure(changes, reset_thinking)?
            .rebind(info.clone())
    }

    /// Checks a saved handle against the current assignment or exact catalog pin.
    ///
    /// # Errors
    /// Returns a missing model or incompatible requirements or settings error before dispatch.
    pub fn rebind(&self, base: &ModelBinding) -> Result<ModelBinding, Error> {
        let (info, opts) = self.resolve(base)?;
        base.clone().with_binding_options(opts).rebind(info.clone())
    }
}

fn anonymous(role: &ModelRole, requirements: &ModelRequirements) -> ModelBinding {
    let req = requirements.get(role.as_str());
    ModelBinding::anonymous(role.clone(), req.and_then(ModelRequirement::thinking))
        .with_minimum_context(req.and_then(ModelRequirement::min_context))
}

/// Rebuilds `base` against a newly observed `ModelDescriptor` (or marks it
/// anonymous/unknown when `info` is `None`), preserving its structured
/// [`ModelTarget`], active caller `binding_options`, Lua `invocation` settings,
/// and prompt requirements.
fn rebuild_binding(
    base: &ModelBinding,
    info: Option<ModelDescriptor>,
    binding_options: ModelBindingOptions,
) -> ModelBinding {
    match info {
        Some(desc) => ModelBinding::new(
            base.target().clone(),
            desc.description(),
            desc.id().clone(),
            ModelBindingOptions::new(),
            desc.context(),
        )
        .with_required_thinking(base.required_thinking())
        .with_minimum_context(base.minimum_context())
        .with_catalog_info(desc)
        .with_binding_options(binding_options)
        .with_invocation(base.invocation().clone()),
        None => match base.target() {
            ModelTarget::Role { role } => {
                ModelBinding::anonymous(role.clone(), base.required_thinking())
                    .with_minimum_context(base.minimum_context())
                    .with_binding_options(binding_options)
                    .with_invocation(base.invocation().clone())
            }
            _ => ModelBinding::new(
                base.target().clone(),
                "",
                base.id().clone(),
                ModelBindingOptions::new(),
                None,
            )
            .with_required_thinking(base.required_thinking())
            .with_minimum_context(base.minimum_context())
            .with_binding_options(binding_options)
            .with_invocation(base.invocation().clone()),
        },
    }
}
