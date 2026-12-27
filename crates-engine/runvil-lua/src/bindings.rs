//! Tool bindings, the per-binding output kind, the run's roster entries
//! and shared tool set, the Engine's discovery tools, the wire name a
//! model calls a tool by, adhoc tools, call counts, and section offers.

use std::collections::BTreeMap;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};

use runvil_engine_types::tools::ToolCatalog;
use runvil_types::{PackId, ToolDescriptor, ToolId};
use serde_json::Value as Json;

use crate::error::{self, Result};

/// How a bound tool's output resumes into Lua at the `tools.call` boundary.
///
/// Declared on the binding (from the tool info's `structured_output`), not
/// the tool implementation, so the caller's tool catalog decides how scripts
/// receive the output. The model tool loop never consults the kind (its
/// results are always added to the conversation as text).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ToolOutputKind {
    /// The output text resumes as a Lua string.
    #[default]
    Plain,
    /// The output text is JSON, parsed at dispatch and resumed as a Lua
    /// table through the serde boundary; invalid JSON is the tool's error.
    Structured,
}

/// One tool bound under the name its caller reaches it by, holding the
/// tool's data - its schema, description, output kind, whether it lists
/// tools, whether only a model may call it, whether a stop leaves its
/// calls running, whether it changes files, and whether an adhoc handler
/// ends `models.loop` - and never its implementation.
///
/// Run-time execution (schema preparation, script dispatch) reads the
/// binding alone; a call is issued as an effect naming the identity, and
/// performing it is the Harness's job.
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
    /// Binds `alias` to `id` and `info`.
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

    /// Returns whether `tools.adhoc` set `stop = true` on this tool.
    #[must_use]
    pub fn stop(&self) -> bool {
        self.stop
    }

    /// Returns the name the call reaches the tool by.
    #[must_use]
    pub fn alias(&self) -> &str {
        &self.alias
    }

    /// Returns the shared [`ToolDescriptor`].
    #[must_use]
    pub fn info(&self) -> &Arc<ToolDescriptor> {
        &self.info
    }

    /// Returns the tool's catalog description.
    #[must_use]
    pub fn description(&self) -> &str {
        &self.info.description
    }

    /// Returns the tool's id.
    #[must_use]
    pub fn id(&self) -> &ToolId {
        &self.id
    }

    /// Returns the JSON-Schema `object` the tool's arguments must match.
    #[must_use]
    pub fn schema(&self) -> &Json {
        &self.info.input_schema
    }

    /// Returns how a script-initiated `tools.call` resumes this binding's
    /// output.
    #[must_use]
    pub fn output_kind(&self) -> ToolOutputKind {
        if self.info.structured_output {
            ToolOutputKind::Structured
        } else {
            ToolOutputKind::Plain
        }
    }

    /// Returns whether the tool's output lists tools.
    #[must_use]
    pub fn describes_tools(&self) -> bool {
        self.info.describes_tools
    }

    /// Returns whether only a model may call the tool, so a script's
    /// `tools.call` refuses it.
    #[must_use]
    pub fn model_only_call(&self) -> bool {
        self.info.model_only_call
    }

    /// Returns whether a stop leaves a call to the tool in flight.
    #[must_use]
    pub fn survives_stop(&self) -> bool {
        self.info.survives_stop
    }

    /// Returns whether a call to the tool changes files.
    #[must_use]
    pub fn changes_files(&self) -> bool {
        self.info.changes_files
    }
}

/// How one roster Pack stands in its run, which the caller decides.
///
/// The two variants carry what the run needs of the Pack and nothing else,
/// so a Pack is either usable with a vendor or unavailable with a reason,
/// never both.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RosterEntry {
    /// The Pack can serve the run: the vendor the caller picked it from.
    Usable {
        /// The vendor, one segment, such as `runvil` or `acme`.
        vendor: String,
    },
    /// The Pack cannot serve the run: the reason, written for the model
    /// that reads the refusal.
    Unavailable {
        /// Why it cannot serve.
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

/// One prompt's tool set: the Packs that prompt declares, the run's roster,
/// and the run catalog. Nothing changes it during a run, so that prompt's
/// section VMs share one `Arc<ToolSet>`. Nothing in it is bound: each section
/// entry binds the tools it offers when it freezes its sets.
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
    /// Builds one prompt's tool set from the declared Packs in declaration
    /// order, the roster, and the run catalog.
    #[must_use]
    pub fn new(
        declared: Vec<PackId>,
        roster: BTreeMap<PackId, RosterEntry>,
        catalog: ToolCatalog,
    ) -> Self {
        Self::with_shared_roster(declared, Some(Arc::new(roster)), catalog)
    }

    /// Builds a prompt's tool set with the run's shared roster. A run
    /// without a roster has no entries to share.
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

    /// Returns the declared Packs in declaration order.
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

    /// Returns the run catalog.
    #[must_use]
    pub fn catalog(&self) -> &ToolCatalog {
        &self.catalog
    }

    /// Returns the vendor the caller reported for the Pack the tool `id`
    /// belongs to, `runvil` for the Engine's discovery tools, or `None`
    /// when the caller reported none, as for an adhoc tool or a Pack the
    /// roster lists as unable to serve.
    #[must_use]
    pub fn vendor_for(&self, id: &ToolId) -> Option<&str> {
        if DiscoveryTool::of(id).is_some() {
            return Some(DiscoveryTool::VENDOR);
        }
        self.roster().get(&id.pack()).and_then(RosterEntry::vendor)
    }
}

/// One of the Engine's two discovery tools, which join the end of a
/// section entry's Static Set when its Dynamic Set holds a tool: the model
/// finds Dynamic Set tools with the first and calls them with the second.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscoveryTool {
    /// `dynamic/search`, which the model calls as `GetDynamicTools`.
    Search,
    /// `dynamic/call`, which the model calls as `CallDynamicTool`.
    Call,
}

impl DiscoveryTool {
    /// Both discovery tools, in the order they join the Static Set.
    pub const ALL: [DiscoveryTool; 2] = [DiscoveryTool::Search, DiscoveryTool::Call];

    /// The vendor both discovery tools report.
    pub const VENDOR: &'static str = "runvil";

    /// The tool's id, under the reserved Pack id `dynamic`.
    #[must_use]
    pub fn id(self) -> &'static str {
        match self {
            DiscoveryTool::Search => "dynamic/search",
            DiscoveryTool::Call => "dynamic/call",
        }
    }

    /// The wire name the model calls the tool by.
    #[must_use]
    pub fn wire_name(self) -> &'static str {
        match self {
            DiscoveryTool::Search => "GetDynamicTools",
            DiscoveryTool::Call => "CallDynamicTool",
        }
    }

    /// The discovery tool whose id is `id`, if it is one.
    #[must_use]
    pub fn of(id: &ToolId) -> Option<DiscoveryTool> {
        static SEARCH_ID: LazyLock<ToolId> =
            LazyLock::new(|| ToolId::parse("dynamic/search").unwrap_or_else(|_| unreachable!()));
        static CALL_ID: LazyLock<ToolId> =
            LazyLock::new(|| ToolId::parse("dynamic/call").unwrap_or_else(|_| unreachable!()));
        if id == &*SEARCH_ID {
            Some(DiscoveryTool::Search)
        } else if id == &*CALL_ID {
            Some(DiscoveryTool::Call)
        } else {
            None
        }
    }
}

/// The adhoc tools `tools.adhoc` defined on a section VM, in definition
/// order.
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

    /// Returns whether an adhoc tool with `id` is registered.
    ///
    /// # Errors
    /// Returns an `Internal` failure if the registry is poisoned.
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

    /// Returns the binding of the adhoc tool whose id is `id`.
    ///
    /// # Errors
    /// Returns an `Internal` failure if the entries lock was poisoned.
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

/// Shared per-VM tool-call counts, keyed by tool id and seeded at 0 for
/// every id the installer was given.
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

    /// Ensures `id` is present in the map, seeding it at 0 when new.
    ///
    /// # Errors
    /// Returns an `Internal` failure if the mutex is poisoned.
    pub fn ensure(&self, id: &str) -> Result<()> {
        self.add(id, 0)
    }

    /// Increments the count for `id`, seeding it at 0 first when new.
    ///
    /// # Errors
    /// Returns an `Internal` failure if the mutex is poisoned.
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

/// Which of a section's two sets an offer feeds, or a frozen binding sits
/// in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OfferMode {
    /// The Static Set, which every round of the section sends.
    Static,
    /// The Dynamic Set, frozen beside the Static Set.
    Dynamic,
}

impl std::fmt::Display for OfferMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            OfferMode::Static => "Static Set",
            OfferMode::Dynamic => "Dynamic Set",
        })
    }
}

/// One tool a section's offers name, as the merge takes it: a catalog
/// tool as the run catalog describes it, or an adhoc tool under its
/// binding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OfferedTool {
    /// A catalog tool, with its id and shared catalog info.
    Catalog(ToolId, Arc<ToolDescriptor>),
    /// An adhoc tool, bound under its name.
    Adhoc(ToolBinding),
}

impl OfferedTool {
    /// Returns the tool's id.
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

/// The two sets a section entry froze at its first loop round
/// (`models.loop`): the one record of what its model
/// was shown.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RenderedTools {
    /// The Static Set: the tools every round of the section advertises.
    pub static_set: Vec<ToolBinding>,
    /// The Dynamic Set: the tools the section offered dynamically, which
    /// no round advertises.
    pub dynamic_set: Vec<ToolBinding>,
}

impl RenderedTools {
    /// Returns the binding either set holds under `wire_name`, with the set
    /// that holds it.
    #[must_use]
    pub fn binding(&self, wire_name: &str) -> Option<(&ToolBinding, OfferMode)> {
        [
            (&self.static_set, OfferMode::Static),
            (&self.dynamic_set, OfferMode::Dynamic),
        ]
        .into_iter()
        .find_map(|(set, mode)| {
            set.iter()
                .find(|binding| binding.alias() == wire_name)
                .map(|binding| (binding, mode))
        })
    }

    /// Returns the wire names of the `stop = true` tools in the Static Set, in
    /// Static Set order.
    #[must_use]
    pub(crate) fn stop_tool_names(&self) -> Vec<&str> {
        self.static_set
            .iter()
            .filter(|binding| binding.stop())
            .map(ToolBinding::alias)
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
                runvil_engine_types::packs::is_reserved(&id.pack()),
                "{} is not under a reserved Pack id",
                tool.id()
            );
        }
    }
}
