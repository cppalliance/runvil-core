//! Resolve roles from a snapshot. Merge declarations in prompt order. Scalars
//! follow reassignment. Saved list members keep their deployment and settings.
//! Catalog handles pin the exact deployment.
//!
//! Keep the source of each merged bound so a failed check can point to the
//! declaration that imposed it. Preserve list shape even for a single member:
//! reordering a list must not redirect a saved handle.
//!
//! Reading a capability does not make it a requirement. Logging a 128K window
//! leaves a short request eligible on an 8K model. An explicit 32K minimum
//! rules it out.
//!
//! The Host supplies assignments and routes. The Harness verifies replay and
//! applies due controls before releasing unanswered work. A request issued
//! under A can outlive a switch to B, even if the live catalog is also B.
//! The Engine uses [`ModelSnapshot::rebind`] to check the binding against
//! the active catalog, then checks the request Lua built. Recorded answers
//! go straight to the Engine.

mod requirements;
mod resolution;
mod snapshot;

pub use requirements::{
    CapabilityDirective, Declaration, DeclarationError, DeclarationIssue, InvalidDeclaration,
    ModelCapability, ModelDeclarationSite, ModelRequirement, ModelRequirements, merge_requirements,
};
pub use snapshot::{ModelChanges, ModelGap, ModelSetupError, ModelSnapshot};
