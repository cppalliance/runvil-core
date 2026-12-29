//! Agent build identity.
//!
//! ## Invariants
//! - Machine-readable version fields retain plain SemVer.

/// UTC timestamp embedded at build time.
pub const BUILT_AT: &str = env!("RUNVIL_BUILT_AT");

/// Source commit embedded at build time when `RUNVIL_BUILD_COMMIT` is set.
///
/// Reads the normalized value emitted by `build.rs` so whitespace-only or
/// unvalidated process environment values cannot leak past `build.rs`.
pub const BUILD_COMMIT: Option<&str> = {
    let commit = env!("RUNVIL_EMBEDDED_COMMIT");
    if commit.is_empty() {
        None
    } else {
        Some(commit)
    }
};

/// Version displayed in CLI output.
pub const DISPLAY_VERSION: &str = env!("RUNVIL_DISPLAY_VERSION");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_version_matches_build_identity() {
        assert!(BUILT_AT.ends_with(" UTC"), "{BUILT_AT:?}");
        let expected = match BUILD_COMMIT {
            Some(commit) => {
                assert!(!commit.is_empty());
                assert_eq!(commit, commit.trim());
                assert!(
                    commit
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_')),
                    "{commit:?}"
                );
                format!("{} ({commit}, {BUILT_AT})", env!("CARGO_PKG_VERSION"))
            }
            None => format!("{} ({BUILT_AT})", env!("CARGO_PKG_VERSION")),
        };
        assert_eq!(DISPLAY_VERSION, expected);
    }
}
