//! Resolves active role bindings and saved catalog pins at a checkpoint.

use std::{collections::BTreeMap, ops::Range, sync::Arc};

use runvil_types::{
    Error, ErrorCode, ErrorFact, ModelBinding, ModelBindingOptions, ModelBindings, ModelCatalog,
    ModelControlSupport, ModelDescriptor, ModelId, ModelRole, ModelSelection, ModelTarget,
    RoleAssignment, ThinkingSupport, place,
};

use crate::resolution::member_index;
use crate::{ModelDeclarationSite, ModelRequirement, ModelRequirements, lookup_catalog_model};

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
        let mut bindings = ModelBindings::default();
        let mut ranges = BTreeMap::new();
        let declared = requirements.iter().map(|(role, req)| (role, Some(req)));
        let default = ModelRole::default_role();
        let implicit = (!requirements.contains(ModelRole::DEFAULT)).then_some((&default, None));
        for (role, req) in declared.chain(implicit) {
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
            let start = bindings.bindings().len();
            let mut append = |target, id: &ModelId, options: Option<&ModelBindingOptions>| {
                // Selection errors take priority over requirement gaps. During
                // replay even a missing live deployment must wait for handoff.
                let Some(info) = catalog.get(id) else {
                    return;
                };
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
                    check_binding(role, req, &binding, &mut gaps);
                }
                bindings.push(binding);
            };
            if multiple {
                for (offset, member) in members.iter().enumerate() {
                    let Ok(index) = member_index(role, offset) else {
                        break;
                    };
                    let target = ModelTarget::RoleMember {
                        role: role.clone(),
                        index,
                        id: member.id.clone(),
                    };
                    append(target, &member.id, Some(&member.options));
                }
            } else if let Some((id, options)) = requirements.assignment(&selection, role) {
                append(ModelTarget::role(role.clone()), id, options);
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
            ranges.insert(role.clone(), start..bindings.bindings().len());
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
            return Err(gap.refusal());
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

    /// Returns the ordered role bindings at this checkpoint.
    #[must_use]
    pub fn bindings(&self) -> &Arc<ModelBindings> {
        &self.bindings
    }

    /// Lists startup gaps in role order, checking prompt constraints before caller options.
    #[must_use]
    pub fn gaps(&self) -> &[ModelGap] {
        &self.gaps
    }

    /// Starts a prompt on the active default, leaving an unassigned role unbound.
    #[must_use]
    pub fn assigned_default(&self) -> Option<ModelBinding> {
        self.bindings.binding(ModelRole::DEFAULT).cloned()
    }

    /// Returns the active role or an anonymous default after an empty replacement.
    #[must_use]
    pub fn default_binding(&self) -> ModelBinding {
        self.assigned_default()
            .unwrap_or_else(|| anonymous(&ModelRole::default_role(), &self.requirements))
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

    /// Applies resets and overrides before checking the resulting selection.
    ///
    /// # Errors
    /// Returns a lookup, requirement or settings error without changing the saved handle.
    pub fn configure(
        &self,
        base: &ModelBinding,
        changes: ModelBindingOptions,
        reset_thinking: bool,
    ) -> Result<ModelBinding, Error> {
        let (info, opts) = self.resolve(base)?;
        let selected =
            rebuild_binding(base, Some(info.clone()), opts).configure(changes, reset_thinking)?;
        self.checked(&selected, info)
    }

    /// Checks a saved handle against the current assignment or exact catalog pin.
    ///
    /// # Errors
    /// Returns a missing model or incompatible requirements or settings error before dispatch.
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
            check_capabilities(role, req, &bound, info).map_err(|gap| gap.refusal())?;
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

    if !role_thinking_failed {
        if let Err(error) = settings.effective_options(false) {
            gap(&req.locations()[0], format_args!("{error}"));
        } else if let Err(gap) = check_capabilities(role, req, &settings, &info) {
            gaps.push(gap);
        }
    }
}

fn location(site: &ModelDeclarationSite) -> String {
    match site.line() {
        Some(line) => format!("{}:{line}", site.file()),
        None => site.file().to_owned(),
    }
}

// Check the role's possibilities, not a particular turn. Lua may replace the
// reasoning group before offering tools, but cannot repair invalid defaults.
fn check_capabilities(
    role: &ModelRole,
    req: &ModelRequirement,
    bound: &ModelBinding,
    info: &ModelDescriptor,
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
            reason: format!("{label}{}: {}", location(site), error.message),
        }
    };
    if let Some(site) = req.text_output_site() {
        info.validate_chat().map_err(|e| gap(site, e))?;
        info.validate_text_output().map_err(|e| gap(site, e))?;
    } else {
        info.validate_available()
            .map_err(|e| gap(&req.locations()[0], e))?;
    }
    if let Some(site) = req.image_output_site() {
        info.validate_image_output().map_err(|e| gap(site, e))?;
    }
    if let Some(site) = req.image_input_site() {
        info.validate_image_input().map_err(|e| gap(site, e))?;
    }
    if let Some(tools) = req.tools_site() {
        check_role_tools(req, bound, info).map_err(|e| gap(tools, e))?;
        if let Some(images) = req.image_input_site() {
            info.validate_tools_with_image_input()
                .map_err(|mut error| {
                    if images != tools {
                        error.message = format!(
                            "{}; image input required at {}",
                            error.message,
                            location(images)
                        );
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
) -> Result<(), Error> {
    let Err(mut error) = bound.effective_options(true) else {
        return Ok(());
    };
    if info.controls.tools != ModelControlSupport::WithoutThinking {
        return Err(error);
    }
    if req.thinking() == Some(true) {
        if let Some(site) = req.thinking_site() {
            error.message = format!("{}; thinking required at {}", error.message, location(site));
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
