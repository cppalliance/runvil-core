//! Models decides which model and settings satisfy a role; the Engine decides
//! when to use the answer, and the Host decides how to contact the provider.
//!
//! Merge declarations in prompt order, then use a snapshot for local lookups.

mod requirements;
mod resolution;
mod snapshot;

pub use requirements::{
    CapabilityDirective, Declaration, DeclarationError, DeclarationIssue, InvalidDeclaration,
    ModelCapability, ModelDeclarationSite, ModelRequirement, ModelRequirements, merge_requirements,
};
pub use resolution::{lookup_catalog_model, resolve_model_selection};
pub use snapshot::{ModelChanges, ModelGap, ModelSnapshot};
