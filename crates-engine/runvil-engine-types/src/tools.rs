//! The runtime-agnostic Runvil tool vocabulary.
//!
//! Performing a tool call is the Harness's job. The Engine binds and
//! advertises tools as data and issues each call as an effect naming the
//! tool's stable identity ([`ToolId`]), whatever name the model saw the
//! tool under.
//!
//! This module holds vocabulary only: the implementation-free
//! [`ToolInfo`] and the caller-supplied [`ToolCatalog`] of `ToolInfo` values,
//! trusted output ([`ToolOutput`], [`OutputTrust`]), and a call's
//! [`ToolCallOrigin`]. The implementation
//! trait behind a tool info (`Pack`) is the Plugin contract's, in
//! `runvil-plugin`, which the `plugin-*` crates implement; the prompt
//! parser and the executor sit in their own crates and depend on
//! `runvil-engine-types`.

use std::fmt;
use std::str::FromStr;
use std::sync::Arc;

pub use runvil_types::ToolInfo;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{Error, ErrorCode};
use crate::names::{GlobalName, make_invalid_id_error};
use crate::packs::PackId;

/// Identifies a tool by its Pack's local name and the Pack's own segments.
///
/// A tool id is a [`GlobalName`] of two or more segments, such as
/// `web/fetch`. The first segment is a Pack's id, or `adhoc` or `dynamic` for
/// a tool the Engine holds, which are the reserved Pack ids no Pack may
/// take. The last segment is the tool's own name. For example, `web/fetch`
/// comes from `web`.
///
/// The tool id stays its identity under whatever wire name a model request
/// uses for it. A model calls a tool by its wire name, which the Pack or a
/// render sets and which otherwise comes from the id, and a call under any
/// wire name reaches the tool this id names.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[non_exhaustive]
pub struct ToolId(GlobalName);

impl ToolId {
    /// Parses a tool id of two or more segments (`pack/name`).
    ///
    /// # Errors
    /// Returns an [`InvalidValue`](crate::error::ErrorCode::InvalidValue)
    /// error when the id has fewer than two segments, is empty or has an
    /// empty segment, a segment contains a control byte, or a segment
    /// contains any other character outside the set of lowercase ASCII
    /// letters, digits, `-`, `_`, and `.`.
    pub fn parse(id: &str) -> Result<ToolId, Error> {
        let invalid =
            |reason: &str| make_invalid_id_error(format!("invalid tool id: {reason}"), id);
        let name = GlobalName::validate(id).map_err(invalid)?;
        if name.segments().len() < 2 {
            return Err(invalid(
                "a tool id has two or more segments, its Pack's name first, such as `web/fetch`",
            ));
        }
        Ok(ToolId(name))
    }

    /// Returns the tool's name: the last segment, such as `fetch` in
    /// `web/fetch`.
    #[must_use]
    pub fn name(&self) -> &str {
        let segments = self.0.segments();
        &segments[segments.len() - 1]
    }

    /// Returns the id of the Pack that contributed this tool, or the
    /// `adhoc` or `dynamic` id of a tool the Engine holds.
    ///
    /// It is the tool id's first segment, validated when the tool id was
    /// parsed. This method reuses that validation and builds the
    /// [`PackId`] directly.
    #[must_use]
    pub fn pack(&self) -> PackId {
        PackId::from_segment(&self.0.segments()[0])
    }

    /// Parses the [`ToolId`] of `info` from its `pack` and `name`.
    ///
    /// # Errors
    /// Returns an [`InvalidValue`](crate::error::ErrorCode::InvalidValue)
    /// error when `info.pack` is `None` or contains `'/'`, or when
    /// `"<pack>/<name>"` is not a valid [`ToolId`].
    pub fn from_tool_info(info: &ToolInfo) -> Result<ToolId, Error> {
        let qualified = info.qualified_name();
        let Some(pack) = info.pack.as_deref() else {
            return Err(make_invalid_id_error(
                "invalid tool id: a tool in a Pack or catalog must set `pack`".to_owned(),
                &qualified,
            ));
        };
        if pack.contains('/') {
            return Err(make_invalid_id_error(
                "invalid tool id: `pack` is one segment, such as `web`, with no '/'".to_owned(),
                &qualified,
            ));
        }
        ToolId::parse(&qualified)
    }

    /// Builds a [`ToolInfo`] from this id, setting `pack` to its first
    /// segment and `name` to the remaining segment path.
    #[must_use]
    pub fn into_tool_info(self, description: impl Into<String>, input_schema: Value) -> ToolInfo {
        let segments = self.0.segments();
        ToolInfo::new(segments[1..].join("/"), description, input_schema)
            .with_pack(segments[0].clone())
    }
}

impl PackId {
    /// Returns whether `tool` belongs to this Pack.
    ///
    /// A tool belongs to a Pack when the tool id's first segment is the
    /// Pack's id, so `web/fetch` belongs to `web`. Every tool a Pack
    /// contributes belongs to it. The caller must check this when it
    /// assembles the run's catalog.
    #[must_use]
    pub fn contains(&self, tool: &ToolId) -> bool {
        tool.0.segments()[0] == *self.0
    }
}

impl FromStr for ToolId {
    type Err = Error;

    fn from_str(id: &str) -> Result<ToolId, Error> {
        ToolId::parse(id)
    }
}

impl fmt::Display for ToolId {
    /// Formats the id in its canonical slash-separated form, such as
    /// `web/fetch`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl Serialize for ToolId {
    /// Serializes the id as a single slash-separated string.
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for ToolId {
    /// Deserializes the id from its slash-separated string.
    ///
    /// The string is validated with the same rules as `ToolId::parse`. An
    /// invalid string is a deserialization error.
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = <String as Deserialize>::deserialize(deserializer)?;
        ToolId::parse(&text).map_err(serde::de::Error::custom)
    }
}

/// A catalog of the tools a run may offer, given as `ToolInfo` values.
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
/// `ToolInfo` values.
#[derive(Clone, Default)]
#[non_exhaustive]
pub struct ToolCatalog {
    entries: Arc<[(ToolId, Arc<ToolInfo>)]>,
}

impl fmt::Debug for ToolCatalog {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        struct Ids<'a>(&'a [(ToolId, Arc<ToolInfo>)]);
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
    /// Builds a catalog from `ToolInfo` values, keeping the order they are
    /// given in.
    ///
    /// This is the only place the catalog checks identities.
    ///
    /// # Errors
    /// Returns an [`InvalidValue`](crate::error::ErrorCode::InvalidValue)
    /// error if a `ToolInfo` lacks a valid [`ToolId`] or two `ToolInfo`
    /// values share a [`ToolId`].
    pub fn new(tools: impl IntoIterator<Item = ToolInfo>) -> Result<Self, Error> {
        let mut seen = std::collections::BTreeSet::new();
        let mut entries = Vec::new();
        for tool in tools {
            let id = ToolId::from_tool_info(&tool)?;
            if !seen.insert(id.clone()) {
                let text = id.to_string();
                return Err(make_invalid_id_error(
                    format!("duplicate tool identity `{text}` in the tool catalog"),
                    &text,
                ));
            }
            entries.push((id, Arc::new(tool)));
        }
        Ok(Self {
            entries: Arc::from(entries),
        })
    }

    /// Returns the shared tool info for `id`, if one is in the catalog.
    ///
    /// The lookup scans the catalog entries one by one.
    #[must_use]
    pub fn get(&self, id: &ToolId) -> Option<&Arc<ToolInfo>> {
        self.entries
            .iter()
            .find_map(|(held, info)| (held == id).then_some(info))
    }

    /// Returns the catalog's `(ToolId, Arc<ToolInfo>)` entries in supplied
    /// order.
    #[must_use]
    pub fn tools(&self) -> &[(ToolId, Arc<ToolInfo>)] {
        &self.entries
    }
}

/// Whether a tool's output is trusted or must be treated as untrusted data.
///
/// Every [`ToolOutput`] carries a trust level, so it cannot be forgotten. An
/// [`OutputTrust::Untrusted`] result is nonce-wrapped before it can reach
/// model input. A run log records the level as `trusted` or `untrusted`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum OutputTrust {
    /// The output was produced by trusted, first-party code.
    Trusted,
    /// The output contains external data that an attacker could influence.
    Untrusted,
}

/// Holds the text a successful tool call returns, with its trust level.
///
/// Build one with [`ToolOutput::trusted`] or [`ToolOutput::untrusted`]. The
/// trust level travels with the text, so code that handles the output reads
/// the level from the output itself.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ToolOutput {
    text: String,
    trust: OutputTrust,
}

impl ToolOutput {
    /// Builds a trusted output whose text is added to model input verbatim.
    #[must_use]
    pub fn trusted(text: impl Into<String>) -> ToolOutput {
        ToolOutput {
            text: text.into(),
            trust: OutputTrust::Trusted,
        }
    }

    /// Builds an untrusted output that is nonce-wrapped before reaching a model.
    #[must_use]
    pub fn untrusted(text: impl Into<String>) -> ToolOutput {
        ToolOutput {
            text: text.into(),
            trust: OutputTrust::Untrusted,
        }
    }

    /// Borrows the output text.
    #[must_use]
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Returns whether the output is trusted or untrusted.
    #[must_use]
    pub fn trust(&self) -> OutputTrust {
        self.trust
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

/// Which kind of code asked for one tool call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ToolCaller {
    /// The section's own Lua called the tool through `tools.call`.
    Script,
    /// A model round requested the call.
    Model,
}

#[cfg(test)]
#[path = "tools-tests.rs"]
mod tests;
