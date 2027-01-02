//! Resolves declared model roles against caller assignments and an ordered catalog.
//! Merge declarations in prompt order, then use a snapshot for local lookups
//! and live dispatch. The caller chooses when a replacement takes effect.

mod requirements;
mod resolution;
mod snapshot;

pub use requirements::{
    CapabilityDirective, Declaration, DeclarationError, DeclarationIssue, InvalidDeclaration,
    ModelDeclarationSite, ModelRequirement, ModelRequirements, merge_requirements,
};
pub use resolution::{lookup_catalog_model, resolve_model_selection};
pub use snapshot::{ModelGap, ModelSnapshot};
