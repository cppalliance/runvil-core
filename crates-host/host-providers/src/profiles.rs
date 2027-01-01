//! Offline snapshot and runtime lookup backed by `cppalliance/runvil-cloud-providers`,
//! schema 2, `cloud-provider-models.json.gz`, generated `2027-01-01T02:36:12.033436119Z`.
//! <https://github.com/cppalliance/runvil-cloud-providers/releases/download/models/cloud-provider-models.json.gz>
//! Decompressed SHA-256: `a6f69db730d63764c1791eec409e8e073abdf18b4f10351fc318691963dcbf4d`
//!
//! To refresh the bundled fallback snapshot:
//!
//! ```sh
//! curl -sSL https://github.com/cppalliance/runvil-cloud-providers/releases/download/models/cloud-provider-models.json \
//!   | gzip -9 -n > crates-host/host-providers/data/cloud-provider-models.json.gz
//! ```
//!
//! Update the pinned decompressed SHA-256 digest in this header and in
//! `profiles-tests.rs`, then run `cargo test -p host-providers`.

use runvil_types::ModelDescriptor;

use crate::Dialect;
use crate::sheet::active_sheet;

#[cfg(test)]
#[path = "profiles-tests.rs"]
mod tests;

/// Applies chat facts from the active schema v2 [`ModelSheet`](crate::ModelSheet)
/// for a canonical provider slug, its built-in API dialect (plus
/// [`Dialect::OpenAiResponses`] for `"openai"`), and the exact upstream name in
/// `info.id`. The local server namespace need not match the provider. Unknown
/// routes and non-chat workloads are unchanged.
///
/// Call only for the built-in API version, before overlaying endpoint data
/// and local limits. This function does no discovery or network I/O.
pub fn apply_profile(provider: &str, dialect: Dialect, info: &mut ModelDescriptor) {
    active_sheet().apply_to(provider, dialect, info);
}
