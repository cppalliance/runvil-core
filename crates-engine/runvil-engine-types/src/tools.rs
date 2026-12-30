//! Immutable catalog of caller-supplied tool metadata for a Runvil run.
//!
//! Reach for this module when assembling the [`ToolCatalog`] of
//! [`ToolDescriptor`] values that a run can offer (for example, to pass into
//! `RunParams::with_tools`) or when looking up a catalog entry by its stable
//! [`ToolId`]. Performing a tool call belongs to the Harness: the Engine
//! binds and advertises tools strictly as data and issues each call as an
//! effect carrying the tool's [`ToolId`], regardless of what wire name the
//! model saw.
//!
//! Pick something else for adjacent tasks:
//!
//! - Use [`ToolDescriptor`] and [`ToolId`] from `runvil_types` directly to
//!   construct, validate, or inspect individual tool descriptions and schemas.
//! - Tools outside the catalog - a section's adhoc tools, the Engine's two
//!   discovery tools (`dynamic/search` and `dynamic/call`), and model-only
//!   tools added by a Pack's render - are bound during section execution
//!   rather than stored in [`ToolCatalog`].
//! - Implementing or executing tool backends happens in the Harness, outside
//!   this crate.

use std::fmt;
use std::sync::Arc;

use runvil_types::{Error, ToolDescriptor, ToolId, make_invalid_id_error};

/// Ordered, immutable collection of unique [`ToolDescriptor`] values keyed by
/// [`ToolId`] for a run.
///
/// The caller builds one catalog from the tools of every Pack it can serve,
/// whether the prompt declares them or not, and keeps the tool
/// implementations itself. During a run, prompt Lua calls catalog tools by
/// [`ToolId`] unless `model_only_call` is set on the descriptor (in which
/// case script calls are rejected), and a section offers catalog tools to its
/// model with `tools.offer` or `tools.offer_dynamic`.
///
/// Other tools used in a run live outside the catalog: a section's adhoc
/// tools, the Engine's two discovery tools (`dynamic/search` and
/// `dynamic/call`), and model-only tools added by a Pack's render.
///
/// [`Self::new`] validates each descriptor's [`ToolId`] and rejects
/// duplicates, and [`Self::get`] relies on that invariant. Reserved Pack IDs
/// (`adhoc`, `dynamic`, and `engine`) are checked later during the run's first
/// step when it checks its requirements (even if no prompt declares that
/// Pack) rather than by [`Self::new`].
///
/// [`ToolCatalog`] is `#[non_exhaustive]`; build one with [`Self::new`] or
/// [`Self::default`] (which yields an empty catalog). [`Clone`] is cheap
/// because clones share one reference-counted slice.
#[derive(Clone, Default)]
#[non_exhaustive]
pub struct ToolCatalog {
    entries: Arc<[(ToolId, Arc<ToolDescriptor>)]>,
}

/// Formats the catalog as `ToolCatalog { ids: [...] }`, listing only each
/// entry's [`ToolId`] in stored order and omitting descriptions and schemas
/// so logs stay compact.
impl fmt::Debug for ToolCatalog {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        struct Ids<'a>(&'a [(ToolId, Arc<ToolDescriptor>)]);
        impl fmt::Debug for Ids<'_> {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.debug_list()
                    .entries(self.0.iter().map(|(id, _)| id))
                    .finish()
            }
        }
        formatter
            .debug_struct("ToolCatalog")
            .field("ids", &Ids(&self.entries))
            .finish()
    }
}

impl ToolCatalog {
    /// Builds a validated catalog from `tools`, preserving their input order.
    ///
    /// This is the only place [`ToolCatalog`] validates and deduplicates
    /// identities. Each descriptor is parsed via [`ToolId::from_tool_info`],
    /// and every entry is wrapped in an [`Arc`] so cloning the catalog and
    /// sharing descriptors stay cheap. Pass an empty iterator (or use
    /// [`Self::default`]) to build an empty catalog.
    ///
    /// Reserved Pack IDs (`adhoc`, `dynamic`, and `engine`) are accepted here
    /// and reported later as `RequirementsUnmet` when the run checks its
    /// requirements.
    ///
    /// # Errors
    /// Returns [`ErrorCode::InvalidValue`](runvil_types::ErrorCode::InvalidValue)
    /// (with the rejected name in `ErrorFact::Name`) on the first descriptor
    /// that lacks a valid [`ToolId`] (for example, `pack` is `None`, `pack`
    /// contains `'/'`, or `"<pack>/<name>"` fails [`ToolId::parse`]) or
    /// repeats an earlier descriptor's [`ToolId`]. No existing catalog is
    /// affected, and retrying with corrected descriptors is safe.
    pub fn new(tools: impl IntoIterator<Item = ToolDescriptor>) -> Result<Self, Error> {
        // The duplicate check and the ordered result share the same owned IDs.
        let mut entries = indexmap::IndexMap::new();
        for tool in tools {
            let id = ToolId::from_tool_info(&tool)?;
            match entries.entry(id) {
                indexmap::map::Entry::Occupied(held) => {
                    let text = held.key().to_string();
                    return Err(make_invalid_id_error(
                        format!("duplicate tool identity `{text}` in the tool catalog"),
                        &text,
                    ));
                }
                indexmap::map::Entry::Vacant(slot) => {
                    slot.insert(Arc::new(tool));
                }
            }
        }
        Ok(Self {
            entries: Arc::from_iter(entries),
        })
    }

    /// Looks up the shared descriptor for `id`, returning `None` if the
    /// catalog does not contain it.
    ///
    /// Performs a linear scan over the stored entries in insertion order and
    /// relies on [`Self::new`] having enforced unique IDs. Call [`Arc::clone`]
    /// on the returned reference if you need an owned handle. Reach for
    /// [`Self::tools`] instead when iterating over every entry.
    #[must_use]
    pub fn get(&self, id: &ToolId) -> Option<&Arc<ToolDescriptor>> {
        self.entries
            .iter()
            .find_map(|(held, info)| (held == id).then_some(info))
    }

    /// Borrows all catalog entries as `(ToolId, Arc<ToolDescriptor>)` pairs
    /// in the order supplied to [`Self::new`].
    ///
    /// Reach for this when iterating, serializing, or building indexes over
    /// the whole catalog. Use [`Self::get`] for a single lookup by [`ToolId`].
    #[must_use]
    pub fn tools(&self) -> &[(ToolId, Arc<ToolDescriptor>)] {
        &self.entries
    }
}

#[cfg(test)]
#[path = "tools-tests.rs"]
mod tests;
