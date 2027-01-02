//! Resolve roles from a snapshot. Merge declarations in prompt order. Scalars
//! follow reassignment. Saved list members keep their deployment and settings.
//! Catalog handles pin the exact deployment.
//!
//! The Host supplies assignments, routes and services. The Harness records
//! requests, verifies replay and releases unanswered work. The Engine prepares
//! each live request against the active snapshot and the issuing section's
//! capability reads. The Harness calls Packs and brokers and records actual
//! attempts separately.
//!
//! A request issued under A can survive a recorded switch to B. Even when the
//! live catalog is B, that request still needs checking. Recorded answers win.
//! Waiting for section exit can strand a child whose parent is waiting to join.
//!
//! If two sections issue the same writer request but only one read a 128K
//! window, a switch to 8K blocks only that section's dispatch. A binding alone
//! cannot tell those sections apart. Keep observations in the Engine.

mod requirements;
mod resolution;
mod snapshot;

pub use requirements::{
    CapabilityDirective, Declaration, DeclarationError, DeclarationIssue, InvalidDeclaration,
    ModelCapability, ModelDeclarationSite, ModelRequirement, ModelRequirements, merge_requirements,
};
pub use snapshot::{ModelChanges, ModelGap, ModelSetupError, ModelSnapshot};
