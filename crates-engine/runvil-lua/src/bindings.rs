//! Data-only tool bindings, prompt-level tool metadata, roster entries, call
//! counters, and frozen model-visible tool sets.
//!
//! This module solves how the Engine and its callers describe, share, inspect,
//! and count tools without carrying tool implementations into Lua VMs or
//! runtime state. Reach for these types when wiring a prompt's catalog and
//! Pack roster into a VM, resolving a tool call's metadata and output mode,
//! tracking per-VM call counts, or inspecting the Static Set and Dynamic Set
//! frozen for a section's model loop.
//!
//! To apply dispatch rules to a tool call's answer, covering trust, listing,
//! and JSON parsing, use [`crate::prepare_dispatch`] or
//! [`crate::prepare_model_dispatch`] instead. To build or search the
//! underlying model-facing tool sets directly, use `runvil_tools`. This module
//! also re-exports [`DiscoveryTool`] and [`OfferMode`] from `runvil_tools` so
//! callers can name them through `runvil_lua`.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard};

use runvil_engine_types::tools::ToolCatalog;
use runvil_tools::BoundTool;
pub use runvil_tools::{DiscoveryTool, OfferMode};
use runvil_types::{PackId, ToolDescriptor, ToolId};
use serde_json::Value as Json;

use crate::error::{self, Result};

/// How a bound tool's output resumes into Lua after a script-initiated
/// `tools.call`.
///
/// Choose [`ToolOutputKind`] via the catalog descriptor's `structured_output`
/// flag (read through [`ToolBinding::output_kind`]) rather than inside a tool
/// implementation, so the caller's catalog controls the value Lua scripts see.
/// The model tool loop ignores this enum because model-issued tool results are
/// always delivered as text.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ToolOutputKind {
    /// The output text resumes verbatim as a Lua string.
    #[default]
    Plain,
    /// The output text is parsed as JSON at script dispatch and resumed as its
    /// decoded Lua value, including scalar JSON values.
    ///
    /// Invalid JSON fails the call with `ErrorCode::ToolOther` before
    /// `TOOL_CALL_SUCCEEDED` is emitted.
    Structured,
}

/// One tool's call-time metadata bound under the name callers invoke it by.
///
/// A [`ToolBinding`] carries only data (invocation alias, canonical
/// [`ToolId`], shared [`ToolDescriptor`], and adhoc `stop` flag) and holds no
/// executable handler. Runtime dispatch, schema preparation, and effect
/// emission read the binding alone; performing catalog tool calls emitted as
/// `Effect::ToolCall` is the Harness's responsibility, while adhoc handlers
/// run in Lua and discovery calls resolve in-Engine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolBinding {
    /// The name the call reaches the tool by: its wire name in a section's
    /// frozen sets, or the full id of a catalog tool a script calls.
    alias: String,
    /// The tool's canonical identity.
    id: ToolId,
    /// The tool's shared metadata.
    info: Arc<ToolDescriptor>,
    /// Whether `tools.adhoc` set `stop = true` on this tool.
    stop: bool,
}

impl ToolBinding {
    /// Creates a binding from an invocation `alias`, canonical tool `id`, and
    /// shared descriptor `info`, with `stop` initialized to `false`.
    ///
    /// Use this when binding a catalog tool or test double. Adhoc tools with
    /// `stop = true` have the flag set automatically during registration or
    /// when projected through [`RenderedTools::to_binding`] and
    /// [`RenderedTools::binding`].
    #[must_use]
    pub fn new(alias: impl Into<String>, id: ToolId, info: Arc<ToolDescriptor>) -> Self {
        Self {
            alias: alias.into(),
            id,
            info,
            stop: false,
        }
    }

    /// Sets whether an adhoc tool ends `models.loop` once its batch commits.
    #[must_use]
    pub(crate) fn with_stop(mut self, stop: bool) -> Self {
        self.stop = stop;
        self
    }

    /// Returns whether `tools.adhoc` declared this tool with `stop = true`.
    ///
    /// When `true`, an accepted model-issued call ends the section's
    /// `models.loop` once its turn commits. A rejected return (`(nil, reason)`
    /// or `(false, reason)`) continues the loop, and script calls via
    /// `tools.call` do not stop the loop. Always `false` for catalog tools and
    /// bindings created directly with [`ToolBinding::new`].
    #[must_use]
    pub fn stop(&self) -> bool {
        self.stop
    }

    /// Returns the name callers use to invoke this binding.
    ///
    /// In a section's frozen Static Set or Dynamic Set this is the wire name
    /// shown to the model; for a direct script call to a catalog tool this is
    /// the full tool ID. Use [`ToolBinding::id`] when you need the canonical
    /// identity across aliases.
    #[must_use]
    pub fn alias(&self) -> &str {
        &self.alias
    }

    /// Returns the shared [`ToolDescriptor`] behind this binding.
    ///
    /// Use this when you need to clone the `Arc` handle or read descriptor
    /// fields that [`ToolBinding`] does not expose as individual accessors.
    #[must_use]
    pub fn info(&self) -> &Arc<ToolDescriptor> {
        &self.info
    }

    /// Returns the tool's description from its [`ToolDescriptor`].
    #[must_use]
    pub fn description(&self) -> &str {
        &self.info.description
    }

    /// Returns the tool's canonical [`ToolId`].
    ///
    /// Prefer this over [`ToolBinding::alias`] for identity comparisons,
    /// vendor lookups, and call counting, since aliases can vary by binding.
    #[must_use]
    pub fn id(&self) -> &ToolId {
        &self.id
    }

    /// Returns the JSON Schema `object` describing the arguments this tool
    /// accepts.
    #[must_use]
    pub fn schema(&self) -> &Json {
        &self.info.input_schema
    }

    /// Returns how a script-initiated `tools.call` resumes this binding's
    /// output into Lua.
    ///
    /// Derived automatically from the descriptor's `structured_output` flag:
    /// `true` maps to [`ToolOutputKind::Structured`] and `false` maps to
    /// [`ToolOutputKind::Plain`]. Model-issued calls ignore this value.
    #[must_use]
    pub fn output_kind(&self) -> ToolOutputKind {
        if self.info.structured_output {
            ToolOutputKind::Structured
        } else {
            ToolOutputKind::Plain
        }
    }

    /// Returns whether this tool's output lists other tools.
    ///
    /// During a script-initiated call, untrusted output from a tool with this
    /// flag set bypasses `GuardNonce::wrap_owned` by policy and sets
    /// `ToolDispatch::listing` to `true` so the text passes verbatim
    /// (guard-nonce wrapping is currently disabled anyway). Trusted output is
    /// not marked as a listing.
    #[must_use]
    pub fn describes_tools(&self) -> bool {
        self.info.describes_tools
    }

    /// Returns whether calls to this tool are restricted to the model.
    ///
    /// This getter only reads `self.info.model_only_call`: script `tools.call`
    /// routing checks `info.model_only_call` directly on the catalog
    /// [`ToolDescriptor`] before constructing a [`ToolBinding`], refusing with
    /// `ErrorCode::ModelOnlyTool` when `true`. Returning `false` does not make
    /// a render-added non-catalog tool script-callable (it is still refused as
    /// unbound), and adhoc tools route before this flag is checked.
    #[must_use]
    pub fn model_only_call(&self) -> bool {
        self.info.model_only_call
    }

    /// Returns whether a caller-driven cooperative stop should leave in-flight
    /// calls to this tool running.
    ///
    /// This flag is a hint forwarded on `Effect::ToolCall` for caller-driven
    /// cooperative stops. Canceling through `CancelHandle` tears down every
    /// chain and withdraws every outstanding effect, including calls marked
    /// `survives_stop`.
    #[must_use]
    pub fn survives_stop(&self) -> bool {
        self.info.survives_stop
    }

    /// Returns whether calls to this tool are permitted to change files.
    ///
    /// Model-issued calls with this flag set are scheduled alone rather than
    /// in parallel with adjacent calls, and mutating file operations issued
    /// during a tool call are refused when this flag is `false`.
    #[must_use]
    pub fn changes_files(&self) -> bool {
        self.info.changes_files
    }
}

/// Availability status that the caller assigns to one Pack in a run's roster.
///
/// Each Pack is represented either as usable with its vendor or as unavailable
/// with a model-facing reason, preventing conflicting state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RosterEntry {
    /// The Pack can serve tool calls during the run.
    Usable {
        /// Single-segment vendor identifier reported for tools in this Pack,
        /// such as `runvil` or `acme`.
        vendor: String,
    },
    /// The Pack cannot serve tool calls during the run.
    Unavailable {
        /// Explanation written for the model that encounters the refusal.
        reason: String,
    },
}

impl RosterEntry {
    /// Returns the vendor when the Pack can serve the run.
    #[must_use]
    pub(crate) fn vendor(&self) -> Option<&str> {
        match self {
            RosterEntry::Usable { vendor } => Some(vendor),
            RosterEntry::Unavailable { .. } => None,
        }
    }
}

/// One prompt's immutable view of its declared Packs, the run's Pack roster,
/// and the run catalog.
///
/// Because nothing mutates a [`ToolSet`] during a run, every section VM for a
/// prompt can share one `Arc<ToolSet>`. Tools in a [`ToolSet`] are unbound;
/// each section binds the tools it actually offers when its first loop round
/// freezes its [`RenderedTools`].
#[derive(Debug, Clone, Default)]
pub struct ToolSet {
    /// The Packs the frontmatter declares, in declaration order.
    declared: Vec<PackId>,
    /// Every Pack the caller reports the run holds, with or without tools:
    /// one entry per Pack, holding its vendor when it can serve the run and
    /// the reason, written for the model, when it can't.
    roster: Option<Arc<BTreeMap<PackId, RosterEntry>>>,
    /// The run catalog: every catalog tool's `ToolDescriptor` by id, the handle
    /// the caller's context holds, which is what Lua sees.
    catalog: ToolCatalog,
}

impl ToolSet {
    /// Builds a prompt's tool set from its `declared` Packs, an owned Pack
    /// `roster`, and the run `catalog`.
    ///
    /// Wraps `roster` in a fresh `Some(Arc::new(roster))`. Choose
    /// [`ToolSet::with_shared_roster`] instead when multiple prompts share one
    /// roster allocation or when the run supplies no roster.
    #[must_use]
    pub fn new(
        declared: Vec<PackId>,
        roster: BTreeMap<PackId, RosterEntry>,
        catalog: ToolCatalog,
    ) -> Self {
        Self::with_shared_roster(declared, Some(Arc::new(roster)), catalog)
    }

    /// Builds a prompt's tool set from its `declared` Packs, an optional
    /// shared `roster`, and the run `catalog`.
    ///
    /// Pass `Some(arc)` to avoid duplicating a run-wide roster across prompts,
    /// or `None` when the run has no roster entries (lookups then treat the
    /// roster as empty). Choose [`ToolSet::new`] for the single-prompt case
    /// where you already hold an owned `BTreeMap`.
    #[must_use]
    pub fn with_shared_roster(
        declared: Vec<PackId>,
        roster: Option<Arc<BTreeMap<PackId, RosterEntry>>>,
        catalog: ToolCatalog,
    ) -> Self {
        Self {
            declared,
            roster,
            catalog,
        }
    }

    /// Returns the Packs declared by the prompt's frontmatter, in declaration
    /// order.
    #[must_use]
    pub fn declared(&self) -> &[PackId] {
        &self.declared
    }

    /// Returns every installed Pack the caller reports, each with its
    /// vendor when it can serve the run, or the reason, written for the
    /// model, when it cannot. Tests read it through `test_support`.
    #[must_use]
    pub(crate) fn roster(&self) -> &BTreeMap<PackId, RosterEntry> {
        static EMPTY: BTreeMap<PackId, RosterEntry> = BTreeMap::new();
        self.roster.as_deref().unwrap_or(&EMPTY)
    }

    /// Returns the run catalog mapping catalog tool IDs to their descriptors.
    #[must_use]
    pub fn catalog(&self) -> &ToolCatalog {
        &self.catalog
    }

    /// Returns the vendor responsible for tool `id`, if known.
    ///
    /// Engine discovery tools (see [`DiscoveryTool`]) always return
    /// `Some(DiscoveryTool::VENDOR)` (`runvil`), even on an empty or default
    /// [`ToolSet`]. All other IDs look up `id.pack()` in the roster and return
    /// the vendor when the Pack is [`RosterEntry::Usable`], or `None` for
    /// adhoc tools, unlisted Packs, and [`RosterEntry::Unavailable`] Packs.
    #[must_use]
    pub fn vendor_for(&self, id: &ToolId) -> Option<&str> {
        if DiscoveryTool::of(id).is_some() {
            return Some(DiscoveryTool::VENDOR);
        }
        self.roster().get(&id.pack()).and_then(RosterEntry::vendor)
    }
}

/// Shared registry of adhoc tools defined via `tools.adhoc` on one section VM,
/// stored in definition order.
///
/// Clones point to the same underlying registry. `Default` creates an empty
/// registry; entries are added automatically when a section's Lua code calls
/// `tools.adhoc`.
#[derive(Debug, Default, Clone)]
pub struct AdhocTools {
    entries: Arc<Mutex<Vec<ToolBinding>>>,
}

impl AdhocTools {
    fn lock(&self) -> Result<MutexGuard<'_, Vec<ToolBinding>>> {
        self.entries
            .lock()
            .map_err(|_| error::make_internal_error("adhoc tools registry was poisoned"))
    }

    /// Registers the adhoc tool `binding` binds.
    pub(crate) fn register(&self, binding: ToolBinding) -> Result<()> {
        self.lock()?.push(binding);
        Ok(())
    }

    /// Returns whether the adhoc tools mutex is not poisoned.
    pub(crate) fn check_live(&self) -> Result<()> {
        self.lock().map(drop)
    }

    /// Returns whether an adhoc tool with canonical `id` is registered,
    /// without cloning its [`ToolBinding`].
    ///
    /// Prefer this over [`AdhocTools::by_id`] when you only need to check
    /// presence.
    ///
    /// # Errors
    /// Returns an `Internal` error if the registry mutex is poisoned. No entry
    /// is modified, and the mutex remains poisoned for subsequent calls on
    /// clones of this registry.
    pub fn contains_id(&self, id: &ToolId) -> Result<bool> {
        Ok(self.lock()?.iter().any(|binding| binding.id() == id))
    }

    /// The registered descriptor holds the Pack and the entire remaining ID path.
    pub(crate) fn contains_name(&self, pack: &str, name: &str) -> Result<bool> {
        Ok(self.lock()?.iter().any(|binding| {
            let info = binding.info();
            info.pack() == Some(pack) && info.name() == name
        }))
    }

    /// Returns a cloned [`ToolBinding`] for the adhoc tool with canonical
    /// `id`, or `None` if no such tool is registered.
    ///
    /// Choose this over [`AdhocTools::contains_id`] when you need the tool's
    /// alias, descriptor, or `stop` flag.
    ///
    /// # Errors
    /// Returns an `Internal` error if the registry mutex is poisoned. No entry
    /// is modified, and the mutex remains poisoned for subsequent calls on
    /// clones of this registry.
    pub fn by_id(&self, id: &ToolId) -> Result<Option<ToolBinding>> {
        Ok(self
            .lock()?
            .iter()
            .find(|binding| binding.id() == id)
            .cloned())
    }

    /// Returns the binding of the adhoc tool whose wire name is `name`.
    ///
    /// # Errors
    /// Returns an `Internal` failure if the entries lock was poisoned.
    pub(crate) fn by_wire_name(&self, name: &str) -> Result<Option<ToolBinding>> {
        Ok(self
            .lock()?
            .iter()
            .find(|binding| binding.alias() == name)
            .cloned())
    }

    /// Calls `visit` with each registered adhoc tool's id without cloning full
    /// bindings or schemas.
    pub(crate) fn for_each_id(&self, mut visit: impl FnMut(&ToolId) -> Result<()>) -> Result<()> {
        let entries = self.lock()?;
        for binding in entries.iter() {
            visit(binding.id())?;
        }
        Ok(())
    }

    /// Snapshot only shared descriptors. Each adhoc id is `adhoc/` followed
    /// by its descriptor's single normalized name. Release the registry
    /// before sorting and before any Lua operation can run.
    pub(crate) fn descriptors(&self) -> Result<Vec<Arc<ToolDescriptor>>> {
        let mut tools: Vec<_> = self
            .lock()?
            .iter()
            .map(|binding| Arc::clone(binding.info()))
            .collect();
        tools.sort_unstable_by(|a, b| a.name().cmp(b.name()));
        Ok(tools)
    }

    /// Returns every adhoc tool's binding, in id order.
    pub(crate) fn bindings(&self) -> Result<Vec<ToolBinding>> {
        let mut bindings = self.lock()?.clone();
        bindings.sort_unstable_by(|left, right| left.id().cmp(right.id()));
        Ok(bindings)
    }

    #[cfg(test)]
    pub(crate) fn entries_handle(&self) -> Arc<Mutex<Vec<ToolBinding>>> {
        Arc::clone(&self.entries)
    }
}

/// Shared per-VM counter map keyed by tool ID string.
///
/// Clones share the same underlying map so VM helpers and runtime callers
/// observe the same counts. `Default` starts empty; seeding known tool IDs
/// at 0 happens when `SectionVm::install_tool_call_counts` installs
/// `tools.stats` (which the runtime runs lazily on the section's first tool
/// call).
#[derive(Debug, Clone, Default)]
pub struct ToolCallCounts {
    inner: Arc<Mutex<BTreeMap<String, u64>>>,
}

impl ToolCallCounts {
    /// Creates a counts map pre-seeded with 0 for every id.
    #[must_use]
    pub(crate) fn new(ids: impl IntoIterator<Item = String>) -> Self {
        let map: BTreeMap<String, u64> = ids.into_iter().map(|id| (id, 0)).collect();
        Self {
            inner: Arc::new(Mutex::new(map)),
        }
    }

    fn lock(&self) -> Result<MutexGuard<'_, BTreeMap<String, u64>>> {
        self.inner
            .lock()
            .map_err(|_| error::make_internal_error("tool call counts mutex was poisoned"))
    }

    /// Ensures `id` has an entry in the map, inserting 0 if absent and leaving
    /// existing counts unchanged.
    ///
    /// Choose this over [`ToolCallCounts::increment`] when registering a tool
    /// ID before any call occurs.
    ///
    /// # Errors
    /// Returns an `Internal` error if the mutex is poisoned. No count changes,
    /// and the mutex remains poisoned for subsequent calls on clones of this
    /// handle.
    pub fn ensure(&self, id: &str) -> Result<()> {
        self.add(id, 0)
    }

    /// Increments the call count for `id` by 1, inserting it at 0 first if
    /// absent.
    ///
    /// Choose this over [`ToolCallCounts::ensure`] to record a tool call.
    ///
    /// # Errors
    /// Returns an `Internal` error if the mutex is poisoned. No count changes,
    /// and the mutex remains poisoned for subsequent calls on clones of this
    /// handle.
    pub fn increment(&self, id: &str) -> Result<()> {
        self.add(id, 1)
    }

    /// Borrow the lookup key. Only a new counter needs its own copy.
    fn add(&self, id: &str, amount: u64) -> Result<()> {
        let mut map = self.lock()?;
        if let Some(count) = map.get_mut(id) {
            *count += amount;
        } else {
            map.insert(id.to_owned(), amount);
        }
        Ok(())
    }

    /// Returns the sum of all recorded tool-call counts without cloning the map.
    pub(crate) fn total(&self) -> Result<u64> {
        Ok(self.lock()?.values().sum())
    }

    /// Runs `f` over the locked counts map without cloning it.
    pub(crate) fn with_lock<R>(
        &self,
        f: impl FnOnce(&BTreeMap<String, u64>) -> Result<R>,
    ) -> Result<R> {
        let guard = self.lock()?;
        f(&guard)
    }
}

/// What one offer names: a tool by id, or a Pack, whose tools the render
/// expands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum OfferTarget {
    /// One tool, by id.
    Tool(ToolId),
    /// Every tool of a Pack, read when the section renders.
    Pack(PackId),
}

/// One resolved tool produced by a section's offers for merging into its
/// frozen Static Set or Dynamic Set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OfferedTool {
    /// A tool from the run catalog, carrying its canonical [`ToolId`] and
    /// shared [`ToolDescriptor`].
    Catalog(ToolId, Arc<ToolDescriptor>),
    /// An adhoc tool defined by `tools.adhoc`, carrying its [`ToolBinding`].
    Adhoc(ToolBinding),
}

impl OfferedTool {
    /// Returns the offered tool's canonical [`ToolId`] for both catalog and
    /// adhoc variants.
    #[must_use]
    pub fn id(&self) -> &ToolId {
        match self {
            OfferedTool::Catalog(id, _) => id,
            OfferedTool::Adhoc(binding) => binding.id(),
        }
    }
}

/// The failure of a poisoned section offers lock.
pub(crate) const OFFERS_POISONED: &str = "section offers lock was poisoned";

/// Unique (target, mode) pairs in the order the section offered them.
pub(crate) type Offers = Arc<Mutex<Vec<(OfferTarget, OfferMode)>>>;

/// Immutable record of the Static Set and Dynamic Set frozen when a section's
/// first `models.loop` round runs.
///
/// Wraps a [`runvil_tools::ToolSet`] alongside the canonical IDs of adhoc
/// tools offered with `stop = true`, so callers can inspect what the model was
/// shown and reconstruct [`ToolBinding`] values with their `stop` flags
/// intact.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RenderedTools {
    tools: runvil_tools::ToolSet,
    stop_ids: BTreeSet<ToolId>,
}

impl RenderedTools {
    /// Creates a frozen snapshot from a [`runvil_tools::ToolSet`] and the set
    /// of canonical IDs for adhoc tools declared with `stop = true`.
    ///
    /// Pass an empty `stop_ids` set when no offered adhoc tool sets
    /// `stop = true`.
    #[must_use]
    pub fn new(tools: runvil_tools::ToolSet, stop_ids: BTreeSet<ToolId>) -> Self {
        Self { tools, stop_ids }
    }

    /// Returns the underlying [`runvil_tools::ToolSet`] for operations owned
    /// by `runvil_tools`, such as advertising offers or resolving discovery
    /// calls.
    #[must_use]
    pub fn tools(&self) -> &runvil_tools::ToolSet {
        &self.tools
    }

    /// Returns the frozen Static Set bindings in advertised order.
    #[must_use]
    pub fn static_set(&self) -> &[BoundTool] {
        self.tools.static_set()
    }

    /// Returns the frozen Dynamic Set bindings in offer order.
    #[must_use]
    pub fn dynamic_set(&self) -> &[BoundTool] {
        self.tools.dynamic_set()
    }

    /// Returns whether `id` was offered in this section with `stop = true`.
    #[must_use]
    pub fn is_stop(&self, id: &ToolId) -> bool {
        self.stop_ids.contains(id)
    }

    /// Projects a [`BoundTool`] from this snapshot into a [`ToolBinding`],
    /// preserving its `stop` flag automatically via [`RenderedTools::is_stop`].
    ///
    /// Choose this over [`RenderedTools::binding`] when you already have a
    /// [`BoundTool`], such as while iterating [`RenderedTools::static_set`] or
    /// [`RenderedTools::dynamic_set`].
    #[must_use]
    pub fn to_binding(&self, bound: &BoundTool) -> ToolBinding {
        ToolBinding::new(
            bound.wire_name(),
            bound.id().clone(),
            Arc::clone(bound.descriptor()),
        )
        .with_stop(self.is_stop(bound.id()))
    }

    /// Looks up `wire_name` across both frozen sets and returns its
    /// [`ToolBinding`] (with `stop` preserved) alongside the [`OfferMode`] of
    /// the set that holds it, or `None` if neither set contains that name.
    ///
    /// Choose this over [`RenderedTools::to_binding`] when resolving a tool
    /// call by wire name.
    #[must_use]
    pub fn binding(&self, wire_name: &str) -> Option<(ToolBinding, OfferMode)> {
        let (bound, mode) = self.tools.binding(wire_name)?;
        Some((self.to_binding(bound), mode))
    }

    /// Returns the wire names of the `stop = true` tools in the Static Set, in
    /// Static Set order.
    #[must_use]
    pub(crate) fn stop_tool_names(&self) -> Vec<&str> {
        self.tools
            .static_set()
            .iter()
            .filter(|bound| self.stop_ids.contains(bound.id()))
            .map(BoundTool::wire_name)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    //! Tests for the tool binding built from a catalog tool info: the
    //! tool info's data is copied verbatim and its structured-output flag
    //! selects the binding's output kind. A catalog tool's wire name is its
    //! own when set and its default otherwise, and the tool set reads the run
    //! catalog and derives each tool's vendor from its Pack, `runvil` for the
    //! Engine's discovery tools. The discovery tools' ids stay under a
    //! reserved Pack id, so no vendor Pack can take the discovery namespace.

    use std::collections::BTreeMap;
    use std::sync::Arc;

    use runvil_engine_types::tools::ToolCatalog;
    use runvil_types::{PackId, ToolDescriptor, ToolId};
    use serde_json::json;

    use super::{DiscoveryTool, RosterEntry, ToolBinding, ToolCallCounts, ToolOutputKind, ToolSet};

    #[test]
    fn a_counter_keeps_its_key_and_value_across_reseeding() {
        let counts = ToolCallCounts::new(["web/fetch".to_owned(), "web/get".to_owned()]);
        let key = || {
            counts
                .with_lock(|map| Ok(map.get_key_value("web/fetch").map(|(k, _)| k.as_ptr())))
                .expect("live counters")
                .expect("seeded id")
        };
        let original = key();
        for _ in 0..10 {
            counts.increment("web/fetch").expect("existing id");
            counts.ensure("web/fetch").expect("reseed an existing id");
            counts.ensure("new/id").expect("seed another id");
        }
        assert_eq!(key(), original);
        counts
            .with_lock(|map| {
                assert_eq!(map.len(), 3);
                assert_eq!(map["web/fetch"], 10);
                assert_eq!(map["web/get"], 0);
                assert_eq!(map["new/id"], 0);
                Ok(())
            })
            .expect("live counters");
    }

    #[test]
    fn increment_seeds_a_missing_id_and_counts_it() {
        let counts = ToolCallCounts::default();
        counts
            .increment("std/read")
            .expect("increment seeds an id it was never given");
        let seen = counts
            .with_lock(|map| Ok(map.get("std/read").copied()))
            .expect("the counts mutex is not poisoned");
        assert_eq!(seen, Some(1));
    }

    fn fetch_id() -> ToolId {
        ToolId::parse("tools/fetch").expect("the id is valid")
    }

    /// A tool info for `tools/fetch`.
    fn tool_info(structured: bool) -> ToolDescriptor {
        fetch_id()
            .into_tool_info(
                "Fetch a page",
                json!({"type": "object", "properties": {"url": {"type": "string"}}}),
            )
            .with_structured_output(structured)
    }

    #[test]
    fn a_structured_tool_info_binds_with_structured_output() {
        let info = Arc::new(tool_info(true));
        let binding = ToolBinding::new("fetch_alias", fetch_id(), Arc::clone(&info));
        assert_eq!(binding.output_kind(), ToolOutputKind::Structured);
        assert_eq!(binding.alias(), "fetch_alias");
        assert_eq!(binding.id(), &fetch_id());
        assert_eq!(binding.description(), "Fetch a page");
        assert_eq!(binding.schema(), &info.input_schema);
    }

    #[test]
    fn a_plain_tool_info_binds_with_plain_output() {
        let binding = ToolBinding::new("fetch_alias", fetch_id(), Arc::new(tool_info(false)));
        assert_eq!(binding.output_kind(), ToolOutputKind::Plain);
    }

    #[test]
    fn a_new_tool_info_binds_callable_by_a_script() {
        assert!(
            !ToolBinding::new("fetch_alias", fetch_id(), Arc::new(tool_info(false)))
                .model_only_call(),
            "a tool info the Pack did not mark stays callable from a script"
        );
    }

    #[test]
    fn a_model_only_tool_info_binds_with_the_flag_set() {
        let info = tool_info(false).with_model_only_call(true);
        let binding = ToolBinding::new("fetch_alias", fetch_id(), Arc::new(info));
        assert!(
            binding.model_only_call(),
            "the binding carries the catalog's refusal"
        );
    }

    #[test]
    fn the_test_seam_overrides_only_the_description() {
        let info = tool_info(true);
        let binding = ToolBinding::for_test("fetch_alias", "test double", fetch_id(), &info);
        assert_eq!(binding.description(), "test double");
        assert_eq!(
            binding.output_kind(),
            ToolOutputKind::Structured,
            "the output kind still follows the tool info"
        );
    }

    #[test]
    fn a_catalog_tools_wire_name_is_its_own_when_set_and_its_default_otherwise() {
        let info = tool_info(false);
        assert_eq!(info.effective_wire_name(), "tools_fetch");
        assert_eq!(info.with_wire_name("fetch").effective_wire_name(), "fetch");
        let dotted = ToolId::parse("gh/issues.list")
            .expect("the id is valid")
            .into_tool_info("List issues", json!({ "type": "object" }));
        assert_eq!(
            dotted.effective_wire_name(),
            "gh_issues_list",
            "both `/` and `.` turn into `_`"
        );
    }

    #[test]
    fn the_tool_set_reads_the_catalog_and_takes_each_tools_vendor_from_its_pack() {
        let pack = |name: &str| PackId::parse(name).expect("the Pack id is valid");
        let id = |id: &str| ToolId::parse(id).expect("the id is valid");
        let set = ToolSet::new(
            Vec::new(),
            BTreeMap::from([(
                pack("tools"),
                RosterEntry::Usable {
                    vendor: "acme".to_owned(),
                },
            )]),
            ToolCatalog::new([tool_info(false)]).expect("one tool"),
        );
        assert_eq!(
            set.catalog()
                .get(&id("tools/fetch"))
                .map(|info| info.description.as_str()),
            Some("Fetch a page")
        );
        assert_eq!(set.vendor_for(&id("tools/fetch")), Some("acme"));
        assert_eq!(
            set.vendor_for(&id("tools/rendered_only")),
            Some("acme"),
            "a tool outside the catalog reports its Pack's vendor"
        );
        assert_eq!(
            set.vendor_for(&id("adhoc/grab")),
            None,
            "an adhoc tool reports none"
        );
        assert_eq!(
            set.vendor_for(&id("web/fetch")),
            None,
            "a Pack with no vendor reports none"
        );
        for discovery in ["dynamic/search", "dynamic/call"] {
            assert_eq!(
                ToolSet::default().vendor_for(&id(discovery)),
                Some("runvil")
            );
            assert_eq!(
                set.vendor_for(&id(discovery)),
                Some("runvil"),
                "the Engine's discovery tool {discovery} reports runvil"
            );
        }
    }

    #[test]
    fn every_discovery_tool_id_sits_under_a_reserved_pack() {
        for tool in DiscoveryTool::ALL {
            let id = ToolId::parse(tool.id()).expect("a discovery tool id is a valid tool id");
            assert!(
                runvil_types::is_reserved_pack_id(&id.pack()),
                "{} is not under a reserved Pack id",
                tool.id()
            );
        }
    }
}
