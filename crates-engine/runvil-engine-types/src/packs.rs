//! The Pack identity vocabulary: [`PackId`], the
//! [`RESERVED_PACK_IDS`] no Pack may take, [`PackRef`], one entry of a
//! prompt's `uses:` list, and [`Prelude`], the Lua source a declared Pack
//! hands the Engine.
//!
//! A Pack has a fully qualified name such as `runvil/web`, and its
//! [`PackId`] is that name's second segment, `web`. Every tool it offers
//! sits under that id, such as `web/fetch`. The Engine knows Packs by
//! identity alone: a prompt declares them under `uses:`, each entry a
//! [`PackRef`], which makes each one required and runs its prelude, and a
//! tool names its Pack through its [`ToolId`](crate::tools::ToolId) prefix. Which Packs a run
//! holds, and so which tools its catalog offers, is the caller's choice.
//! The Plugin contract - the `PackInfo`, the `Pack` trait, and the
//! registry a Plugin inserts its Packs into - is in `runvil-plugin`, and
//! building Packs is the caller's; the Engine never builds a Pack.

use std::any::Any;
use std::fmt;
use std::panic::AssertUnwindSafe;
use std::str::FromStr;
use std::sync::Arc;

use crate::error::Error;
use crate::names::{GlobalName, make_invalid_id_error};

/// The Pack ids the Engine holds tools under itself, which no Pack of any
/// vendor may take: `adhoc`, which holds a section's own tools, `dynamic`,
/// for the Engine's discovery tools, and `engine`, which names the Engine's
/// language and built-in global help scope.
///
/// They are strings because a [`PackId`] cannot be built in a const.
pub const RESERVED_PACK_IDS: &[&str] = &["adhoc", "dynamic", "engine"];

/// A Pack's id: one segment, the second segment of the Pack's fully
/// qualified name, such as `web` for `runvil/web`.
///
/// A Pack's id is the first segment of every tool id it contributes:
/// `web` contributes `web/fetch`. A run holds at most one Pack with a
/// given id, so within a run the id names that Pack. A `@` version
/// marker in the id is a parse error.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[non_exhaustive]
pub struct PackId(pub(crate) Box<str>);

impl PackId {
    /// Parses a Pack identity, requiring exactly one segment.
    ///
    /// # Errors
    /// Returns an [`InvalidValue`](crate::error::ErrorCode::InvalidValue)
    /// error when the id has more than one segment, is empty or has an empty
    /// segment, a segment contains a control byte, or a segment contains any
    /// other character than a lowercase ASCII letter, a digit, `-`, `_`, or
    /// `.`.
    pub fn parse(name: &str) -> Result<PackId, Error> {
        PackId::validate(name)
            // lint-allow(flattened-error): validate returns &'static str with no source chain
            .map_err(|reason| make_invalid_id_error(format!("invalid Pack id: {reason}"), name))
    }

    /// Parses `name` as [`PackId::parse`] does, but returns only the reason
    /// it is invalid.
    fn validate(name: &str) -> Result<PackId, &'static str> {
        let name = GlobalName::validate(name)?;
        let [segment] = name.segments() else {
            return Err("a Pack id is one segment, such as `web`, with no '/'");
        };
        Ok(PackId(segment.as_str().into()))
    }

    /// Builds an identity from one segment of an already validated name.
    ///
    /// The segment came from a name that passed validation, so it is already
    /// a valid Pack id.
    pub(crate) fn from_segment(segment: &str) -> PackId {
        PackId(segment.into())
    }

    /// Returns whether this id is reserved, such as `adhoc`: the Engine
    /// holds the tools under it itself, so no Pack may take it.
    #[must_use]
    pub fn is_reserved(&self) -> bool {
        RESERVED_PACK_IDS.contains(&&*self.0)
    }
}

impl FromStr for PackId {
    type Err = Error;

    fn from_str(name: &str) -> Result<PackId, Error> {
        PackId::parse(name)
    }
}

impl std::fmt::Display for PackId {
    /// The one-segment string form, such as `web`.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl serde::Serialize for PackId {
    /// Serializes the id as its one-segment string.
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> serde::Deserialize<'de> for PackId {
    /// Deserializes the id from its one-segment string and validates it
    /// the same way `PackId::parse` does. An invalid string, or any value
    /// that is not a string, such as a map or a number, fails
    /// deserialization with a message naming the one-segment form.
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(PackIdVisitor)
    }
}

/// Deserializes a [`PackId`] from a string alone. It asks for any value,
/// not a string, because YAML would otherwise read a scalar such as `42` or
/// `true` as its text.
struct PackIdVisitor;

impl serde::de::Visitor<'_> for PackIdVisitor {
    type Value = PackId;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("a Pack id, such as `web`")
    }

    fn visit_str<E: serde::de::Error>(self, text: &str) -> Result<PackId, E> {
        PackId::validate(text)
            // lint-allow(flattened-error): serde de::Error::custom takes a Display message
            .map_err(|reason| E::custom(format!("invalid Pack id `{text}`: {reason}")))
    }
}

/// The vendor a bare `uses:` entry means.
const RUNVIL_VENDOR: &str = "runvil";

/// What a `uses:` entry may be, for the refusal of any other form.
const ENTRY_FORMS: &str = "a Pack id, such as `web`, or vendor/name, such as `acme/web`";

/// One `uses:` entry: a bare Pack id, which means a runvil Pack, or
/// vendor/name.
///
/// A bare entry, such as `web`, always names the `runvil` Pack of that
/// id, and `vendor/name`, such as `acme/poop`, is the only way to name
/// another vendor's Pack. `web` and `runvil/web` are the same entry. Only
/// deserializing a `uses:` entry builds one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackRef {
    /// The vendor, `runvil` for a bare entry.
    vendor: String,
    /// The Pack id, the entry's last segment.
    id: PackId,
}

impl PackRef {
    /// Returns the vendor, which is `"runvil"` when the entry is bare.
    #[must_use]
    pub fn vendor(&self) -> &str {
        &self.vendor
    }

    /// Returns the Pack id, the entry's last segment.
    #[must_use]
    pub fn id(&self) -> &PackId {
        &self.id
    }

    /// Parses one entry: one or two valid segments.
    fn parse(text: &str) -> Result<PackRef, &'static str> {
        let name = GlobalName::validate(text)?;
        let (vendor, id) = match name.segments() {
            [id] => (RUNVIL_VENDOR, id),
            [vendor, id] => (vendor.as_str(), id),
            _ => {
                return Err(
                    "a uses entry is a Pack id, such as `web`, or vendor/name, such as `acme/web`",
                );
            }
        };
        Ok(PackRef {
            vendor: vendor.to_owned(),
            id: PackId::from_segment(id),
        })
    }
}

impl<'de> serde::Deserialize<'de> for PackRef {
    /// Deserializes one `uses:` entry from its string. An invalid string,
    /// or any value that is not a string, such as a map or a number, fails
    /// deserialization with a message naming both entry forms.
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(PackRefVisitor)
    }
}

/// Deserializes a [`PackRef`] from a string alone, asking for any value
/// for the reason [`PackIdVisitor`] does.
struct PackRefVisitor;

impl serde::de::Visitor<'_> for PackRefVisitor {
    type Value = PackRef;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(ENTRY_FORMS)
    }

    fn visit_str<E: serde::de::Error>(self, text: &str) -> Result<PackRef, E> {
        PackRef::parse(text)
            // lint-allow(flattened-error): serde de::Error::custom takes a Display message
            .map_err(|reason| E::custom(format!("invalid uses entry `{text}`: {reason}")))
    }
}

/// Holds the Lua source and/or native prelude opener a Pack adds to the
/// VM of every section of a prompt that declares it.
///
/// A prelude defines tables and functions, such as `sh.run(script)`, that
/// call the Pack's own tools through `tools.call` or run native Pack
/// computations. The Engine runs the prelude knowing only the Pack's id,
/// which names the prelude in tracebacks and error messages. When Lua
/// source is present, the chunk receives the Pack's id as `...`, so
/// `local pack = ...` lets it call `tools.call(pack .. "/ask")` without
/// spelling the id out.
pub struct Prelude {
    /// The Pack that contributed the prelude.
    pack: PackId,
    /// The Lua source, compiled from text in every section VM that
    /// installs it; empty when the Pack contributes only a native prelude.
    source: String,
    /// Optional Engine-internal native prelude opener (`runvil_lua::NativePrelude`),
    /// erased so `runvil-engine-types` depends on no Lua crate.
    native: Option<AssertUnwindSafe<Arc<dyn Any + Send + Sync>>>,
}

impl Clone for Prelude {
    fn clone(&self) -> Self {
        Prelude {
            pack: self.pack.clone(),
            source: self.source.clone(),
            native: self
                .native
                .as_ref()
                .map(|AssertUnwindSafe(arc)| AssertUnwindSafe(Arc::clone(arc))),
        }
    }
}

impl fmt::Debug for Prelude {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Prelude")
            .field("pack", &self.pack)
            .field("source", &self.source)
            .field("native", &self.native.is_some())
            .finish()
    }
}

impl PartialEq for Prelude {
    fn eq(&self, other: &Self) -> bool {
        self.pack == other.pack
            && self.source == other.source
            && match (&self.native, &other.native) {
                (None, None) => true,
                (Some(AssertUnwindSafe(a)), Some(AssertUnwindSafe(b))) => Arc::ptr_eq(a, b),
                _ => false,
            }
    }
}

impl Eq for Prelude {}

impl Prelude {
    /// Pairs a Pack's id with the prelude source it contributes.
    #[must_use]
    pub fn new(pack: PackId, source: impl Into<String>) -> Prelude {
        Prelude {
            pack,
            source: source.into(),
            native: None,
        }
    }

    /// Returns the id of the Pack that contributed this prelude.
    #[must_use]
    pub fn pack(&self) -> &PackId {
        &self.pack
    }

    /// Returns the prelude's Lua source.
    #[must_use]
    pub fn source(&self) -> &str {
        &self.source
    }
}

/// Crate-family internal constructors and accessors for attaching a native
/// prelude opener to a [`Prelude`] without exposing the type-erased slot on
/// the public facade.
pub mod detail {
    use std::any::Any;
    use std::panic::AssertUnwindSafe;
    use std::sync::Arc;

    use super::Prelude;

    /// Attaches a type-erased native opener to `prelude`.
    #[must_use]
    pub fn with_native(mut prelude: Prelude, native: Arc<dyn Any + Send + Sync>) -> Prelude {
        prelude.native = Some(AssertUnwindSafe(native));
        prelude
    }

    /// Borrows the type-erased native opener on `prelude`, when present.
    #[must_use]
    pub fn native(prelude: &Prelude) -> Option<&Arc<dyn Any + Send + Sync>> {
        prelude.native.as_ref().map(|AssertUnwindSafe(arc)| arc)
    }
}

#[cfg(test)]
mod tests {
    //! Tests for the Pack identity vocabulary.

    use super::{PackId, RESERVED_PACK_IDS};
    use crate::test_support::assert_wire;
    use crate::tools::ToolId;

    const SEGMENT_COUNT: &str =
        "invalid Pack id: a Pack id is one segment, such as `web`, with no '/'";
    const EMPTY: &str = "invalid Pack id: segments must not be empty";
    const CONTROL: &str = "invalid Pack id: segments must not contain a control character";
    const CHARSET: &str =
        "invalid Pack id: segments may contain only lowercase ASCII letters, digits, '-', '_', '.'";

    const INVALID_PACK_IDS: &[(&str, &str)] = &[
        ("runvil/web", SEGMENT_COUNT),
        ("web/fetch", SEGMENT_COUNT),
        ("", EMPTY),
        ("Web", CHARSET),
        ("web@2", CHARSET),
        ("w\u{e9}b", CHARSET),
        ("we\tb", CONTROL),
    ];

    #[test]
    fn pack_id_parses_one_segment_and_rejects_invalid_inputs() {
        let id = PackId::parse("web").expect("one segment parses");
        assert_eq!(id.to_string(), "web");
        assert_eq!("web".parse::<PackId>().expect("one segment parses"), id);

        for &(raw, expected_message) in INVALID_PACK_IDS {
            let error = PackId::parse(raw).expect_err("invalid Pack id");
            assert_eq!(error.to_string(), expected_message, "{raw:?}");
            assert_eq!(
                raw.parse::<PackId>()
                    .expect_err("FromStr agrees with parse"),
                error,
                "{raw:?}"
            );
        }
    }

    #[test]
    fn pack_id_contains_exactly_the_tools_whose_first_segment_it_is() {
        let web = PackId::parse("web").expect("a static valid id");
        let fetch = ToolId::parse("web/fetch").expect("a static valid id");
        assert!(web.contains(&fetch));
        let deep = ToolId::parse("web/fetch/raw").expect("a static valid id");
        assert!(
            web.contains(&deep),
            "every segment past the first is the Pack's own"
        );
        let stray = ToolId::parse("other/web").expect("a static valid id");
        assert!(
            !web.contains(&stray),
            "only the first segment names the Pack"
        );
        // Containment is by identity, not by prefix text: a Pack whose name
        // merely extends this one is not contained.
        let extended = ToolId::parse("web2/fetch").expect("a static valid id");
        assert!(!web.contains(&extended));
    }

    #[test]
    fn exactly_adhoc_dynamic_and_engine_are_reserved_and_each_is_a_valid_pack_id() {
        assert_eq!(RESERVED_PACK_IDS, ["adhoc", "dynamic", "engine"]);
        for reserved in RESERVED_PACK_IDS {
            let id = PackId::parse(reserved).expect("a reserved id is a valid Pack id");
            assert!(id.is_reserved(), "{reserved}");
        }
        let search = ToolId::parse("dynamic/search").expect("a static valid id");
        assert!(
            search.pack().is_reserved(),
            "a tool's Pack id is reserved as a parsed one is"
        );
        for free in ["web", "subagents", "adhoc2", "dynamics", "dyn", "x-adhoc"] {
            let id = PackId::parse(free).expect("a static valid id");
            assert!(!id.is_reserved(), "{free} is not reserved");
        }
    }

    #[test]
    fn pack_id_serializes_as_its_string_form() {
        let id = PackId::parse("user-input").expect("a static valid id");
        assert_wire(&id, "\"user-input\"");
        assert!(
            serde_json::from_str::<PackId>("\"runvil/user-input\"").is_err(),
            "a 2-segment string is never a Pack id"
        );
    }
}
