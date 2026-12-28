//! Plugin installation, ordered Pack registration, and cold-path catalog queries.

use std::collections::BTreeMap;
use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::Arc;

use host_plugin_loader::{
    Plugin, PluginReport, load_plugin_dir_with, load_plugin_file_with, load_plugin_with,
    pack_failure,
};
use host_resources::HostResources;
use runvil_plugin::{PackDescriptor, detail::BuiltinPack};
use runvil_plugin_sys::PluginEntry;
use runvil_types::{Error, ErrorCode, ErrorFact, PackId, ToolDescriptor, is_reserved_pack_id};
use serde_json::Value;

/// Reason reported when a Pack panics in `catalog`.
const CATALOG_PANICKED: &str = "the Pack panicked in catalog";

/// Private position in a [`PluginSet`]'s loaded `Plugin` slice.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PluginSlot(pub(crate) usize);

/// One installed Pack entry in [`PackTable`].
#[derive(Clone)]
pub(crate) struct Installed {
    pub(crate) id: PackId,
    pub(crate) info: PackDescriptor,
    pub(crate) slot: PluginSlot,
}

/// Frozen Pack definitions keyed by fully qualified name (`vendor/name`).
#[derive(Default, Clone)]
pub(crate) struct PackTable {
    installed: BTreeMap<Arc<str>, Installed>,
}

impl fmt::Debug for PackTable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PackTable")
            .field(
                "packs",
                &fmt::from_fn(|f| f.debug_list().entries(self.installed.keys()).finish()),
            )
            .finish()
    }
}

impl PackTable {
    fn insert(&mut self, info: &PackDescriptor, slot: PluginSlot) -> Result<(), Error> {
        let fqn = info.fqn.as_ref();
        let id = info.pack_id().ok_or_else(|| {
            make_refusal_error(
                "invalid_fqn",
                format!("Pack fully qualified name `{fqn}` is not a vendor/name pair"),
                fqn,
            )
        })?;
        if self.installed.contains_key(fqn) {
            return Err(make_refusal_error(
                "duplicate_pack",
                format!("Pack `{fqn}` is already in the registry"),
                fqn,
            ));
        }
        if is_reserved_pack_id(&id) {
            return Err(make_refusal_error(
                "reserved_pack_id",
                format!("Pack `{fqn}` cannot take the Pack id {id}, which the Engine reserves"),
                fqn,
            ));
        }
        if let Some(builtin) = BuiltinPack::ALL
            .into_iter()
            .map(BuiltinPack::fqn)
            .find(|held_fqn| {
                held_fqn
                    .split_once('/')
                    .is_some_and(|(_, name)| name == id.as_str())
            })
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
        if let Some((holder, _)) = self.installed.iter().find(|(_, entry)| entry.id == id) {
            return Err(make_refusal_error(
                "pack_id_taken",
                format!("Pack `{fqn}` cannot take the Pack id {id}, which `{holder}` holds"),
                fqn,
            ));
        }
        self.installed.insert(
            Arc::clone(&info.fqn),
            Installed {
                id,
                info: info.clone(),
                slot,
            },
        );
        Ok(())
    }

    fn selected(&self, remap: &[Option<PluginSlot>]) -> Self {
        let installed = self
            .installed
            .iter()
            .filter_map(|(key, entry)| {
                let slot = remap[entry.slot.0]?;
                Some((
                    Arc::clone(key),
                    Installed {
                        slot,
                        ..entry.clone()
                    },
                ))
            })
            .collect();
        Self { installed }
    }

    /// Looks up a Pack by exact `vendor/name` when `pack` contains `'/'`, or
    /// by `PackId` when bare.
    pub(crate) fn lookup(&self, pack: &str) -> Option<&Installed> {
        if pack.contains('/') {
            self.installed.get(pack)
        } else {
            self.installed
                .values()
                .find(|entry| entry.id.as_str() == pack)
        }
    }
}

/// Model-independent tool schemas and optional Pack notes returned by
/// [`PluginSet::pack_catalog`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PackCatalog {
    /// Tool descriptors advertised by the Pack before model rendering.
    pub tools: Vec<ToolDescriptor>,
    /// Optional Pack documentation returned alongside the catalog (for example
    /// from `RV_PACK_HELP`).
    pub notes: Option<String>,
}

/// Immutable Plugin loads and accepted Packs shared across Hosts.
/// Keep the set alive to keep dynamic libraries loaded.
pub struct PluginSet {
    pub(crate) plugins: Vec<Arc<Plugin>>,
    // Local slots index compact attachment arrays. Manifests identify loads
    // by their positions before any selection, including nested selections.
    installation_slots: Vec<usize>,
    pub(crate) resources: HostResources,
    pub(crate) packs: PackTable,
}

impl fmt::Debug for PluginSet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PluginSet")
            .field("plugins", &self.plugins)
            .field("packs", &self.packs)
            .finish_non_exhaustive()
    }
}

impl PluginSet {
    /// Starts an empty Plugin installation.
    #[must_use]
    pub fn builder() -> PluginSetBuilder {
        PluginSetBuilder {
            steps: Vec::new(),
            resources: HostResources::new(),
        }
    }

    /// Returns the installation's default `HostResources`.
    #[must_use]
    pub fn resources(&self) -> &HostResources {
        &self.resources
    }

    /// Distinct C Plugin loads in installation order, including Plugins that
    /// offered zero Packs.
    #[must_use]
    pub fn plugins(&self) -> &[Arc<Plugin>] {
        &self.plugins
    }

    /// Pairs each visible load with its original installation position.
    /// Positions can have gaps after selection and are local to one installation.
    pub fn plugin_slots(&self) -> impl Iterator<Item = (usize, &Arc<Plugin>)> {
        self.installation_slots.iter().copied().zip(&self.plugins)
    }

    /// Accepted Packs in fully qualified name order.
    pub fn packs(&self) -> impl Iterator<Item = &PackDescriptor> {
        self.packs.installed.values().map(|entry| &entry.info)
    }

    /// Finds an installed Pack descriptor by `vendor/name` or bare Pack id.
    #[must_use]
    pub fn pack(&self, pack: &str) -> Option<&PackDescriptor> {
        self.packs.lookup(pack).map(|entry| &entry.info)
    }

    /// Returns `(installation_position, plugin)` in [`Self::plugin_slots`] when `pack`
    /// (`vendor/name` or bare Pack id) is installed.
    #[must_use]
    pub fn pack_plugin(&self, pack: &str) -> Option<(usize, &Arc<Plugin>)> {
        let PluginSlot(slot) = self.packs.lookup(pack)?.slot;
        Some((self.installation_slots[slot], &self.plugins[slot]))
    }

    /// Queries the model-independent catalog and resolved Pack documentation
    /// for `pack` (`vendor/name` or bare Pack id) without attaching a Host or
    /// starting a run.
    ///
    /// # Errors
    /// Returns `NotFound` when `pack` is not installed, or `ToolOther` when
    /// the catalog query failed or panicked.
    pub fn pack_catalog(&self, pack: &str) -> Result<PackCatalog, Error> {
        let Some(installed) = self.packs.lookup(pack) else {
            return Err(not_found_pack_error(pack));
        };
        let (tools, notes) = catch_unwind(AssertUnwindSafe(|| {
            self.plugins[installed.slot.0].catalog(&installed.info.fqn)
        }))
        .map_err(|_| Error::from_text(ErrorCode::ToolOther, CATALOG_PANICKED))??;
        Ok(PackCatalog {
            tools,
            notes: notes.filter(|s| !s.is_empty()),
        })
    }

    /// Queries optional Markdown documentation for `pack` (`vendor/name` or
    /// bare Pack id) without starting a run: nonempty `PackDescriptor::help`
    /// takes precedence over `RV_PACK_HELP` Pack notes.
    ///
    /// # Errors
    /// Returns `NotFound` when `pack` is not installed.
    pub fn pack_help(&self, pack: &str) -> Result<Option<String>, Error> {
        let Some(installed) = self.packs.lookup(pack) else {
            return Err(not_found_pack_error(pack));
        };
        if let Some(declared) = installed.info.help.as_deref().filter(|s| !s.is_empty()) {
            return Ok(Some(declared.to_owned()));
        }
        match self.pack_catalog(&installed.info.fqn) {
            Ok(catalog) => Ok(catalog.notes),
            Err(error) => {
                tracing::debug!(pack = %installed.info.fqn, %error, "pack catalog help query failed");
                Ok(None)
            }
        }
    }

    /// Queries optional Markdown authoring notes for `tool` inside `pack`
    /// (`vendor/name` or bare Pack id) without starting a run.
    ///
    /// # Errors
    /// Returns `NotFound` when `pack` is not installed, or `Ok(None)` when no
    /// per-tool notes exist or the query is unsupported.
    pub fn tool_help(&self, pack: &str, tool: &str) -> Result<Option<String>, Error> {
        let Some(installed) = self.packs.lookup(pack) else {
            return Err(not_found_pack_error(pack));
        };
        let query = || self.plugins[installed.slot.0].help(&installed.info.fqn, tool);
        Ok(catch_unwind(AssertUnwindSafe(query))
            .ok()
            .and_then(Result::ok)
            .flatten()
            .filter(|text| !text.is_empty()))
    }

    pub(crate) fn selected_view(&self, names: &[String]) -> Result<Arc<Self>, Error> {
        for name in names {
            if self.plugins.iter().filter(|p| p.name() == name).count() != 1 {
                return Err(Error::setup(
                    "plugins",
                    format!("expected one installed Plugin named {name}"),
                ));
            }
        }
        let mut plugins = Vec::new();
        let mut installation_slots = Vec::new();
        let remap: Vec<_> = self
            .plugin_slots()
            .map(|(original, plugin)| {
                if !names.iter().any(|name| name == plugin.name()) {
                    return None;
                }
                let slot = PluginSlot(plugins.len());
                plugins.push(Arc::clone(plugin));
                installation_slots.push(original);
                Some(slot)
            })
            .collect();
        Ok(Arc::new(Self {
            plugins,
            installation_slots,
            packs: self.packs.selected(&remap),
            resources: self.resources.clone(),
        }))
    }
}

pub(crate) fn not_found_pack_error(pack: &str) -> Error {
    let mut error = Error::from_text(
        ErrorCode::NotFound,
        format!("Pack `{pack}` is not installed"),
    );
    error.facts.insert(ErrorFact::Name, Value::from(pack));
    error
}

fn make_refusal_error(reason: &'static str, message: String, fqn: &str) -> Error {
    let mut error = Error::from_text(ErrorCode::InvalidValue, message);
    error.facts.insert(ErrorFact::Name, Value::from(fqn));
    error.facts.insert(ErrorFact::Reason, Value::from(reason));
    error
}

enum Step {
    Dir(PathBuf),
    File(PathBuf),
    Entry(PluginEntry),
    Loaded(Arc<Plugin>),
}

impl fmt::Debug for Step {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Step::Dir(directory) => f.debug_tuple("Dir").field(directory).finish(),
            Step::File(path) => f.debug_tuple("File").field(path).finish(),
            Step::Entry(_) => f.write_str("Entry"),
            Step::Loaded(plugin) => f.debug_tuple("Loaded").field(plugin).finish(),
        }
    }
}

/// Installations queued for [`Self::build`], in the order written.
/// Loading runs foreign code; supply only trusted libraries and entry points
/// that follow the C contract and never unwind.
pub struct PluginSetBuilder {
    steps: Vec<Step>,
    resources: HostResources,
}

impl fmt::Debug for PluginSetBuilder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PluginSetBuilder")
            .field("steps", &self.steps)
            .finish_non_exhaustive()
    }
}

impl PluginSetBuilder {
    /// Supplies the installation `HostResources` handed to every newly loaded
    /// Plugin at `RV_PLUGIN_LOAD` and kept as the default for [`PluginSet::attach`].
    /// Preloaded instances keep their original load environment.
    #[must_use]
    pub fn with_resources(mut self, resources: HostResources) -> Self {
        self.resources = resources;
        self
    }

    /// Loads trusted libraries in file-name order. Duplicate Plugin names
    /// within the directory and individual load failures are reported without
    /// stopping the remaining libraries.
    #[must_use]
    pub fn with_plugin_dir(mut self, directory: impl Into<PathBuf>) -> Self {
        self.steps.push(Step::Dir(directory.into()));
        self
    }

    /// Loads the trusted library at `path`, resolved at build time.
    #[must_use]
    pub fn with_plugin_file(mut self, path: impl Into<PathBuf>) -> Self {
        self.steps.push(Step::File(path.into()));
        self
    }

    /// Loads a trusted linked Plugin through its C entry point.
    #[must_use]
    pub fn with_plugin(mut self, entry: PluginEntry) -> Self {
        self.steps.push(Step::Entry(entry));
        self
    }

    /// Registers the descriptors of an existing load in this set, with the
    /// same duplicate checks and precedence as a fresh load.
    #[must_use]
    pub fn with_loaded_plugin(mut self, plugin: Arc<Plugin>) -> Self {
        self.steps.push(Step::Loaded(plugin));
        self
    }

    /// Runs every step in order and returns one disposable metadata and failure
    /// report per step. The first registration keeps its Pack id. A failure
    /// leaves previously accepted Packs in place and later steps still run.
    #[must_use]
    pub fn build(self) -> (Arc<PluginSet>, Vec<PluginReport>) {
        let mut installation = Installation::default();
        let mut reports = Vec::with_capacity(self.steps.len());
        for step in self.steps {
            let report = installation.apply(step, &self.resources);
            log_report(&report);
            reports.push(report);
        }
        let Installation { plugins, packs } = installation;
        (
            Arc::new(PluginSet {
                installation_slots: (0..plugins.len()).collect(),
                plugins,
                resources: self.resources,
                packs,
            }),
            reports,
        )
    }
}

#[derive(Default)]
struct Installation {
    packs: PackTable,
    plugins: Vec<Arc<Plugin>>,
}

impl Installation {
    fn apply(&mut self, step: Step, resources: &HostResources) -> PluginReport {
        let loaded = match step {
            Step::Entry(entry) => vec![load_plugin_with(entry, resources)],
            Step::Loaded(plugin) => vec![Ok(plugin)],
            Step::File(path) => vec![load_plugin_file_with(&path, resources)],
            Step::Dir(path) => load_plugin_dir_with(&path, resources),
        };
        let mut metadata = Vec::new();
        let mut failures = Vec::new();
        for result in loaded {
            match result {
                Ok(plugin) => {
                    metadata.push(plugin.info());
                    self.register(&plugin, &mut failures);
                }
                Err(error) => failures.push(error),
            }
        }
        PluginReport::new(metadata, failures)
    }

    fn register(&mut self, plugin: &Arc<Plugin>, failures: &mut Vec<Error>) {
        let index = self
            .plugins
            .iter()
            .position(|p| Arc::ptr_eq(p, plugin))
            .unwrap_or_else(|| {
                let index = self.plugins.len();
                self.plugins.push(Arc::clone(plugin));
                index
            });
        for info in plugin.packs() {
            if let Err(error) = self.packs.insert(info, PluginSlot(index)) {
                failures.push(pack_failure(plugin, &info.fqn, &error));
            }
        }
    }
}

fn log_report(report: &PluginReport) {
    for plugin in report.plugins() {
        tracing::info!(
            name = plugin.name(),
            version = plugin.version(),
            source = ?plugin.source(),
            "Plugin loaded"
        );
    }
    for error in report.failures() {
        let path = error.facts.get(&ErrorFact::Path).and_then(Value::as_str);
        tracing::warn!(path, %error, "Plugin failed");
    }
}
#[cfg(test)]
#[path = "set-tests.rs"]
mod tests;
