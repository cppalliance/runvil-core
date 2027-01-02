//! Merges declarations in caller order and checks the resulting fallback graph.

use runvil_types::ModelRole;
use std::collections::{BTreeMap, btree_map};
use std::num::NonZeroU32;

/// One prompt file and line declaring a model role under `models:`.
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

/// Merged graph-wide requirements for one declared model role.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelRequirement {
    description: Option<String>,
    min_context: Option<NonZeroU32>,
    min_context_site: Option<ModelDeclarationSite>,
    thinking: Option<bool>,
    thinking_site: Option<ModelDeclarationSite>,
    fallback: Option<ModelRole>,
    locations: Vec<ModelDeclarationSite>,
}

impl ModelRequirement {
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

/// Graph-wide model requirements merged across the entry prompt and every
/// reachable linked prompt.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ModelRequirements {
    roles: BTreeMap<ModelRole, ModelRequirement>,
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

    /// Returns the declared fallback role for `role`, when one is declared.
    #[must_use]
    pub fn fallback_of(&self, role: &ModelRole) -> Option<&ModelRole> {
        self.roles.get(role).and_then(ModelRequirement::fallback)
    }

    /// Iterates over every `(role, requirement)` pair in lexicographic order.
    pub fn iter(&self) -> btree_map::Iter<'_, ModelRole, ModelRequirement> {
        self.roles.iter()
    }

    /// Iterates over every declared [`ModelRole`] in lexicographic order.
    pub fn roles(&self) -> btree_map::Keys<'_, ModelRole, ModelRequirement> {
        self.roles.keys()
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

/// Supplies one decoded declaration and its source coordinates.
#[derive(Debug)]
pub struct Declaration<'a> {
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

/// Identifies why a single fallback declaration is invalid.
#[derive(Debug, Clone, Copy)]
pub enum InvalidFallback {
    /// The default cannot delegate to another role.
    Default,
    /// The role points to itself.
    SelfReference,
}

/// Checks a fallback before other files are available.
///
/// # Errors
/// Rejects a self-reference or a fallback on the default.
pub fn validate_fallback(role: &ModelRole, target: &ModelRole) -> Result<(), InvalidFallback> {
    if role.is_default() {
        return Err(InvalidFallback::Default);
    }
    if target == role {
        return Err(InvalidFallback::SelfReference);
    }
    Ok(())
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
    Invalid(InvalidFallback, ModelRole),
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
        if let Some(target) = req.fallback {
            validate_fallback(role, target)
                .map_err(|reason| failure(DeclarationIssue::Invalid(reason, target.clone())))?;
        }
        match roles.entry(role.clone()) {
            btree_map::Entry::Vacant(slot) => {
                slot.insert(ModelRequirement {
                    description: req.description.map(str::to_owned),
                    min_context: req.min_context,
                    min_context_site: req.min_context.map(|_| site.clone()),
                    thinking: req.thinking,
                    thinking_site: req.thinking.map(|_| site.clone()),
                    fallback: req.fallback.cloned(),
                    locations: vec![site],
                });
            }
            btree_map::Entry::Occupied(mut slot) => {
                let merged = slot.get_mut();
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
                merged.locations.push(site);
            }
        }
    }

    // Validate every fallback target exists (either `"default"` or a declared role).
    for (role, req) in &roles {
        if let Some(target) = req.fallback()
            && !target.is_default()
            && !roles.contains_key(target)
        {
            return Err(Box::new(DeclarationError {
                role: role.clone(),
                site: req.locations[0].clone(),
                issue: DeclarationIssue::Unknown(target.clone()),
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

    Ok(ModelRequirements { roles })
}
