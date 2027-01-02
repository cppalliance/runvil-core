//! `host-resources` - dynamic per-call JSON resources (`HostResources`)
//! offered by a Host to C Plugins under `vendor/name` keys.
//!
//! ## Invariants
//!
//! - Depends only on `runvil-types` and `serde_json` among workspace and
//!   external crates, with no async runtime, HTTP client, or Engine crate.
//! - Resource names follow the two-segment `vendor/name` grammar with at most
//!   64 bytes per segment. Invalid names and duplicate `provide` calls
//!   leave the map unchanged.
//! - `Debug` formats only the registered resource names and never reads or
//!   prints any resource value.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use runvil_types::{Error, ErrorCode, ErrorFact, PackId};
use serde_json::{Map, Value};

/// The bound on one name segment, in bytes.
const MAX_SEGMENT: usize = 64;

/// Reads one resource as it is now, or `None` when the Host has none to
/// offer right now.
type Read = Arc<dyn Fn() -> Option<Value> + Send + Sync>;

/// The resources a Host offers a run's Plugins through the C
/// contract: JSON values under `vendor/name` names, such as
/// `runvil/web-search`. What a resource holds is between the Host and the
/// Plugins that read it.
///
/// Keys identify values, not access rights. Each Plugin sees the whole
/// snapshot. A clone owns its map but shares its reader functions. `Debug`
/// lists names only, because a value can hold a key.
///
/// Live load, attachment, run start, Pack creation, native prelude open,
/// render and invocation take snapshots. Each snapshot calls each reader
/// once. A batch of attachments shares one snapshot. Preparation reuses
/// creation's snapshot and later tool steps reuse the invocation's.
/// Restore, replay, help and teardown use an empty object.
#[derive(Clone, Default)]
pub struct HostResources {
    /// The function that reads each resource, by the resource's name.
    readers: BTreeMap<String, Read>,
}

impl HostResources {
    /// Resources that offer nothing.
    #[must_use]
    pub fn new() -> HostResources {
        HostResources::default()
    }

    /// Offers what `read` returns under `name`. Readers must return promptly.
    /// `None` omits a value and a panic fails the operation.
    ///
    /// # Errors
    /// Returns an [`InvalidValue`](ErrorCode::InvalidValue) error that
    /// names `name`, with the reason `invalid_name` when `name` is not a
    /// vendor and a name joined by `/`, each one name segment as in a
    /// Pack's name, and `duplicate_name` when `name` is offered already.
    /// The resources stay as they were on either error.
    pub fn provide(
        &mut self,
        name: &str,
        read: impl Fn() -> Option<Value> + Send + Sync + 'static,
    ) -> Result<(), Error> {
        if self.readers.contains_key(name) {
            return Err(make_refusal_error(
                "duplicate_name",
                format!("resource `{name}` is already offered"),
                name,
            ));
        }
        self.set(name, read)
    }

    /// Inserts or replaces the reader for `name` in this map.
    ///
    /// # Errors
    /// Returns `InvalidValue` with reason `invalid_name` without changing
    /// the map if `name` fails the same checks as [`Self::provide`].
    pub fn set(
        &mut self,
        name: &str,
        read: impl Fn() -> Option<Value> + Send + Sync + 'static,
    ) -> Result<(), Error> {
        if !name
            .split_once('/')
            .is_some_and(|(vendor, resource)| is_segment(vendor) && is_segment(resource))
        {
            return Err(make_refusal_error(
                "invalid_name",
                format!("resource name `{name}` is not a vendor/name pair"),
                name,
            ));
        }
        self.readers.insert(name.to_owned(), Arc::new(read));
        Ok(())
    }

    /// Removes the reader from this map and returns whether it was present.
    pub fn remove(&mut self, name: &str) -> bool {
        self.readers.remove(name).is_some()
    }

    fn text(&self) -> String {
        let object: Map<String, Value> = self
            .readers
            .iter()
            .filter_map(|(name, read)| Some((name.clone(), read()?)))
            .collect();
        Value::Object(object).to_string()
    }
}

/// Serializes the current values of `resources` into a sorted JSON object
/// string (`"{}"` when empty). Kept as a free function outside the public
/// facades so [`HostResources`] exposes only construction and registration.
#[must_use]
pub fn resource_text(resources: &HostResources) -> String {
    resources.text()
}

impl fmt::Debug for HostResources {
    /// Lists the names offered, never a value.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HostResources")
            .field(
                "names",
                &fmt::from_fn(|f| f.debug_list().entries(self.readers.keys()).finish()),
            )
            .finish()
    }
}

fn is_segment(name: &str) -> bool {
    name.len() <= MAX_SEGMENT && PackId::parse(name).is_ok()
}

fn make_refusal_error(reason: &'static str, message: String, name: &str) -> Error {
    let mut error = Error::new(ErrorCode::InvalidValue, message.clone(), message);
    error.facts.insert(ErrorFact::Name, Value::from(name));
    error.facts.insert(ErrorFact::Reason, Value::from(reason));
    error
}

#[cfg(test)]
#[path = "lib-tests.rs"]
mod tests;
