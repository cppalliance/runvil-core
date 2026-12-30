//! Prompt `uses:` Pack declarations ([`PackRef`]) and per-VM Pack preludes
//! ([`Prelude`]), plus [`native_opener`] to borrow a [`Prelude`]'s native
//! opener for Engine internals (kept off `runvil-engine`'s public facade).
//!
//! Reach for this module when deserializing a prompt's `uses:` entries or when
//! carrying the Lua source and native opener that a Pack installs into each
//! section VM of a prompt that declares it. A Pack has a fully qualified name
//! such as `runvil/web`, and its [`PackId`] is the second segment (`web`).
//! Every tool that Pack supplies sits under that id, such as `web/fetch`.
//!
//! The Engine knows Packs only by identity and prelude code. A prompt lists
//! its required Packs under `uses:` as [`PackRef`] entries, and the Engine
//! installs each declared Pack's [`Prelude`] into every section VM for that
//! prompt. The caller chooses which Packs a run holds and matches each
//! [`PackRef`] to an available Pack; the Engine never builds a Pack.
//!
//! Pick a different crate when you need:
//!
//! - The runtime Plugin and Pack contract (`Pack`, `PackDescriptor`,
//!   `ToolContext`, `RenderContext`): use `runvil-plugin`.
//! - Plugin authoring types such as `PackInfo` and the authoring `Plugin` and
//!   `Pack` traits: use `runvil-plugin-sdk`.
//! - Frontmatter validation for duplicate or reserved Pack ids in a `uses:`
//!   list: use `runvil-prompt`.
//! - Prelude installation into a live Lua state: use `runvil-lua`.
//! - Shared identifiers such as [`PackId`] and [`ToolId`](runvil_types::ToolId):
//!   import them directly from `runvil_types`.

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

/// One validated entry from a prompt's `uses:` frontmatter list, identifying
/// a required Pack by vendor and [`PackId`].
///
/// An entry takes one of two string forms:
///
/// - A bare Pack id such as `"web"`, which always resolves to vendor
///   `"runvil"`.
/// - A qualified `"vendor/name"` string such as `"acme/web"`, the only way to
///   name another vendor's Pack.
///
/// `"web"` and `"runvil/web"` deserialize to equal `PackRef` values. Construct
/// a `PackRef` only through [`serde::Deserialize`]; there is no public
/// constructor.
///
/// Deserializing validates shape and segment spelling (see
/// [`serde::Deserialize`]), but it does not check whether a `uses:` list
/// repeats a Pack id across vendors or names a reserved id (`adhoc`,
/// `dynamic`, or `engine`). Frontmatter validation in `runvil-prompt` enforces
/// those list-level rules, and the caller decides whether the referenced Pack
/// is installed for a run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackRef {
    /// The vendor, `runvil` for a bare entry.
    vendor: String,
    /// The Pack id, the entry's last segment.
    id: PackId,
}

impl PackRef {
    /// Returns this entry's vendor name, which is `"runvil"` for a bare entry
    /// such as `"web"`.
    ///
    /// Use this alongside [`PackRef::id`] when matching a prompt's `uses:`
    /// entry against the Packs installed by the caller.
    #[must_use]
    pub fn vendor(&self) -> &str {
        &self.vendor
    }

    /// Returns this entry's [`PackId`], the final segment of the `uses:` entry.
    ///
    /// Every tool supplied by the Pack sits under this id (for example,
    /// `web/fetch` for `PackId` `web`), and frontmatter checks reject `uses:`
    /// lists that repeat this id, regardless of vendor (with
    /// `pack_duplicate`).
    #[must_use]
    pub fn id(&self) -> &PackId {
        &self.id
    }
}

impl<'de> serde::Deserialize<'de> for PackRef {
    /// Deserializes one `uses:` entry from a bare Pack id (such as `"web"`) or
    /// `"vendor/name"` (such as `"acme/web"`).
    ///
    /// Requests any value type rather than a string hint so formats like YAML
    /// cannot silently coerce numbers or booleans into text. Each
    /// `/`-separated segment must be non-empty and contain only lowercase
    /// ASCII letters, digits, `-`, `_`, or `.`, with no control characters.
    ///
    /// # Errors
    ///
    /// Fails with a message naming the accepted entry forms when the input is
    /// not a string or has three or more segments (such as `"acme/web/fetch"`).
    /// Fails with a message stating the violated segment rule when a segment
    /// is empty (including empty input or a leading, trailing, or consecutive
    /// `/`), contains a control character, or contains a disallowed character
    /// (such as uppercase ASCII). Deserialization is pure and safe to retry
    /// with corrected input.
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

/// The Lua source chunk and/or [`NativePrelude`] opener that a Pack installs
/// into every section VM of a prompt declaring that Pack under `uses:`.
///
/// Use a `Prelude` to pass Pack-defined helpers (such as `sh.run(script)`)
/// into a run without coupling this crate to a Lua VM. Build one with
/// [`Prelude::new`] for Lua-only preludes, [`Prelude::native`] for
/// native-only preludes, or chain [`Prelude::with_native`] onto
/// [`Prelude::new`] to supply both.
///
/// # Installation behavior
///
/// Each section VM installs the preludes for its own prompt's `uses:` list, in
/// declaration order, after the Engine's base globals and before `require` and
/// any prompt block. The caller supplies preludes for all Packs declared by
/// the root prompt and any prompt it links, in any order.
///
/// A prelude runs once per section VM in an isolated environment table that
/// exposes the hardened base functions, `string`, `table`, `math`, `utf8`,
/// `tools`, `store`, `untrusted`, `json`, and a live view of `var` that is
/// read-only at every depth (when installed on the VM), looked up from `_G`
/// at install time (`require` and other preludes' globals are not
/// visible). Functions defined by the prelude keep that environment when
/// blocks call them later.
///
/// - When a native opener is present, it runs first against that environment.
/// - When Lua source is present, the chunk runs second in the same environment
///   with `...` set to the Pack's id string, so `local pack = ...` lets it call
///   `tools.call(pack .. "/ask")` without hard-coding the id.
/// - After both finish, each global key must be a valid UTF-8 string and must
///   not collide with a reserved name, an Engine global, or an earlier
///   prelude's global. Top-level tables are wrapped in a read-only proxy, and
///   each entry is raw-set into `_G`.
///
/// Preludes only define globals (tables are sealed at the top level; other
/// values pass through unchanged); they must not call `tools` or `store` while
/// installing, because those shims only suspend inside a block. If
/// installation fails, setup of that section VM fails with
/// `ErrorCode::LuaRuntime` naming the Pack (except that `Canceled`,
/// `LuaQuota`, and `Internal` errors from a native opener pass through
/// unchanged, and Rust panics during installation are caught and surface as
/// `ErrorCode::Internal` without naming the Pack). For a Pack declared by
/// the root prompt, that happens before the run issues any effect.
///
/// # Cloning, equality, and debugging
///
/// [`Clone`] is cheap: cloned copies share the underlying `Arc` holding the
/// [`PackId`] and optional Lua source, and clone the `Arc`-backed
/// [`NativePrelude`] handle when present.
///
/// [`PartialEq`] and [`Eq`] compare the [`PackId`], optional Lua source
/// (distinguishing an absent chunk from an explicit empty chunk `""`), and
/// native opener identity by shared allocation (`same_native_prelude`), not
/// closure behavior. Two independently constructed openers compare unequal.
///
/// [`Debug`] prints the `pack` id, the `source` as `Option<String>`, and
/// `native` as a boolean indicating whether an opener is attached.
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
    /// Creates a Lua-only prelude pairing `pack` with its Lua source chunk.
    ///
    /// Choose this constructor when a Pack ships Lua helper source (including
    /// an explicit empty chunk `""`). To also run a native opener before the
    /// Lua chunk, chain [`Prelude::with_native`]. Choose [`Prelude::native`]
    /// instead when the Pack supplies no Lua source at all.
    ///
    /// Passing `""` still sets [`Prelude::has_lua`] to `true`, so `runvil-lua`
    /// loads and executes the empty chunk during installation. The `pack` id
    /// labels tracebacks, error messages, and the `...` argument passed to the
    /// chunk.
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

    /// Creates a native-only prelude pairing `pack` with `native` and no Lua
    /// source chunk.
    ///
    /// Choose this constructor when a Pack defines its globals purely through
    /// a [`NativePrelude`] opener. [`Prelude::has_lua`] returns `false` and
    /// [`Prelude::source`] returns `""`, so `runvil-lua` skips loading a Lua
    /// chunk and runs only the opener. To supply both a native opener and Lua
    /// source, use [`Prelude::new`] followed by [`Prelude::with_native`].
    #[must_use]
    pub fn native(pack: PackId, native: NativePrelude) -> Prelude {
        Prelude {
            code: Arc::new(PreludeCode { pack, source: None }),
            native: Some(AssertUnwindSafe(native)),
        }
    }

    /// Attaches a [`NativePrelude`] opener to run before any Lua source on
    /// this prelude, replacing any previously attached opener.
    ///
    /// Preserves [`Prelude::pack`] and whether Lua source is present
    /// ([`Prelude::has_lua`]). Use this after [`Prelude::new`] when a Pack
    /// contributes both a native opener and a Lua chunk; the native opener
    /// runs first in the prelude's environment table, followed by the Lua
    /// chunk in that same environment.
    #[must_use]
    pub fn with_native(mut self, native: NativePrelude) -> Prelude {
        self.native = Some(AssertUnwindSafe(native));
        self
    }

    /// Returns the [`PackId`] of the Pack that contributed this prelude.
    ///
    /// The Engine uses this id to match the prelude to a prompt's `uses:`
    /// list, label tracebacks and errors (`@pack:<id>`), and supply the `...`
    /// argument to the Lua chunk when one is present.
    #[must_use]
    pub fn pack(&self) -> &PackId {
        &self.code.pack
    }

    /// Returns the prelude's Lua source chunk, or `""` when none was supplied.
    ///
    /// Because both a native-only prelude and `Prelude::new(pack, "")` return
    /// `""`, call [`Prelude::has_lua`] when you need to distinguish an absent
    /// Lua chunk from an explicit empty one.
    #[must_use]
    pub fn source(&self) -> &str {
        self.code.source.as_deref().unwrap_or("")
    }

    /// Returns `true` if this prelude carries a Lua source chunk, including an
    /// explicit empty chunk `""`.
    ///
    /// Returns `false` for preludes built with [`Prelude::native`]. Use this
    /// instead of checking `source().is_empty()` when deciding whether to load
    /// and execute a Lua chunk.
    #[must_use]
    pub fn has_lua(&self) -> bool {
        self.code.source.is_some()
    }

    /// Returns `true` if this prelude carries a [`NativePrelude`] opener.
    ///
    /// Use this check on public facades (such as `runvil-engine`) that do not
    /// re-export [`native_opener`]. Inside the Engine, call [`native_opener`]
    /// to borrow the opener itself.
    #[must_use]
    pub fn has_native(&self) -> bool {
        self.native.is_some()
    }
}

/// Borrows the [`NativePrelude`] opener attached to `prelude`, if present.
///
/// Returns `None` for Lua-only preludes created with [`Prelude::new`] without
/// [`Prelude::with_native`]. Intended for Engine internals (such as
/// `runvil-lua` when installing preludes into a section VM); this function is
/// kept off the `runvil-engine` facade so external callers see only
/// [`Prelude::has_native`].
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
