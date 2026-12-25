//! The Packs a Host's Plugins insert: [`PackRegistry`], which starts
//! empty and holds each Pack a Plugin inserts with its factory.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use runvil_engine_types::error::{Error, ErrorCode, ErrorFact};
use runvil_engine_types::packs::PackId;
use serde_json::Value;

use crate::{PackDescriptor, PackFactory};

#[cfg(test)]
#[path = "registry-tests.rs"]
mod tests;

/// Every Pack a Host's Plugins insert, by fully qualified name, each
/// with its Pack id and its factory, or the reason it was inserted
/// unavailable. It holds one Pack per Pack id, whatever the vendor.
///
/// The build of a Host owns the registry; a Plugin only inserts its
/// Packs into it, by calling [`insert`](PackRegistry::insert),
/// [`insert_with`](PackRegistry::insert_with) or
/// [`insert_unavailable`](PackRegistry::insert_unavailable) from its
/// `install` function. The build makes the registry with
/// [`new`](PackRegistry::new), which starts empty, and lends it to each
/// Plugin the Host named. Then it reads the registry
/// through [`into_entries`](PackRegistry::into_entries), keeps
/// each Pack's factory, and adds the built-in Packs `runvil/subagents`
/// and `runvil/user`, which the Harness makes itself. So the registry
/// refuses a Pack that takes the Pack id of either. Every run that
/// starts holds every Pack of the registry and both built-ins, and each
/// run calls the factory of each Pack it holds to make that run's
/// instance.
#[derive(Default)]
pub struct PackRegistry {
    entries: BTreeMap<Arc<str>, Entry>,
}

/// One Pack the registry holds: its info, its Pack id, and its factory or
/// the reason it was inserted unavailable.
type Entry = (PackDescriptor, PackId, Result<Arc<dyn PackFactory>, Error>);

impl PackRegistry {
    /// A registry holding no Pack.
    #[must_use]
    pub fn new() -> PackRegistry {
        PackRegistry::default()
    }

    /// Adds the Pack `info` names as a Plugin's Pack, made by `factory`.
    /// Accepts a const [`PackInfo`](crate::PackInfo) or a loaded descriptor.
    ///
    /// The Pack id is the FQN's second segment, so `runvil/web` is `web`.
    /// The registry holds one Pack per Pack id, so it holds `runvil/web`
    /// or `acme/web` and never both: the first one inserted keeps the
    /// Pack id.
    ///
    /// # Errors
    /// Returns an [`InvalidValue`](ErrorCode::InvalidValue) error that names
    /// the FQN, so the Host's author sees the refusal at startup, with the
    /// reason:
    ///
    /// - `invalid_fqn` when the FQN is not a `vendor/name` pair of valid
    ///   one-segment names;
    /// - `duplicate_pack` when the registry holds the FQN already;
    /// - `reserved_pack_id` when the Pack id is
    ///   [reserved](PackId::is_reserved), such as `adhoc`;
    /// - `pack_id_taken` when a built-in Pack holds that Pack id, as
    ///   `runvil/user` holds `user`, or when the registry holds a Pack of
    ///   that Pack id under another FQN. The message names the holder.
    ///
    /// A Pack whose factory refuses a run is not refused here; that run
    /// holds the Pack as unavailable instead.
    pub fn insert(
        &mut self,
        info: impl Into<PackDescriptor>,
        factory: impl PackFactory + 'static,
    ) -> Result<(), Error> {
        self.insert_with(info, || Ok(Arc::new(factory)))
    }

    /// Like [`insert`](Self::insert), preserving the factory's identity
    /// through [`into_entries`](Self::into_entries) for shared registrations.
    ///
    /// # Errors
    /// Applies the same name and duplicate checks as [`insert`](Self::insert).
    pub fn insert_shared(
        &mut self,
        info: impl Into<PackDescriptor>,
        factory: Arc<dyn PackFactory>,
    ) -> Result<(), Error> {
        self.insert_with(info, || Ok(factory))
    }

    /// Adds the Pack `info` names as a Plugin's Pack that is unavailable for
    /// `reason`, such as a configuration the Plugin cannot use.
    /// `Host::parse` refuses a prompt that declares it, naming `reason`.
    ///
    /// # Errors
    /// Refuses what [`insert`](PackRegistry::insert) refuses, with the
    /// same errors.
    pub fn insert_unavailable(
        &mut self,
        info: impl Into<PackDescriptor>,
        reason: Error,
    ) -> Result<(), Error> {
        self.insert_with(info, || Err(reason))
    }

    /// Checks the name and Pack id before calling `setup` once. Use this
    /// when building the factory starts work shared by the Pack's runs.
    /// An error from `setup` registers an unavailable Pack with that reason
    /// and keeps its Pack id, just like [`insert_unavailable`](Self::insert_unavailable).
    ///
    /// # Errors
    /// Returns the same registration refusals as [`insert`](Self::insert).
    /// A refusal skips `setup` and leaves the registry unchanged.
    pub fn insert_with(
        &mut self,
        info: impl Into<PackDescriptor>,
        setup: impl FnOnce() -> Result<Arc<dyn PackFactory>, Error>,
    ) -> Result<(), Error> {
        let info = info.into();
        let fqn = info.fqn.as_ref();
        let id = pack_id(fqn).ok_or_else(|| {
            make_refusal_error(
                "invalid_fqn",
                format!("Pack fully qualified name `{fqn}` is not a vendor/name pair"),
                fqn,
            )
        })?;
        if self.entries.contains_key(fqn) {
            return Err(make_refusal_error(
                "duplicate_pack",
                format!("Pack `{fqn}` is already in the registry"),
                fqn,
            ));
        }
        if id.is_reserved() {
            return Err(make_refusal_error(
                "reserved_pack_id",
                format!("Pack `{fqn}` cannot take the Pack id {id}, which the Engine reserves"),
                fqn,
            ));
        }
        if let Some(builtin) = BuiltinPack::ALL
            .into_iter()
            .map(BuiltinPack::fqn)
            .find(|held_fqn| pack_id(held_fqn).is_some_and(|held| held == id))
        {
            return Err(make_refusal_error(
                "pack_id_taken",
                format!(
                    "Pack `{fqn}` cannot take the Pack id {id}, which the built-in Pack \
                     `{builtin}` holds"
                ),
                fqn,
            ));
        }
        if let Some((holder, _)) = self.entries.iter().find(|(_, (_, held, _))| *held == id) {
            return Err(make_refusal_error(
                "pack_id_taken",
                format!("Pack `{fqn}` cannot take the Pack id {id}, which `{holder}` holds"),
                fqn,
            ));
        }
        let factory = setup();
        self.entries
            .insert(Arc::clone(&info.fqn), (info, id, factory));
        Ok(())
    }

    /// Every Pack the registry holds, in FQN order.
    pub fn list(&self) -> impl Iterator<Item = &PackDescriptor> {
        self.entries.values().map(|(info, _, _)| info)
    }

    /// Every Pack the registry holds, with its Pack id and its factory,
    /// or the reason it was inserted unavailable, in FQN order: what a
    /// Host builds its Packs from.
    pub fn into_entries(
        self,
    ) -> impl Iterator<Item = (PackDescriptor, PackId, Result<Arc<dyn PackFactory>, Error>)> {
        self.entries.into_values()
    }
}

impl fmt::Debug for PackRegistry {
    /// Shows each Pack's FQN and Pack id.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PackRegistry")
            .field(
                "entries",
                &fmt::from_fn(|f| {
                    f.debug_list()
                        .entries(self.entries.values().map(|(info, id, _)| (&info.fqn, id)))
                        .finish()
                }),
            )
            .finish_non_exhaustive()
    }
}

/// The refusal of an insert: an `InvalidValue` that names the FQN, with the
/// broken rule as its reason. Its prose is its message, which names the Pack
/// and the rule.
fn make_refusal_error(reason: &'static str, message: String, fqn: &str) -> Error {
    let mut error = Error::from_text(ErrorCode::InvalidValue, message);
    error.facts.insert(ErrorFact::Name, Value::from(fqn));
    error.facts.insert(ErrorFact::Reason, Value::from(reason));
    error
}

/// The registry reserves these identities for the Harness.
#[derive(Clone, Copy, Debug)]
pub enum BuiltinPack {
    /// Reserved for subagent tools.
    Subagents,
    /// Marks a prompt that needs a person.
    User,
}

impl BuiltinPack {
    /// The Packs the Harness adds to every installation.
    pub const ALL: [Self; 2] = [Self::Subagents, Self::User];

    /// The fully qualified name that determines the reserved Pack id.
    #[must_use]
    pub const fn fqn(self) -> &'static str {
        match self {
            Self::Subagents => "runvil/subagents",
            Self::User => "runvil/user",
        }
    }
}

/// The Pack id of the FQN `vendor/name`: its second segment, when both
/// segments are valid one-segment names.
#[must_use]
pub fn pack_id(fqn: &str) -> Option<PackId> {
    let (vendor, name) = fqn.split_once('/')?;
    PackId::parse(vendor).ok()?;
    PackId::parse(name).ok()
}
