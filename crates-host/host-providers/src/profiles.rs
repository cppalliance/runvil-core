//! Offline snapshot and runtime lookup backed by `cppalliance/runvil-cloud-providers`,
//! schema 3, `cloud-provider-models.json.gz`, generated `2027-01-01T14:10:15.696406221Z`.
//! <https://github.com/cppalliance/runvil-cloud-providers/releases/download/models/cloud-provider-models.json.gz>
//! Decompressed SHA-256: `ace4f9161bc2146a324291ce87dadf38e15bdead31fe2c85e686500579e7a19c`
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

/// Applies facts from the active schema v3 [`ModelSheet`](crate::ModelSheet)
/// for a canonical provider slug, its built-in API dialect (plus
/// [`Dialect::OpenAiResponses`] for `"openai"`), and the exact upstream name in
/// `info.id` when `info.kind` is unset or matches the sheet entry's workload.
/// The local server namespace need not match the provider. Unknown routes and
/// mismatched workloads are unchanged.
///
/// Call only for the built-in API version, before overlaying endpoint data
/// and local limits. This function does no discovery or network I/O.
pub fn apply_profile(provider: &str, dialect: Dialect, info: &mut ModelDescriptor) {
    active_sheet().apply_to(provider, dialect, info);
}
