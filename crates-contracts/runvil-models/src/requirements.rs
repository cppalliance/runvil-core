//! Merges declarations in caller order and checks the resulting fallback graph.

use std::collections::{BTreeMap, btree_map};
use std::fmt;
use std::num::NonZeroU32;
use std::sync::Arc;

use runvil_types::ModelRole;

/// The file and optional line that imposed a constraint. Use it to point to
/// the declaration, not the later call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelDeclarationSite {
    file: String,
    line: Option<NonZeroU32>,
}

impl ModelDeclarationSite {
    /// Returns the lookup name of the prompt declaring this role.
    #[must_use]
    pub fn file(&self) -> &str {
        &self.file
    }

    /// Returns the 1-based line number of the role declaration, when known.
    #[must_use]
    pub fn line(&self) -> Option<NonZeroU32> {
        self.line
    }
}

impl fmt::Display for ModelDeclarationSite {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.file)?;
        if let Some(line) = self.line {
            write!(f, ":{line}")?;
        }
        Ok(())
    }
}

/// A positive ability a role needs after merging prompts. It describes the job,
/// not the model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelCapability {
    /// Produces text in chat.
    TextOutput,
    /// Calls tools.
    Tools,
    /// Reads images.
    ImageInput,
    /// Produces images.
    ImageOutput,
}

/// Everything one role needs across the linked prompts. Use it to explain a
/// choice, not to store the chosen deployment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelRequirement {
    list: Option<ListBounds>,
    description: Option<String>,
    min_context: Option<NonZeroU32>,
    min_context_site: Option<ModelDeclarationSite>,
    thinking: Option<bool>,
    thinking_site: Option<ModelDeclarationSite>,
    fallback: Option<ModelRole>,
    capabilities: CapabilitySites,
    locations: Vec<ModelDeclarationSite>,
}

// First declaration index for each required ability. The role owns the
// locations, so repeated requirements need no extra file names.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct CapabilitySites {
    text_output: Option<usize>,
    tools: Option<usize>,
    image_input: Option<usize>,
    image_output: Option<usize>,
}

impl CapabilitySites {
    fn include(&mut self, requires: &[CapabilityDirective], index: usize) {
        use CapabilityDirective::{ImageInput, ImageOutput, OptionalText, OptionalTools};

        // Relaxations affect only this declaration, never an earlier one.
        if !requires.contains(&OptionalText) {
            self.text_output.get_or_insert(index);
            if !requires.contains(&OptionalTools) {
                self.tools.get_or_insert(index);
            }
        }
        if requires.contains(&ImageInput) {
            self.image_input.get_or_insert(index);
        }
        if requires.contains(&ImageOutput) {
            self.image_output.get_or_insert(index);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ListBounds {
    min: (u32, ModelDeclarationSite),
    max: Option<(u32, ModelDeclarationSite)>,
}

impl ListBounds {
    fn intersect(&mut self, next: Self) -> Result<(), DeclarationIssue> {
        if next.min.0 > self.min.0 {
            self.min = next.min;
        }
        if let Some(max) = next.max
            && self.max.as_ref().is_none_or(|old| max.0 < old.0)
        {
            self.max = Some(max);
        }
        if let Some(max) = &self.max
            && self.min.0 > max.0
        {
            return Err(DeclarationIssue::Disjoint {
                min: self.min.clone(),
                max: max.clone(),
            });
        }
        Ok(())
    }
}

impl ModelRequirement {
    /// Pairs each required ability with the first declaration that imposed it.
    ///
    /// Includes defaults in text, tools, image input, image output order.
    /// The iterator can be empty. When tools and image input come from different
    /// prompts, the model must still support them together.
    ///
    /// # Examples
    /// ```text
    /// for (ability, site) in reviewer.capabilities() {
    ///     println!("{ability:?} required at {site}");
    /// }
    /// ```
    pub fn capabilities(&self) -> impl Iterator<Item = (ModelCapability, &ModelDeclarationSite)> {
        use ModelCapability::{ImageInput, ImageOutput, TextOutput, Tools};

        [TextOutput, Tools, ImageInput, ImageOutput]
            .into_iter()
            .filter_map(|ability| self.capability_site(ability).map(|site| (ability, site)))
    }

    pub(crate) fn capability_site(
        &self,
        ability: ModelCapability,
    ) -> Option<&ModelDeclarationSite> {
        let index = match ability {
            ModelCapability::TextOutput => self.capabilities.text_output,
            ModelCapability::Tools => self.capabilities.tools,
            ModelCapability::ImageInput => self.capabilities.image_input,
            ModelCapability::ImageOutput => self.capabilities.image_output,
        }?;
        self.locations.get(index)
    }

    /// Returns whether the role accepts an ordered list instead of a scalar.
    #[must_use]
    pub fn multiple(&self) -> bool {
        self.list.is_some()
    }

    /// Returns the largest list minimum, including each omitted minimum of one.
    /// Scalar roles return `None`.
    #[must_use]
    pub fn min(&self) -> Option<u32> {
        self.list.as_ref().map(|bounds| bounds.min.0)
    }

    /// Returns the smallest list maximum, or `None` for unbounded lists and scalars.
    #[must_use]
    pub fn max(&self) -> Option<u32> {
        self.list.as_ref()?.max.as_ref().map(|max| max.0)
    }

    pub(crate) fn count_gap(&self, count: usize) -> Option<(&ModelDeclarationSite, String)> {
        let bounds = self.list.as_ref()?;
        if count < bounds.min.0 as usize {
            return Some((
                &bounds.min.1,
                format!("requires at least {} members", bounds.min.0),
            ));
        }
        if let Some((max, site)) = &bounds.max
            && count > *max as usize
        {
            return Some((site, format!("requires at most {max} members")));
        }
        None
    }

    /// Returns the human-facing summary for this role (from the entry prompt
    /// when present, otherwise the first linked prompt in lookup-name order
    /// that provides one), or `None` when omitted everywhere.
    #[must_use]
    pub fn description(&self) -> Option<&str> {
        self.description.as_deref()
    }

    /// Returns the largest `min_context` required by any prompt in the graph,
    /// or `None` when no prompt sets a context minimum for this role.
    #[must_use]
    pub fn min_context(&self) -> Option<NonZeroU32> {
        self.min_context
    }

    /// Returns the first prompt location that imposed [`Self::min_context`].
    #[must_use]
    pub fn min_context_site(&self) -> Option<&ModelDeclarationSite> {
        self.min_context_site.as_ref()
    }

    /// Returns the merged `thinking` constraint for this role, or `None` when
    /// no prompt constrains thinking.
    #[must_use]
    pub fn thinking(&self) -> Option<bool> {
        self.thinking
    }

    /// Returns the first prompt location that imposed [`Self::thinking`].
    #[must_use]
    pub fn thinking_site(&self) -> Option<&ModelDeclarationSite> {
        self.thinking_site.as_ref()
    }

    /// Returns the agreed scalar fallback role, or `None` when unbound calls
    /// must not fall back.
    #[must_use]
    pub fn fallback(&self) -> Option<&ModelRole> {
        self.fallback.as_ref()
    }

    /// Returns every prompt file and line declaring this role, ordered with
    /// the root prompt first followed by linked prompts in lookup-name order.
    #[must_use]
    pub fn locations(&self) -> &[ModelDeclarationSite] {
        &self.locations
    }
}

/// The roles declared across a linked prompt graph. Share these rules, never
/// a run's choices.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ModelRequirements {
    roles: Arc<BTreeMap<ModelRole, ModelRequirement>>,
}

impl ModelRequirements {
    /// Returns the merged [`ModelRequirement`] for `role`, or `None` when no
    /// prompt in the graph declares it.
    #[must_use]
    pub fn get(&self, role: &str) -> Option<&ModelRequirement> {
        self.roles.get(role)
    }

    /// Returns `true` when any prompt in the graph declares `role`.
    #[must_use]
    pub fn contains(&self, role: &str) -> bool {
        self.roles.contains_key(role)
    }

    /// Returns `true` when no prompt in the graph declares any model role.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.roles.is_empty()
    }

    /// Returns the number of distinct model roles declared across the graph.
    #[must_use]
    pub fn len(&self) -> usize {
        self.roles.len()
    }

    /// Iterates over every `(role, requirement)` pair in lexicographic order.
    pub fn iter(&self) -> btree_map::Iter<'_, ModelRole, ModelRequirement> {
        self.roles.iter()
    }

    /// Returns every valid role name accepted by runtime lookups and per-run
    /// overrides: `"default"` plus every declared role, sorted and deduplicated.
    #[must_use]
    pub fn valid_role_names(&self) -> Vec<&str> {
        let mut names = Vec::with_capacity(self.roles.len() + 1);
        let mut inserted_default = false;
        for role in self.roles.keys() {
            let name = role.as_str();
            if !inserted_default && name >= ModelRole::DEFAULT {
                if name != ModelRole::DEFAULT {
                    names.push(ModelRole::DEFAULT);
                }
                inserted_default = true;
            }
            names.push(name);
        }
        if !inserted_default {
            names.push(ModelRole::DEFAULT);
        }
        names
    }
}

impl<'a> IntoIterator for &'a ModelRequirements {
    type Item = (&'a ModelRole, &'a ModelRequirement);
    type IntoIter = btree_map::Iter<'a, ModelRole, ModelRequirement>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

/// One author's change to the defaults for this declaration. It cannot cancel
/// a need from another file.
///
/// # Examples
/// ```text
/// let requires = [CapabilityDirective::ImageInput, CapabilityDirective::OptionalTools];
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapabilityDirective {
    /// Requires reading images.
    ImageInput,
    /// Requires producing images.
    ImageOutput,
    /// Makes tool calls optional.
    OptionalTools,
    /// Makes both text output and tool calls optional.
    OptionalText,
}

/// One prompt's requirements for a role, with its source. Merge declarations
/// before choosing a model.
#[derive(Debug)]
pub struct Declaration<'a> {
    /// Adjusts this declaration's defaults before merging with other prompts.
    pub requires: &'a [CapabilityDirective],
    /// Whether the caller supplies an ordered list.
    pub multiple: bool,
    /// Explicit list minimum before defaulting.
    pub min: Option<u32>,
    /// Explicit list maximum.
    pub max: Option<u32>,
    /// Lookup name of the declaring file.
    pub file: &'a str,
    /// One-based declaration line when available.
    pub line: Option<NonZeroU32>,
    /// Declared job.
    pub role: &'a ModelRole,
    /// Human-facing job description.
    pub description: Option<&'a str>,
    /// Minimum context window in tokens.
    pub min_context: Option<NonZeroU32>,
    /// Required thinking mode.
    pub thinking: Option<bool>,
    /// Job to consult when unassigned.
    pub fallback: Option<&'a ModelRole>,
}

/// Identifies a violation within a single declaration.
#[derive(Debug)]
pub enum InvalidDeclaration {
    /// The default must be scalar.
    DefaultList,
    /// Only lists accept bounds.
    ScalarBounds,
    /// The effective minimum exceeds the explicit maximum.
    ReversedBounds(u32, u32),
    /// Lists cannot delegate to another role.
    ListFallback,
    /// The default cannot delegate to another role.
    DefaultFallback(ModelRole),
    /// The role points to itself.
    SelfReference,
}

impl Declaration<'_> {
    /// Checks this declaration before the rest of the graph is available.
    ///
    /// # Errors
    /// Returns the local shape, bounds or fallback violation to correct.
    pub fn validate(&self) -> Result<(), InvalidDeclaration> {
        self.checked_min().map(|_| ())
    }

    fn checked_min(&self) -> Result<Option<u32>, InvalidDeclaration> {
        if self.multiple {
            if self.role.is_default() {
                return Err(InvalidDeclaration::DefaultList);
            }
            if self.fallback.is_some() {
                return Err(InvalidDeclaration::ListFallback);
            }
            let min = self.min.unwrap_or(1);
            if let Some(max) = self.max
                && min > max
            {
                return Err(InvalidDeclaration::ReversedBounds(min, max));
            }
            return Ok(Some(min));
        }
        if self.min.is_some() || self.max.is_some() {
            return Err(InvalidDeclaration::ScalarBounds);
        }
        if let Some(target) = self.fallback {
            if self.role.is_default() {
                return Err(InvalidDeclaration::DefaultFallback(target.clone()));
            }
            if target == self.role {
                return Err(InvalidDeclaration::SelfReference);
            }
        }
        Ok(None)
    }
}

/// Identifies an invalid declaration and the related declaration for conflicts.
#[derive(Debug)]
pub struct DeclarationError {
    /// Job whose declaration failed.
    pub role: ModelRole,
    /// Declaration to highlight.
    pub site: ModelDeclarationSite,
    /// Values and locations needed to explain the failure.
    pub issue: DeclarationIssue,
}

/// Describes a disagreement or invalid fallback edge.
#[derive(Debug)]
pub enum DeclarationIssue {
    /// Scalar and list declarations disagree.
    Shape {
        /// First declaration.
        first: ModelDeclarationSite,
        /// Shape of the new declaration.
        multiple: bool,
    },
    /// Two valid list ranges have an empty intersection.
    Disjoint {
        /// Tightest minimum and its source.
        min: (u32, ModelDeclarationSite),
        /// Tightest maximum and its source.
        max: (u32, ModelDeclarationSite),
    },
    /// A scalar fallback names a list and its declaration.
    ListTarget(ModelRole, ModelDeclarationSite),
    /// The new thinking constraint contradicts the first one.
    Thinking {
        /// First explicit constraint.
        first: ModelDeclarationSite,
        /// New value, opposite to the first.
        requested: bool,
    },
    /// Two declarations disagree on the fallback, including omission.
    Fallback {
        /// First declaration.
        first: ModelDeclarationSite,
        /// Original target.
        previous: Option<ModelRole>,
        /// New target.
        requested: Option<ModelRole>,
    },
    /// One declaration violates a local rule.
    Invalid(InvalidDeclaration),
    /// The graph lacks the named target.
    Unknown(ModelRole),
    /// The fallback chain revisits a role, including the closing edge.
    Cycle(Vec<ModelRole>),
}

/// Merges root declarations followed by linked declarations in lookup-name order.
///
/// # Errors
/// Returns the first disagreement, invalid target or cycle. Fix the named
/// declarations before retrying with the complete graph.
pub fn merge_requirements<'a>(
    declarations: impl IntoIterator<Item = Declaration<'a>>,
) -> Result<ModelRequirements, Box<DeclarationError>> {
    let mut roles: BTreeMap<ModelRole, ModelRequirement> = BTreeMap::new();
    for req in declarations {
        let role = req.role;
        let site = ModelDeclarationSite {
            file: req.file.to_owned(),
            line: req.line,
        };
        let failure = |issue| {
            Box::new(DeclarationError {
                role: role.clone(),
                site: site.clone(),
                issue,
            })
        };
        let list = req
            .checked_min()
            .map_err(|reason| failure(DeclarationIssue::Invalid(reason)))?
            .map(|min| ListBounds {
                min: (min, site.clone()),
                max: req.max.map(|max| (max, site.clone())),
            });
        let merged = match roles.entry(role.clone()) {
            btree_map::Entry::Vacant(slot) => slot.insert(ModelRequirement {
                list,
                description: req.description.map(str::to_owned),
                min_context: req.min_context,
                min_context_site: req.min_context.map(|_| site.clone()),
                thinking: req.thinking,
                thinking_site: req.thinking.map(|_| site.clone()),
                fallback: req.fallback.cloned(),
                capabilities: CapabilitySites::default(),
                locations: Vec::new(),
            }),
            btree_map::Entry::Occupied(slot) => {
                let merged = slot.into_mut();
                match (&mut merged.list, list) {
                    (Some(current), Some(next)) => current.intersect(next).map_err(failure)?,
                    (None, None) => {}
                    _ => {
                        return Err(failure(DeclarationIssue::Shape {
                            first: merged.locations[0].clone(),
                            multiple: req.multiple,
                        }));
                    }
                }
                if merged.description.is_none()
                    && let Some(desc) = req.description
                {
                    merged.description = Some(desc.to_owned());
                }
                if let Some(next_ctx) = req.min_context
                    && merged.min_context.is_none_or(|cur| next_ctx > cur)
                {
                    merged.min_context = Some(next_ctx);
                    merged.min_context_site = Some(site.clone());
                }
                if let Some(next_thinking) = req.thinking {
                    if let Some(cur_thinking) = merged.thinking {
                        if cur_thinking != next_thinking {
                            let first = merged
                                .thinking_site
                                .as_ref()
                                .unwrap_or(&merged.locations[0]);

                            return Err(failure(DeclarationIssue::Thinking {
                                first: first.clone(),
                                requested: next_thinking,
                            }));
                        }
                    } else {
                        merged.thinking = Some(next_thinking);
                        merged.thinking_site = Some(site.clone());
                    }
                }
                if merged.fallback.as_ref() != req.fallback {
                    return Err(failure(DeclarationIssue::Fallback {
                        first: merged.locations[0].clone(),
                        previous: merged.fallback.clone(),
                        requested: req.fallback.cloned(),
                    }));
                }
                merged
            }
        };
        merged
            .capabilities
            .include(req.requires, merged.locations.len());
        merged.locations.push(site);
    }

    // Validate every fallback target exists (either `"default"` or a declared role).
    for (role, req) in &roles {
        if let Some(target) = req.fallback()
            && !target.is_default()
        {
            let issue = match roles.get(target) {
                Some(other) if other.multiple() => {
                    DeclarationIssue::ListTarget(target.clone(), other.locations[0].clone())
                }
                Some(_) => continue,
                None => DeclarationIssue::Unknown(target.clone()),
            };
            return Err(Box::new(DeclarationError {
                role: role.clone(),
                site: req.locations[0].clone(),
                issue,
            }));
        }
    }
    // Reject multi-hop fallback cycles across the merged graph.
    for start in roles.keys() {
        let mut chain: Vec<&ModelRole> = vec![start];
        let mut cur = start;
        while let Some(next) = roles.get(cur).and_then(ModelRequirement::fallback) {
            if let Some(pos) = chain.iter().position(|seen| *seen == next) {
                let cycle = chain[pos..]
                    .iter()
                    .copied()
                    .chain(std::iter::once(next))
                    .cloned()
                    .collect();
                return Err(Box::new(DeclarationError {
                    role: start.clone(),
                    site: roles[start].locations[0].clone(),
                    issue: DeclarationIssue::Cycle(cycle),
                }));
            }
            chain.push(next);
            cur = next;
        }
    }

    Ok(ModelRequirements {
        roles: Arc::new(roles),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ModelChanges, ModelSetupError, ModelSnapshot};
    use runvil_types::{
        ModelCatalog, ModelDescriptor, ModelId, ModelRoleMember, ModelSelection, RoleAssignment,
    };

    fn list(role: &ModelRole, min: Option<u32>, max: Option<u32>) -> Declaration<'_> {
        Declaration {
            file: "root",
            line: None,
            role,
            requires: &[],
            multiple: true,
            min,
            max,
            description: None,
            min_context: None,
            thinking: None,
            fallback: None,
        }
    }

    #[test]
    fn each_list_declaration_adds_its_own_defaults_and_keeps_the_first_site() {
        use CapabilityDirective::{ImageInput, ImageOutput, OptionalText, OptionalTools};
        use ModelCapability as Cap;

        let role = ModelRole::new("reviewers").unwrap();
        let visual = || Declaration {
            file: "review.md",
            line: NonZeroU32::new(6),
            requires: &[ImageInput, OptionalTools],
            ..list(&role, None, None)
        };
        let default = || list(&role, None, None);
        for declarations in [[visual(), default()], [default(), visual()]] {
            let merged = merge_requirements(declarations).unwrap();
            let reviewer = merged.get("reviewers").unwrap();
            let first = &reviewer.locations()[0];
            assert_eq!(
                reviewer
                    .capabilities()
                    .map(|(ability, site)| (ability, site.to_string()))
                    .collect::<Vec<_>>(),
                [
                    (Cap::TextOutput, first.to_string()),
                    (Cap::Tools, "root".to_owned()),
                    (Cap::ImageInput, "review.md:6".to_owned()),
                ]
            );
        }
        let merged = merge_requirements([Declaration {
            requires: &[ImageOutput, OptionalText],
            ..default()
        }])
        .unwrap();
        let artist = merged.get("reviewers").unwrap();
        assert!(
            artist
                .capabilities()
                .eq([(Cap::ImageOutput, &artist.locations()[0])])
        );
        let merged = merge_requirements([Declaration {
            requires: &[OptionalText],
            ..default()
        }])
        .unwrap();
        assert_eq!(merged.get("reviewers").unwrap().capabilities().next(), None);
    }

    #[test]
    fn list_defaults_apply_before_intersection_and_keep_tightest_sites() {
        let role = ModelRole::new("clerks").unwrap();
        let reqs =
            merge_requirements([list(&role, Some(0), None), list(&role, None, None)]).unwrap();
        let req = reqs.get("clerks").unwrap();
        assert_eq!(
            (req.multiple(), req.min(), req.max()),
            (true, Some(1), None)
        );
        assert!(list(&role, Some(0), Some(0)).validate().is_ok());
        assert!(matches!(
            list(&role, None, Some(0)).validate(),
            Err(InvalidDeclaration::ReversedBounds(1, 0))
        ));
        let err = merge_requirements([
            list(&role, None, Some(8)),
            Declaration {
                file: "a",
                ..list(&role, None, Some(4))
            },
            Declaration {
                file: "b",
                ..list(&role, Some(5), None)
            },
        ])
        .unwrap_err();
        let DeclarationIssue::Disjoint { min, max } = err.issue else {
            panic!("expected disjoint bounds")
        };
        assert_eq!((min.0, min.1.file(), max.0, max.1.file()), (5, "b", 4, "a"));
    }

    #[test]
    fn lists_and_scalars_must_agree_on_shape_and_fallbacks_are_scalar_only() {
        let role = ModelRole::new("clerks").unwrap();
        let judge = ModelRole::new("judge").unwrap();
        let scalar = || Declaration {
            multiple: false,
            ..list(&role, None, None)
        };
        let reqs = merge_requirements([scalar()]).unwrap();
        let req = reqs.get("clerks").unwrap();
        assert_eq!((req.multiple(), req.min(), req.max()), (false, None, None));
        for (min, max) in [(Some(0), None), (None, Some(1))] {
            let decl = Declaration {
                min,
                max,
                ..scalar()
            };
            assert!(matches!(
                decl.validate(),
                Err(InvalidDeclaration::ScalarBounds)
            ));
        }
        assert!(matches!(
            list(&ModelRole::default_role(), None, None).validate(),
            Err(InvalidDeclaration::DefaultList)
        ));
        let invalid = Declaration {
            fallback: Some(&judge),
            ..list(&role, None, None)
        };
        assert!(matches!(
            invalid.validate(),
            Err(InvalidDeclaration::ListFallback)
        ));
        let err = merge_requirements([scalar(), list(&role, None, None)]).unwrap_err();
        assert!(matches!(
            err.issue,
            DeclarationIssue::Shape { multiple: true, .. }
        ));
        let fallback = Declaration {
            role: &judge,
            fallback: Some(&role),
            ..scalar()
        };
        let err = merge_requirements([fallback, list(&role, None, None)]).unwrap_err();
        assert!(matches!(err.issue, DeclarationIssue::ListTarget(target, _) if target == role));
    }

    #[test]
    fn snapshots_report_the_tightest_bound_and_distinguish_an_omission() {
        let role = ModelRole::new("clerks").unwrap();
        let reqs = merge_requirements([
            list(&role, Some(0), None),
            Declaration {
                file: "lower",
                line: NonZeroU32::new(7),
                ..list(&role, Some(1), None)
            },
            Declaration {
                file: "upper",
                line: NonZeroU32::new(8),
                ..list(&role, Some(0), Some(1))
            },
        ])
        .unwrap();
        let id = ModelId::new("test", "one").unwrap();
        let catalog =
            ModelCatalog::new([ModelDescriptor::new(id.clone(), "One", None, None)]).unwrap();
        let mut selection = ModelSelection::default();
        let Err(ModelSetupError::Requirements(gaps)) =
            ModelSnapshot::prepare(&catalog, &selection, &reqs)
        else {
            panic!("omitting a required list must report its lower bound");
        };
        let gap = &gaps[0];
        assert!(gap.reason.contains("omitted"));
        assert_eq!(gap.site.as_ref().unwrap().file(), "lower");
        selection
            .roles
            .insert(role.clone(), RoleAssignment::List(vec![]));
        let empty = ModelSnapshot::replace_all(&catalog, &selection, &reqs, &[]).unwrap_err();
        assert!(empty.message.contains("got 0"));
        assert_eq!(empty.at.unwrap().start_line.get(), 7);
        let member = ModelRoleMember {
            id,
            options: runvil_types::ModelBindingOptions::new(),
        };
        selection
            .roles
            .insert(role, RoleAssignment::List(vec![member; 2]));
        let full = ModelSnapshot::replace_all(&catalog, &selection, &reqs, &[]).unwrap_err();
        assert!(full.message.contains("got 2"));
        let site = full.at.unwrap();
        assert_eq!((site.file.as_str(), site.start_line.get()), ("upper", 8));
    }

    #[test]
    fn singleton_list_cannot_execute_as_a_scalar() {
        let role = ModelRole::new("writer").unwrap();
        let reqs = merge_requirements([Declaration {
            multiple: false,
            ..list(&role, None, None)
        }])
        .unwrap();
        let id = ModelId::new("test", "one").unwrap();
        let catalog =
            ModelCatalog::new([ModelDescriptor::new(id.clone(), "One", None, None)]).unwrap();
        let member = ModelRoleMember {
            id,
            options: runvil_types::ModelBindingOptions::new(),
        };
        let mut selection = ModelSelection::default();
        selection
            .roles
            .insert(role, RoleAssignment::List(vec![member]));
        let Err(ModelSetupError::Requirements(gaps)) =
            ModelSnapshot::prepare(&catalog, &selection, &reqs)
        else {
            panic!("a singleton list cannot fill a scalar role");
        };
        assert!(gaps[0].reason.contains("requires a scalar"));
        assert!(ModelSnapshot::replace_all(&catalog, &selection, &reqs, &[]).is_err());
    }

    #[test]
    fn scalar_assignment_cannot_execute_a_list_declaration() {
        let role = ModelRole::new("clerks").unwrap();
        let reqs = merge_requirements([list(&role, Some(0), None)]).unwrap();
        let id = ModelId::new("test", "one").unwrap();
        let catalog =
            ModelCatalog::new([ModelDescriptor::new(id.clone(), "One", None, None)]).unwrap();
        let mut selection = ModelSelection::default();
        selection.roles.insert(
            role,
            RoleAssignment::Scalar(ModelRoleMember {
                id,
                options: runvil_types::ModelBindingOptions::new(),
            }),
        );
        let Err(ModelSetupError::Requirements(gaps)) =
            ModelSnapshot::prepare(&catalog, &selection, &reqs)
        else {
            panic!("a scalar cannot fill a list role");
        };
        assert!(gaps[0].reason.contains("requires a list"));
        assert!(ModelSnapshot::replace_all(&catalog, &selection, &reqs, &[]).is_err());
    }

    #[test]
    fn missing_first_clerk_never_becomes_a_singleton_and_retry_keeps_both_members() {
        let role = ModelRole::new("clerks").unwrap();
        let needs = merge_requirements([Declaration {
            file: "review.md",
            line: NonZeroU32::new(7),
            ..list(&role, None, None)
        }])
        .unwrap();
        let member = |name: &str| ModelRoleMember {
            id: ModelId::new("lab", name).unwrap(),
            options: runvil_types::ModelBindingOptions::new(),
        };
        let good = member("good");
        let catalog =
            ModelCatalog::new([ModelDescriptor::new(good.id.clone(), "Good", None, None)]).unwrap();
        let mut choices = ModelSelection::default();
        choices.roles.insert(
            role.clone(),
            RoleAssignment::List(vec![member("missing"), good.clone()]),
        );
        let Err(ModelSetupError::Selection(error)) =
            ModelSnapshot::prepare(&catalog, &choices, &needs)
        else {
            panic!("the invalid first member must prevent startup");
        };
        assert!(error.message.contains("clerks[1]"));
        let site = error.at.unwrap();
        assert_eq!(
            (site.file.as_str(), site.start_line.get()),
            ("review.md", 7)
        );
        choices
            .roles
            .insert(role, RoleAssignment::List(vec![good; 2]));
        let models = ModelSnapshot::prepare(&catalog, &choices, &needs).unwrap();
        assert_eq!(models.get_all("clerks").unwrap().len(), 2);
        assert!(models.select("clerks", ModelChanges::default()).is_err());
    }
}
