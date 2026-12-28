//! Prompt declarations ([`PackRef`]) and the code
//! a declared Pack gives the Engine ([`Prelude`]).
//!
//! A Pack has a fully qualified name such as `runvil/web`, and its
//! [`PackId`] is that name's second segment, `web`. Every tool it offers
//! sits under that id, such as `web/fetch`. The Engine knows Packs by
//! identity alone: a prompt declares them under `uses:`, each entry a
//! [`PackRef`], which makes each one required and runs its prelude, and a
//! tool names its Pack through its [`ToolId`](runvil_types::ToolId) prefix. Which Packs a run
//! holds, and so which tools its catalog offers, is the caller's choice.
//! The Plugin contract - the `PackInfo`, the `Pack` trait, and the
//! registry a Plugin inserts its Packs into - is in `runvil-plugin`, and
//! building Packs is the caller's; the Engine never builds a Pack.

use std::fmt;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;

use runvil_prelude::{NativePrelude, same_native_prelude};
use runvil_types::PackId;

use crate::names::GlobalName;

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
}

impl<'de> serde::Deserialize<'de> for PackRef {
    /// Deserializes one `uses:` entry from its string. An invalid string,
    /// or any value that is not a string, such as a map or a number, fails
    /// deserialization with a message naming both entry forms.
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(PackRefVisitor)
    }
}

/// Ask for any value so YAML cannot turn a number or boolean into text.
struct PackRefVisitor;

impl serde::de::Visitor<'_> for PackRefVisitor {
    type Value = PackRef;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(ENTRY_FORMS)
    }

    fn visit_str<E: serde::de::Error>(self, text: &str) -> Result<PackRef, E> {
        let invalid = |reason: &str| E::custom(format!("invalid uses entry `{text}`: {reason}"));
        let mut parts = GlobalName::validated_segments(text).map_err(invalid)?;
        let (vendor, id) = match (parts.next(), parts.next(), parts.next()) {
            (Some(id), None, _) => (RUNVIL_VENDOR, id),
            (Some(vendor), Some(id), None) => (vendor, id),
            _ => {
                return Err(invalid(
                    "a uses entry is a Pack id, such as `web`, or vendor/name, such as `acme/web`",
                ));
            }
        };
        Ok(PackRef {
            vendor: vendor.to_owned(),
            id: PackId::parse(id).map_err(E::custom)?,
        })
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
    /// Every prompt declaring the Pack shares its id and optional Lua source.
    code: Arc<PreludeCode>,
    /// Optional native prelude opener installed before any Lua source.
    native: Option<AssertUnwindSafe<NativePrelude>>,
}

#[derive(PartialEq, Eq)]
struct PreludeCode {
    pack: PackId,
    /// `Some` when Lua source was supplied (including an explicit empty chunk);
    /// `None` for a native-only prelude.
    source: Option<String>,
}

impl Clone for Prelude {
    fn clone(&self) -> Self {
        Prelude {
            code: Arc::clone(&self.code),
            native: self
                .native
                .as_ref()
                .map(|AssertUnwindSafe(opener)| AssertUnwindSafe(opener.clone())),
        }
    }
}

impl fmt::Debug for Prelude {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Prelude")
            .field("pack", &self.code.pack)
            .field("source", &self.code.source)
            .field("native", &self.native.is_some())
            .finish()
    }
}

impl PartialEq for Prelude {
    fn eq(&self, other: &Self) -> bool {
        self.code == other.code
            && match (&self.native, &other.native) {
                (None, None) => true,
                (Some(AssertUnwindSafe(a)), Some(AssertUnwindSafe(b))) => same_native_prelude(a, b),
                _ => false,
            }
    }
}

impl Eq for Prelude {}

impl Prelude {
    /// Pairs a Pack's id with the Lua prelude source it contributes.
    #[must_use]
    pub fn new(pack: PackId, source: impl Into<String>) -> Prelude {
        Prelude {
            code: Arc::new(PreludeCode {
                pack,
                source: Some(source.into()),
            }),
            native: None,
        }
    }

    /// Pairs a Pack's id with a native prelude opener and no Lua source.
    #[must_use]
    pub fn native(pack: PackId, native: NativePrelude) -> Prelude {
        Prelude {
            code: Arc::new(PreludeCode { pack, source: None }),
            native: Some(AssertUnwindSafe(native)),
        }
    }

    /// Attaches a native prelude opener to run before any Lua source.
    #[must_use]
    pub fn with_native(mut self, native: NativePrelude) -> Prelude {
        self.native = Some(AssertUnwindSafe(native));
        self
    }

    /// Returns the id of the Pack that contributed this prelude.
    #[must_use]
    pub fn pack(&self) -> &PackId {
        &self.code.pack
    }

    /// Returns the prelude's Lua source, or `""` when it carries none.
    #[must_use]
    pub fn source(&self) -> &str {
        self.code.source.as_deref().unwrap_or("")
    }

    /// Whether this prelude carries a Lua source chunk.
    #[must_use]
    pub fn has_lua(&self) -> bool {
        self.code.source.is_some()
    }

    /// Whether this prelude carries a native opener.
    #[must_use]
    pub fn has_native(&self) -> bool {
        self.native.is_some()
    }
}

/// Borrows the native prelude opener on `prelude`, when present.
/// Kept outside the facade so `runvil-engine` only exposes `Prelude::has_native`.
#[must_use]
pub fn native_opener(prelude: &Prelude) -> Option<&NativePrelude> {
    prelude
        .native
        .as_ref()
        .map(|AssertUnwindSafe(opener)| opener)
}

#[cfg(test)]
mod tests {
    use runvil_prelude::native_prelude;
    use runvil_types::PackId;

    use super::{PackRef, Prelude, native_opener};

    #[test]
    fn prompt_copies_share_the_original_prelude_buffers() {
        let pack = PackId::parse("web").unwrap();
        let source = String::from("helper = {}");
        let id_ptr = pack.as_str().as_ptr();
        let source_ptr = source.as_ptr();
        let prelude = Prelude::new(pack, source);
        let copies = vec![prelude.clone(); 32];
        for copy in &copies {
            assert_eq!(copy.pack().as_str().as_ptr(), id_ptr);
            assert_eq!(copy.source().as_ptr(), source_ptr);
            assert!(copy.has_lua());
            assert!(!copy.has_native());
            assert_eq!(copy, &prelude);
        }
    }

    #[test]
    fn native_attachment_uses_opener_identity_and_tracks_lua_presence() {
        let id = || PackId::parse("web").unwrap();
        let opener = native_prelude(|_, _, _| Ok(()));
        let other = native_prelude(|_, _, _| Ok(()));

        let lua_only = Prelude::new(id(), "");
        assert!(lua_only.has_lua());
        assert!(!lua_only.has_native());
        assert!(native_opener(&lua_only).is_none());

        let native_only = Prelude::native(id(), opener.clone());
        assert!(!native_only.has_lua());
        assert!(native_only.has_native());
        assert_eq!(native_only.source(), "");
        assert!(native_opener(&native_only).is_some());
        assert_eq!(native_only, Prelude::native(id(), opener.clone()));
        assert_ne!(native_only, Prelude::native(id(), other));
        assert_ne!(native_only, lua_only);

        let combined = lua_only.with_native(opener.clone());
        assert!(combined.has_lua());
        assert!(combined.has_native());
        assert_eq!(combined, Prelude::new(id(), "").with_native(opener));
        assert_eq!(combined, combined.clone());
    }

    #[test]
    fn pack_references_accept_only_a_bare_id_or_vendor_and_id() {
        for (text, vendor) in [
            ("web", "runvil"),
            ("runvil/web", "runvil"),
            ("acme/web", "acme"),
        ] {
            let entry: PackRef = serde_json::from_value(serde_json::json!(text)).unwrap();
            assert_eq!(entry.vendor(), vendor);
            assert_eq!(entry.id(), &PackId::parse("web").unwrap());
        }
        for text in ["", "web/", "/web", "acme/Web", "Acme/web", "acme/web/fetch"] {
            assert!(
                serde_json::from_value::<PackRef>(serde_json::json!(text)).is_err(),
                "{text}"
            );
        }
    }
}
