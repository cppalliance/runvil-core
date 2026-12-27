//! The runtime-agnostic Runvil tool vocabulary.
//!
//! Performing a tool call is the Harness's job. The Engine binds and
//! advertises tools as data and issues each call as an effect naming the
//! tool's stable identity ([`ToolId`]), whatever name the model saw the
//! tool under.
//!
//! The caller supplies a [`ToolCatalog`] of [`ToolDescriptor`] values and
//! keeps the implementations.

use std::fmt;
use std::sync::Arc;

use runvil_types::{Error, ToolDescriptor, ToolId, make_invalid_id_error};

/// A catalog of the tools a run may offer, given as `ToolDescriptor` values.
///
/// The caller builds the catalog from every Pack it can serve, declared
/// by the prompt or not, and keeps the tool implementations itself. The
/// catalog lists the tools of those Packs: the prompt's Lua calls one by
/// its [`ToolId`] unless the tool sets `model_only_call`, and a section
/// offers one to its model with `tools.offer`.
///
/// A run also uses tools outside the catalog: a section's adhoc tools, the
/// Engine's two discovery tools, and the model-only tools a Pack's render
/// adds.
///
/// Every tool in a catalog has a unique [`ToolId`]. Construction checks it,
/// and the [`get`](Self::get) lookup relies on that check.
///
/// Cloning is cheap, because all clones share one reference-counted list of
/// `ToolDescriptor` values.
#[derive(Clone, Default)]
#[non_exhaustive]
pub struct ToolCatalog {
    entries: Arc<[(ToolId, Arc<ToolDescriptor>)]>,
}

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
    /// Builds a catalog from `ToolDescriptor` values, keeping the order they are
    /// given in.
    ///
    /// This is the only place the catalog checks identities.
    ///
    /// # Errors
    /// Returns an [`InvalidValue`](runvil_types::ErrorCode::InvalidValue)
    /// error if a `ToolDescriptor` lacks a valid [`ToolId`] or two `ToolDescriptor`
    /// values share a [`ToolId`].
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

    /// Returns the shared descriptor for `id`, if one is in the catalog.
    ///
    /// The lookup scans the catalog entries one by one.
    #[must_use]
    pub fn get(&self, id: &ToolId) -> Option<&Arc<ToolDescriptor>> {
        self.entries
            .iter()
            .find_map(|(held, info)| (held == id).then_some(info))
    }

    /// Returns the catalog's `(ToolId, Arc<ToolDescriptor>)` entries in supplied
    /// order.
    #[must_use]
    pub fn tools(&self) -> &[(ToolId, Arc<ToolDescriptor>)] {
        &self.entries
    }
}

#[cfg(test)]
#[path = "tools-tests.rs"]
mod tests;
