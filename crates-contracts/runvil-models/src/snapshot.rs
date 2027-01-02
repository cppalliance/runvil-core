//! Keeps live bindings and catalog pins separate from completed dispatches.

use crate::resolution::{assignment, member_index};
use crate::{ModelDeclarationSite, ModelRequirement, ModelRequirements, lookup_catalog_model};
use runvil_types::{
    Error, ErrorCode, ErrorFact, ModelBinding, ModelBindingOptions, ModelBindings, ModelCatalog,
    ModelDescriptor, ModelRole, ModelRoleMember, ModelSelection, ModelTarget, RoleAssignment,
    ThinkingSupport, place,
};
use std::{collections::BTreeMap, ops::Range, sync::Arc};

/// Reports one startup requirement that the supplied models cannot satisfy.
#[derive(Clone, Debug)]
pub struct ModelGap {
    /// Declared job or implicit default.
    pub role: ModelRole,
    /// Declaration that imposed the constraint, or `None` for the implicit default.
    pub site: Option<ModelDeclarationSite>,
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
    ranges: BTreeMap<ModelRole, Range<usize>>,
    gaps: Vec<ModelGap>,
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
        Self::build(catalog, selection, requirements, true)
    }

    fn build(
        catalog: ModelCatalog,
        selection: ModelSelection,
        requirements: Arc<ModelRequirements>,
        startup: bool,
    ) -> Self {
        let mut gaps = Vec::new();
        let mut resolved = resolve_roles(&selection, &requirements, startup, &mut gaps);
        // Section startup exposes declared roles first, then the implicit default.
        let implicit = if requirements.contains(ModelRole::DEFAULT) {
            None
        } else {
            resolved.remove_entry(ModelRole::DEFAULT)
        };
        let mut bindings = ModelBindings::default();
        let mut ranges = BTreeMap::new();
        for (role, members) in resolved.into_iter().chain(implicit) {
            let req = requirements.get(role.as_str());
            let multiple = req.is_some_and(ModelRequirement::multiple);
            let start = bindings.bindings().len();
            for (offset, member) in members.into_iter().enumerate() {
                // Selection errors take priority over requirement gaps. During
                // replay even a missing live deployment must wait for handoff.
                let Some(info) = catalog.get(&member.id) else {
                    continue;
                };
                let target = if multiple {
                    let Ok(index) = member_index(&role, offset) else {
                        continue;
                    };
                    ModelTarget::RoleMember {
                        role: role.clone(),
                        index,
                        id: member.id.clone(),
                    }
                } else {
                    ModelTarget::role(role.clone())
                };
                let binding = ModelBinding::new(
                    target,
                    info.description(),
                    member.id,
                    ModelBindingOptions::new(),
                    info.context(),
                )
                .with_catalog_info(info.clone())
                .with_required_thinking(req.and_then(ModelRequirement::thinking))
                .with_minimum_context(req.and_then(ModelRequirement::min_context))
                .with_binding_options(member.options);
                if startup || multiple {
                    check_binding(&role, req, &binding, &mut gaps);
                }
                bindings.push(binding);
            }
            ranges.insert(role, start..bindings.bindings().len());
        }
        gaps.sort_by(|a, b| a.role.cmp(&b.role));
        Self {
            catalog,
            selection,
            requirements,
            bindings: Arc::new(bindings),
            ranges,
            gaps,
        }
    }

    /// Checks the original choices against the catalog, locating list errors at their declaration.
    /// Call before accepting a fresh selection, separately from inspecting prompt gaps.
    ///
    /// # Errors
    /// Reports missing deployments or invalid settings. Correct the named assignment before retrying.
    pub fn check_selection(&self) -> Result<(), Error> {
        self.requirements
            .check_selection(&self.catalog, &self.selection)
    }

    /// Checks all list assignments while leaving scalar capability checks for use.
    ///
    /// # Errors
    /// Reports a selection or declaration mismatch. The old snapshot stays usable.
    pub fn replacement(
        &self,
        catalog: ModelCatalog,
        selection: ModelSelection,
    ) -> Result<Self, Error> {
        self.requirements.check_selection(&catalog, &selection)?;
        let next = Self::build(catalog, selection, Arc::clone(&self.requirements), false);
        if let Some(gap) = next.gaps.first() {
            let mut error = Error::from_text(
                ErrorCode::RequirementsUnmet,
                format!("role '{}': {}", gap.role, gap.reason),
            );
            error
                .facts
                .insert(ErrorFact::Reason, "model_requirements".into());
            if let Some(site) = &gap.site {
                error = place(error, site.file(), site.line());
            }
            return Err(error);
        }
        Ok(next)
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
    pub fn gaps(&self) -> &[ModelGap] {
        &self.gaps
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

    /// Returns the only member of a role.
    ///
    /// # Errors
    /// Rejects unknown, empty or ambiguous roles. Use [`Self::get_all`] to iterate.
    pub fn get(&self, name: &str) -> Result<ModelBinding, Error> {
        match self.get_all(name)? {
            [] => Err(Error::phrased(ErrorCode::ModelRequired)),
            [one] => Ok(one.clone()),
            many => Err(Error::setup(
                "invalid_value",
                format!(
                    "role `{name}` has {} members; expected exactly one, use models.get_all(\"{name}\") to select a member",
                    many.len()
                ),
            )),
        }
    }

    /// Borrows the assigned handles in caller order, including duplicates.
    ///
    /// # Errors
    /// Rejects unknown names. An unassigned role yields an empty slice.
    pub fn get_all(&self, name: &str) -> Result<&[ModelBinding], Error> {
        if name != ModelRole::DEFAULT && !self.requirements.contains(name) {
            let valid = self.requirements.valid_role_names().join(", ");
            return Err(Error::setup(
                "invalid_value",
                format!("unknown model role `{name}` (valid roles for this prompt: {valid})"),
            ));
        }
        Ok(self
            .ranges
            .get(name)
            .map_or(&[], |range| &self.bindings.bindings()[range.clone()]))
    }

    fn resolve<'a>(
        &'a self,
        base: &ModelBinding,
    ) -> Result<(&'a ModelDescriptor, ModelBindingOptions), Error> {
        match base.target() {
            ModelTarget::Role { role } => {
                let [binding] = self.get_all(role.as_str())? else {
                    return Err(Error::phrased(ErrorCode::ModelRequired));
                };
                Ok((
                    lookup_catalog_model(&self.catalog, binding.id(), Some(role))?,
                    binding.binding_options().clone(),
                ))
            }
            ModelTarget::RoleMember { role, id, .. } => Ok((
                lookup_catalog_model(&self.catalog, id, Some(role))?,
                base.binding_options().clone(),
            )),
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

fn resolve_roles(
    selection: &ModelSelection,
    requirements: &ModelRequirements,
    startup: bool,
    gaps: &mut Vec<ModelGap>,
) -> BTreeMap<ModelRole, Vec<ModelRoleMember>> {
    let mut resolved = BTreeMap::new();
    let default = ModelRole::default_role();
    let implicit = (!requirements.contains(ModelRole::DEFAULT)).then_some(&default);
    for role in requirements.roles().chain(implicit) {
        let req = requirements.get(role.as_str());
        let supplied = selection.roles.get(role);
        let mut gap = |site: &ModelDeclarationSite, reason| {
            gaps.push(ModelGap {
                role: role.clone(),
                site: Some(site.clone()),
                reason,
            });
        };
        if let Some(req) = req {
            if let Some(value) = supplied
                && req.multiple() != matches!(value, RoleAssignment::List(_))
            {
                let reason = if req.multiple() {
                    "requires a list, got a scalar"
                } else {
                    "requires a scalar, got a list"
                };
                gap(&req.locations()[0], reason.to_owned());
                continue;
            }
            if req.multiple() {
                let members = match supplied {
                    Some(RoleAssignment::List(members)) => members.as_slice(),
                    _ => &[],
                };
                if let Some((site, reason)) = req.count_gap(members.len()) {
                    let actual = if supplied.is_none() {
                        "omitted (0)".to_owned()
                    } else {
                        members.len().to_string()
                    };
                    gap(site, format!("{reason}, got {actual}"));
                }
                resolved.insert(role.clone(), members.to_vec());
                continue;
            }
        }
        if let Some((id, opts)) = assignment(selection, role, |r| requirements.fallback_of(r)) {
            resolved.insert(
                role.clone(),
                vec![ModelRoleMember {
                    id: id.clone(),
                    options: opts.cloned().unwrap_or_default(),
                }],
            );
        } else if startup && let Some(req) = req {
            gap(
                &req.locations()[0],
                req.fallback().map_or_else(
                    || "no model assigned".to_owned(),
                    |fallback| format!("no model assigned (fallback '{fallback}' is also unbound)"),
                ),
            );
        }
    }
    resolved
}

fn check_binding(
    role: &ModelRole,
    req: Option<&ModelRequirement>,
    bound: &ModelBinding,
    gaps: &mut Vec<ModelGap>,
) {
    let Some(req) = req else {
        if !bound.binding_options().is_empty()
            && let Err(error) = bound.effective_options(false)
        {
            gaps.push(ModelGap {
                role: role.clone(),
                site: None,
                reason: error.to_string(),
            });
        }
        return;
    };
    let minimum = req.min_context();
    let thinking = req.thinking();
    // Report the window gap at its own site. It must not mask an
    // independent thinking or caller-settings failure.
    let settings = bound.clone().with_minimum_context(None);
    let info = bound.render_info();
    let mut gap = |site: &ModelDeclarationSite, reason: std::fmt::Arguments<'_>| {
        gaps.push(ModelGap {
            role: role.clone(),
            site: Some(site.clone()),
            reason: if req.multiple() {
                format!("{}: {reason}", bound.alias())
            } else {
                reason.to_string()
            },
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
