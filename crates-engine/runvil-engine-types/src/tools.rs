//! The runtime-agnostic Runvil tool vocabulary.
//!
//! Performing a tool call is the Harness's job. The Engine binds and
//! advertises tools as data and issues each call as an effect naming the
//! tool's stable identity ([`ToolId`]), whatever name the model saw the
//! tool under.
//!
//! The caller supplies a [`ToolCatalog`] of [`ToolDescriptor`] values and
//! keeps the implementations. [`ToolCallOrigin`] identifies who requested
//! each call and where.

use std::fmt;
use std::sync::Arc;

use runvil_types::{Error, ErrorCode, ToolCaller, ToolDescriptor, ToolId, make_invalid_id_error};
use serde::{Deserialize, Serialize};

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
    /// Returns an [`InvalidValue`](ErrorCode::InvalidValue)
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

/// Records who made one tool call and where.
///
/// It names the section whose Lua was running and the entry of that
/// section that made the call, and whether the section's
/// script or a model round asked for the call, with that round's model. A
/// log uses it to attribute the call. The application can use it to
/// apply different policy to the same tool depending on who called it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct ToolCallOrigin {
    /// The name of the section that made the call.
    pub section: String,
    caller: ToolCaller,
    /// The section entry that made the call: the value its Lua reads as
    /// `sys.id`, which differs between two entries of one section. An
    /// origin serialized without the field reads as `None`, and a `None` is
    /// left out when serializing.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entry: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    model: Option<String>,
}

impl<'de> Deserialize<'de> for ToolCallOrigin {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(rename = "ToolCallOrigin")]
        struct Wire {
            section: String,
            caller: ToolCaller,
            #[serde(default)]
            entry: Option<String>,
            #[serde(default)]
            model: Option<String>,
        }

        let wire = Wire::deserialize(deserializer)?;
        let mut origin = Self::new(wire.section, wire.caller);
        origin.entry = wire.entry;
        match wire.model {
            Some(name) => origin.with_model(name).map_err(serde::de::Error::custom),
            None => Ok(origin),
        }
    }
}

impl ToolCallOrigin {
    /// The origin of a call made by `caller` in the section named
    /// `section`, naming no entry and no model.
    #[must_use]
    pub fn new(section: impl Into<String>, caller: ToolCaller) -> ToolCallOrigin {
        ToolCallOrigin {
            section: section.into(),
            caller,
            entry: None,
            model: None,
        }
    }

    /// Names `entry` as the section entry that made the call.
    #[must_use]
    pub fn with_entry(mut self, entry: impl Into<String>) -> ToolCallOrigin {
        self.entry = Some(entry.into());
        self
    }

    /// Which kind of code asked for the call.
    #[must_use]
    pub fn caller(&self) -> ToolCaller {
        self.caller
    }

    /// The requesting model's name without its server namespace.
    /// Script calls and unnamed model calls return `None`.
    #[must_use]
    pub fn model(&self) -> Option<&str> {
        self.model.as_deref()
    }

    /// Names the model whose round requested the call.
    ///
    /// # Errors
    /// Returns [`ErrorCode::InvalidValue`] if a script requested the call.
    pub fn with_model(mut self, model: impl Into<String>) -> Result<Self, Error> {
        if self.caller != ToolCaller::Model {
            return Err(Error::from_text(
                ErrorCode::InvalidValue,
                "only a model tool call can name a requesting model",
            ));
        }
        self.model = Some(model.into());
        Ok(self)
    }
}

#[cfg(test)]
#[path = "tools-tests.rs"]
mod tests;
