//! Structural checks for the `runvil-agent` workspace, executed as ordinary
//! `cargo test -p build-checks` tests.
//!
//! ## Invariants
//!
//! - Every check inspects manifests and syntax trees without building or
//!   executing workspace targets.
//! - Any unreadable or unparseable manifest or Rust source file is reported as
//!   a violation rather than skipped.

mod facade_shape;
mod product;
mod tidy;
mod type_size;

pub use crate::facade_shape::facade_shape_violations;
pub use crate::product::product_boundary_violations;
pub use crate::tidy::tidy_violations;
pub use crate::type_size::type_size_violations;

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::*;

    fn workspace_root() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("..")
    }

    #[test]
    fn workspace_satisfies_all_structural_checks() {
        let root = workspace_root();
        let mut violations = Vec::new();
        violations.extend(tidy_violations(&root));
        violations.extend(product_boundary_violations(&root));
        violations.extend(facade_shape_violations(&root));
        violations.extend(type_size_violations(&root));
        assert!(
            violations.is_empty(),
            "structural violations:\n{}",
            violations.join("\n")
        );
    }
}
