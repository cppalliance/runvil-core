//! Resolves active role bindings and saved catalog pins at a checkpoint.

use std::collections::BTreeMap;

use runvil_types::{
    Error, ErrorCode, ErrorFact, InferenceOptions, ModelBinding, ModelBindingOptions, ModelCatalog,
    ModelControlSupport, ModelDescriptor, ModelId, ModelRole, ModelSelection, ModelTarget,
    RoleAssignment, ThinkingSupport, place,
};

use crate::resolution::{lookup_catalog_model, member_index};
use crate::{ModelCapability, ModelDeclarationSite, ModelRequirement, ModelRequirements};

/// One unmet role constraint. The Engine combines these with Pack failures before Lua starts.
#[derive(Clone, Debug)]
pub struct ModelGap {
    /// Declared job or implicit default.
    pub role: ModelRole,
    /// Declaration that imposed the constraint, or `None` for the implicit default.
    pub site: Option<ModelDeclarationSite>,
    /// Specific mismatch for the startup report.
    pub reason: String,
}

impl ModelGap {
    fn refusal(&self) -> Error {
        let mut error = Error::from_text(
            ErrorCode::RequirementsUnmet,
            format!("role '{}': {}", self.role, self.reason),
        );
        error
            .facts
            .insert(ErrorFact::Reason, "model_requirements".into());
        if let Some(site) = &self.site {
            error = place(error, site.file(), site.line());
        }
        error
    }
}

/// Edits for one selection. Omitted limits and temperature survive a reasoning reset.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ModelChanges {
    /// Overrides for this handle. A reasoning choice replaces the entire reasoning group.
    pub options: ModelBindingOptions,
    /// Restore the operator's reasoning defaults. Conflicts with explicit thinking,
    /// effort or thinking budget, but can accompany a new output limit.
    pub reset_thinking: bool,
}

/// Explains why startup failed. Fix invalid choices before reviewing role requirements.
#[derive(Debug)]
pub enum ModelSetupError {
    /// The first missing deployment or invalid assignment, indexed for a list.
    Selection(Error),
    /// All unmet role requirements in role order, ready to combine with Pack failures.
    Requirements(Vec<ModelGap>),
}

/// One checked set of local role bindings. Discovery and dispatch belong to the caller.
#[derive(Debug)]
pub struct ModelSnapshot {
    catalog: ModelCatalog,
    requirements: ModelRequirements,
    bindings: BTreeMap<ModelRole, Vec<ModelBinding>>,
}

impl ModelSnapshot {
    /// Checks supplied choices and binds the roles for a fresh prompt.
    ///
    /// # Errors
    /// Returns the first invalid selection or the ordered role failures.
    /// Correct the choices and retry with the same catalog. A failed check
    /// never returns a partial list.
    ///
    /// # Examples
    /// ```text
    /// let models = ModelSnapshot::prepare(&catalog, &choices, prompt.model_requirements())?;
    /// ```
    pub fn prepare(
        catalog: &ModelCatalog,
        choices: &ModelSelection,
        needs: &ModelRequirements,
    ) -> Result<Self, ModelSetupError> {
        Self::build(catalog, choices, needs, true)
    }

    fn build(
        catalog: &ModelCatalog,
        selection: &ModelSelection,
        requirements: &ModelRequirements,
        startup: bool,
    ) -> Result<Self, ModelSetupError> {
        requirements
            .check_selection(catalog, selection)
            .map_err(ModelSetupError::Selection)?;
        let mut gaps = Vec::new();
        let mut bindings = BTreeMap::new();
        let declared = requirements.iter().map(|(role, req)| (role, Some(req)));
        let default = ModelRole::default_role();
        let implicit = (!requirements.contains(ModelRole::DEFAULT)).then_some((&default, None));
        for (role, req) in declared.chain(implicit) {
            // Every valid name has a slot, even when the role is unbound.
            let assigned = bindings.entry(role.clone()).or_insert_with(Vec::new);
            let multiple = req.is_some_and(ModelRequirement::multiple);
            let supplied = selection.roles.get(role);
            if let (Some(req), Some(value)) = (req, supplied)
                && multiple != matches!(value, RoleAssignment::List(_))
            {
                gaps.push(ModelGap {
                    role: role.clone(),
                    site: Some(req.locations()[0].clone()),
                    reason: if multiple {
                        "requires a list, got a scalar".into()
                    } else {
                        "requires a scalar, got a list".into()
                    },
                });
                continue;
            }
            let members = match supplied {
                Some(RoleAssignment::List(members)) => members.as_slice(),
                _ => &[],
            };
            if let Some(req) = req.filter(|r| r.multiple())
                && let Some((site, reason)) = req.count_gap(members.len())
            {
                let actual = if supplied.is_none() {
                    "omitted (0)".to_owned()
                } else {
                    members.len().to_string()
                };
                gaps.push(ModelGap {
                    role: role.clone(),
                    site: Some(site.clone()),
                    reason: format!("{reason}, got {actual}"),
                });
            }
            assigned.reserve_exact(members.len());
            let mut append = |target, id: &ModelId, options: Option<&ModelBindingOptions>| {
                let info = lookup_catalog_model(catalog, id, Some(role))
                    .map_err(ModelSetupError::Selection)?;
                let binding = ModelBinding::new(
                    target,
                    info.description(),
                    id.clone(),
                    ModelBindingOptions::new(),
                    info.context(),
                )
                .with_catalog_info(info.clone())
                .with_required_thinking(req.and_then(ModelRequirement::thinking))
                .with_minimum_context(req.and_then(ModelRequirement::min_context))
                .with_binding_options(options.cloned().unwrap_or_default());
                if startup || multiple {
                    check_binding(role, req, &binding, info, &mut gaps);
                }
                assigned.push(binding);
                Ok::<_, ModelSetupError>(())
            };
            if multiple {
                for (offset, member) in members.iter().enumerate() {
                    let target = ModelTarget::RoleMember {
                        role: role.clone(),
                        index: member_index(role, offset).map_err(ModelSetupError::Selection)?,
                        id: member.id.clone(),
                    };
                    append(target, &member.id, Some(&member.options))?;
                }
            } else if let Some((id, options)) = requirements.assignment(selection, role) {
                append(ModelTarget::role(role.clone()), id, options)?;
            } else if startup && let Some(req) = req {
                gaps.push(ModelGap {
                    role: role.clone(),
                    site: Some(req.locations()[0].clone()),
                    reason: req.fallback().map_or_else(
                        || "no model assigned".to_owned(),
                        |fallback| {
                            format!("no model assigned (fallback '{fallback}' is also unbound)")
                        },
                    ),
                });
            }
        }
        if !gaps.is_empty() {
            gaps.sort_by(|a, b| a.role.cmp(&b.role));
            return Err(ModelSetupError::Requirements(gaps));
        }
        Ok(Self {
            catalog: catalog.clone(),
            requirements: requirements.clone(),
            bindings,
        })
    }

    /// Stages a replacement and returns one binding per active chain in input order.
    ///
    /// A missing selection takes the new default, anonymous if unassigned.
    /// Check every list member and active list pin now, but defer scalar
    /// capability checks until use. Only install the two results together.
    ///
    /// # Errors
    /// Rejects invalid choices, shape or count mismatches and incompatible lists
    /// or active pins. Correct the inputs and retry with the original selections.
    ///
    /// # Examples
    /// ```text
    /// let (next, updates) = ModelSnapshot::replace_all(&catalog, &choices, needs, &active)?;
    /// ```
    pub fn replace_all(
        catalog: &ModelCatalog,
        choices: &ModelSelection,
        needs: &ModelRequirements,
        active: &[Option<ModelBinding>],
    ) -> Result<(Self, Vec<ModelBinding>), Error> {
        let next =
            Self::build(catalog, choices, needs, false).map_err(|failure| match failure {
                ModelSetupError::Selection(error) => error,
                ModelSetupError::Requirements(gaps) => gaps[0].refusal(),
            })?;
        let mut updated = Vec::with_capacity(active.len());
        for current in active {
            updated.push(match current {
                None => next.default_binding(),
                Some(binding) if matches!(binding.target(), ModelTarget::RoleMember { .. }) => {
                    next.rebind(binding)?
                }
                Some(binding) => next.reconstruct(binding),
            });
        }
        Ok((next, updated))
    }

    /// Returns the ordered discovery results.
    #[must_use]
    pub fn catalog(&self) -> &ModelCatalog {
        &self.catalog
    }

    /// Seeds the root and an executed prompt. Returns `None` for an unassigned default.
    #[must_use]
    pub fn assigned_default(&self) -> Option<ModelBinding> {
        self.bindings.get(ModelRole::DEFAULT)?.first().cloned()
    }

    /// Returns the active role or an anonymous default after an empty replacement.
    #[must_use]
    pub fn default_binding(&self) -> ModelBinding {
        self.assigned_default()
            .unwrap_or_else(|| anonymous(&ModelRole::default_role(), &self.requirements))
    }

    fn only_member(&self, name: &str) -> Result<&ModelBinding, Error> {
        match self.get_all(name)? {
            [] => Err(Error::phrased(ErrorCode::ModelRequired)),
            [one] => Ok(one),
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
        if let Some(bindings) = self.bindings.get(name) {
            return Ok(bindings);
        }
        let valid = self.requirements.valid_role_names().join(", ");
        Err(Error::setup(
            "invalid_value",
            format!("unknown model role `{name}` (valid roles for this prompt: {valid})"),
        ))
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
            ModelTarget::RoleMember { role, id, index } => Ok((
                lookup_catalog_model(&self.catalog, id, Some(role))
                    .map_err(|error| self.requirements.member_error(role, *index, error))?,
                base.binding_options().clone(),
            )),
            ModelTarget::Catalog { id } => Ok((
                lookup_catalog_model(&self.catalog, id, None)?,
                base.binding_options().clone(),
            )),
            _ => Err(Error::phrased(ErrorCode::ModelRequired)),
        }
    }

    // Scalar suitability is checked on use, not when installing a new catalog.
    fn reconstruct(&self, base: &ModelBinding) -> ModelBinding {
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

    /// Starts fresh from a role's only assignment and applies the supplied changes.
    ///
    /// # Errors
    /// Rejects unknown, empty or ambiguous roles and incompatible settings.
    /// Use [`Self::get_all`] for a list or [`Self::edit`] to change a saved handle.
    ///
    /// # Examples
    /// ```text
    /// let judge = models.select("judge", ModelChanges::default())?;
    /// ```
    pub fn select(&self, name: &str, changes: ModelChanges) -> Result<ModelBinding, Error> {
        let binding = self.only_member(name)?;
        self.edit(binding, changes)
    }

    /// Changes a saved handle while preserving its origin and omitted settings.
    /// Apply edits first so a reset can repair an obsolete reasoning choice.
    ///
    /// # Errors
    /// Returns a lookup, requirement or settings error. Correct the changes
    /// and retry with the original handle.
    ///
    /// # Examples
    /// ```text
    /// let reset = models.edit(&judge, ModelChanges {
    ///     reset_thinking: true,
    ///     ..ModelChanges::default()
    /// })?;
    /// ```
    pub fn edit(&self, saved: &ModelBinding, changes: ModelChanges) -> Result<ModelBinding, Error> {
        let (info, opts) = self.resolve(saved)?;
        let selected = rebuild_binding(saved, Some(info.clone()), opts)
            .configure(changes.options, changes.reset_thinking)?;
        self.checked(&selected, info)
    }

    /// Checks a saved handle without edits. Scalars follow reassignment.
    /// A list member keeps its deployment, settings and original one-based
    /// number, even after reordering or removal from the list.
    ///
    /// # Errors
    /// If the pinned deployment disappeared from the catalog or is no longer
    /// compatible, select a fresh handle before dispatch.
    pub fn rebind(&self, base: &ModelBinding) -> Result<ModelBinding, Error> {
        let (info, opts) = self.resolve(base)?;
        self.checked(&base.clone().with_binding_options(opts), info)
    }

    fn checked(&self, base: &ModelBinding, info: &ModelDescriptor) -> Result<ModelBinding, Error> {
        let bound = base.rebind(info.clone())?;
        let role = match bound.target() {
            ModelTarget::Role { role } | ModelTarget::RoleMember { role, .. } => Some(role),
            _ => None,
        };
        if let Some(role) = role
            && let Some(req) = self.requirements.get(role.as_str())
        {
            check_capabilities(role, req, &bound, info, None).map_err(|gap| gap.refusal())?;
        } else {
            info.validate_available()?;
        }
        Ok(bound)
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

fn check_binding(
    role: &ModelRole,
    req: Option<&ModelRequirement>,
    bound: &ModelBinding,
    info: &ModelDescriptor,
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
    let role_settings = thinking.map(|_| {
        settings
            .clone()
            .with_binding_options(ModelBindingOptions::new())
            .effective_options(false)
    });
    if let (Some(on), Some(Err(error))) = (thinking, &role_settings) {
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
        return;
    }

    let effective = role_settings
        .filter(|_| settings.binding_options().is_empty())
        .unwrap_or_else(|| settings.effective_options(false));
    match effective {
        Err(error) => gap(&req.locations()[0], format_args!("{error}")),
        Ok(options) => {
            if let Err(gap) = check_capabilities(role, req, &settings, info, Some(&options)) {
                gaps.push(gap);
            }
        }
    }
}

// Check the role's possibilities, not a particular turn. Lua may replace the
// reasoning group before offering tools, but cannot repair invalid defaults.
fn check_capabilities(
    role: &ModelRole,
    req: &ModelRequirement,
    bound: &ModelBinding,
    info: &ModelDescriptor,
    effective: Option<&InferenceOptions>,
) -> Result<(), ModelGap> {
    let gap = |site: &ModelDeclarationSite, error: Error| {
        let label = if req.multiple() {
            format!("{}: ", bound.alias())
        } else {
            String::new()
        };
        ModelGap {
            role: role.clone(),
            site: Some(site.clone()),
            reason: format!("{label}{site}: {}", error.message),
        }
    };
    // Refusal priority is independent of the inspection order.
    if let Some(site) = req.capability_site(ModelCapability::TextOutput) {
        info.validate_chat().map_err(|e| gap(site, e))?;
    } else {
        info.validate_available()
            .map_err(|e| gap(&req.locations()[0], e))?;
    }
    if let Some(site) = req.capability_site(ModelCapability::ImageOutput) {
        info.validate_image_output().map_err(|e| gap(site, e))?;
    }
    let image_input = req.capability_site(ModelCapability::ImageInput);
    if let Some(site) = image_input {
        info.validate_image_input().map_err(|e| gap(site, e))?;
    }
    if let Some(tools) = req.capability_site(ModelCapability::Tools) {
        check_role_tools(req, bound, info, effective).map_err(|e| gap(tools, e))?;
        if let Some(images) = image_input {
            info.validate_tools_with_image_input()
                .map_err(|mut error| {
                    if images != tools {
                        error.message =
                            format!("{}; image input required at {images}", error.message);
                    }
                    gap(tools, error)
                })?;
        }
    }
    Ok(())
}

fn check_role_tools(
    req: &ModelRequirement,
    bound: &ModelBinding,
    info: &ModelDescriptor,
    effective: Option<&InferenceOptions>,
) -> Result<(), Error> {
    let support = match effective {
        Some(options) => info.validate_tools(options),
        None => bound.effective_options(true).map(|_| ()),
    };
    let Err(mut error) = support else {
        return Ok(());
    };
    if info.controls.tools != ModelControlSupport::WithoutThinking {
        return Err(error);
    }
    if req.thinking() == Some(true) {
        if let Some(site) = req.thinking_site() {
            error.message = format!("{}; thinking required at {site}", error.message);
        }
    } else if info.thinking() == Some(ThinkingSupport::Always) {
        error
            .message
            .push_str("; this model always enables thinking");
    } else if info.thinking() == Some(ThinkingSupport::Switchable) {
        let off = ModelBindingOptions::new().with_thinking(Some(false));
        bound.configure(off, false)?.effective_options(true)?;
        return Ok(());
    }
    Err(error)
}
