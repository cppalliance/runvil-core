//! Plugin installation, ordered Pack registration, and cold-path catalog queries.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::Arc;

use host_plugin_loader::{
    Plugin, PluginReport, load_directory_with, load_file_with, load_with, make_report, pack_failure,
};
use runvil_plugin::{Pack, PackDescriptor, PackFactory, PackRegistry};
use runvil_plugin_sys::PluginEntry;
use runvil_types::{Error, ErrorCode, ErrorFact, PackId, ToolDescriptor};
use serde_json::Value;

/// Reason reported when a Pack's factory panics during instantiation.
pub(crate) const FACTORY_PANICKED: &str = "the Pack's factory panicked";

/// Reason reported when a Pack panics in `catalog`.
const CATALOG_PANICKED: &str = "the Pack panicked in catalog";

/// Private position in a [`PluginSet`]'s loaded `Plugin` slice.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PluginSlot(pub(crate) usize);

#[derive(Clone)]
pub(crate) enum PackBinding {
    Rust(Arc<dyn PackFactory>),
    Plugin(PluginSlot),
}

/// One installed Pack entry in [`PackTable`].
#[derive(Clone)]
pub(crate) struct Installed {
    pub(crate) id: PackId,
    pub(crate) info: PackDescriptor,
    pub(crate) binding: Result<PackBinding, String>,
}

/// Frozen Pack definitions keyed by fully qualified name (`vendor/name`).
#[derive(Default, Clone)]
pub(crate) struct PackTable {
    pub(crate) installed: BTreeMap<Arc<str>, Installed>,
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
    fn new(packs: PackRegistry, registrations: &[(Arc<dyn PackFactory>, PluginSlot)]) -> Self {
        let installed = packs
            .into_entries()
            .map(|(info, id, factory)| {
                // lint-allow(flattened-error): full error is logged via tracing::warn; String is stored for Clone
                let factory = factory.map_err(|error| {
                    tracing::warn!(
                        pack = %id,
                        fqn = info.fqn.as_ref(),
                        %error,
                        "Pack was inserted unavailable"
                    );
                    error.to_string()
                });
                let binding = factory.map(|factory| {
                    match registrations
                        .iter()
                        .find(|(original, _)| Arc::ptr_eq(original, &factory))
                    {
                        Some((_, slot)) => PackBinding::Plugin(*slot),
                        None => PackBinding::Rust(factory),
                    }
                });
                (Arc::clone(&info.fqn), Installed { id, info, binding })
            })
            .collect();
        Self { installed }
    }

    pub(crate) fn selected(
        &self,
        plugins: &[Arc<Plugin>],
        settings: &BTreeMap<String, Value>,
    ) -> Self {
        let installed = self
            .installed
            .iter()
            .filter(|(_, entry)| match &entry.binding {
                Ok(PackBinding::Plugin(PluginSlot(slot))) => {
                    settings.contains_key(plugins[*slot].name())
                }
                // Only Rust installers can insert an unavailable descriptor,
                // and Rust bindings have no named Plugin slot to select.
                Ok(PackBinding::Rust(_)) | Err(_) => false,
            })
            .map(|(key, item)| (Arc::clone(key), item.clone()))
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
    pub(crate) credentials: Credentials,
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
            credentials: Credentials::default(),
        }
    }

    /// Distinct C Plugin loads in installation order, including Plugins that
    /// offered zero Packs.
    #[must_use]
    pub fn plugins(&self) -> &[Arc<Plugin>] {
        &self.plugins
    }

    /// Accepted Packs in fully qualified name order, including entries inserted
    /// unavailable.
    pub fn packs(&self) -> impl Iterator<Item = &PackDescriptor> {
        self.packs.installed.values().map(|entry| &entry.info)
    }

    /// Finds an installed Pack descriptor by `vendor/name` or bare Pack id.
    #[must_use]
    pub fn pack(&self, pack: &str) -> Option<&PackDescriptor> {
        self.packs.lookup(pack).map(|entry| &entry.info)
    }

    /// Returns `(slot_index, plugin)` in [`Self::plugins`] when `pack`
    /// (`vendor/name` or bare Pack id) won registration from a C [`Plugin`], or
    /// `None` for Rust Packs, unavailable entries, or absent names.
    #[must_use]
    pub fn pack_plugin(&self, pack: &str) -> Option<(usize, &Arc<Plugin>)> {
        let installed = self.packs.lookup(pack)?;
        match &installed.binding {
            Ok(PackBinding::Plugin(PluginSlot(slot))) => Some((*slot, &self.plugins[*slot])),
            Ok(PackBinding::Rust(_)) | Err(_) => None,
        }
    }

    /// Returns the registration unavailability reason if `pack` was inserted
    /// unavailable, or `None` when `pack` is available or absent.
    #[must_use]
    pub fn unavailable_reason(&self, pack: &str) -> Option<&str> {
        self.packs
            .lookup(pack)
            .and_then(|entry| entry.binding.as_ref().err().map(String::as_str))
    }

    /// Queries the model-independent catalog and resolved Pack documentation
    /// for `pack` (`vendor/name` or bare Pack id) without attaching a Host or
    /// starting a run.
    ///
    /// # Errors
    /// Returns `NotFound` when `pack` is not installed, or `ToolOther` when
    /// `pack` was inserted unavailable, refused `catalog`, or panicked.
    pub fn pack_catalog(&self, pack: &str) -> Result<PackCatalog, Error> {
        let Some(installed) = self.packs.lookup(pack) else {
            return Err(not_found_pack_error(pack));
        };
        let (tools, notes) = catch_unwind(AssertUnwindSafe(|| match &installed.binding {
            Err(reason) => Err(Error::from_text(ErrorCode::ToolOther, reason.clone())),
            Ok(PackBinding::Rust(factory)) => factory.catalog(&installed.id),
            Ok(PackBinding::Plugin(slot)) => self.plugins[slot.0].catalog(&installed.info.fqn),
        }))
        .map_err(|_| Error::from_text(ErrorCode::ToolOther, CATALOG_PANICKED))??;
        Ok(PackCatalog {
            tools,
            notes: notes.filter(|s| !s.is_empty()),
        })
    }

    /// Queries optional Markdown documentation for `pack` (`vendor/name` or
    /// bare Pack id) without starting a run: nonempty `PackDescriptor::help`
    /// takes precedence, followed by Rust `PackFactory::help` or C
    /// `RV_PACK_HELP` Pack notes.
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
        let notes = match &installed.binding {
            Ok(PackBinding::Rust(factory)) => {
                optional_notes(|| factory.help(&installed.id)).map(Cow::into_owned)
            }
            Ok(PackBinding::Plugin(slot)) => self.plugins[slot.0]
                .catalog(&installed.info.fqn)
                .ok()
                .and_then(|(_, notes)| notes.filter(|s| !s.is_empty())),
            Err(_) => None,
        };
        Ok(notes)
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
        let notes = optional_notes(|| match &installed.binding {
            Ok(PackBinding::Rust(factory)) => factory.tool_help(&installed.id, tool),
            Ok(PackBinding::Plugin(slot)) => self.plugins[slot.0]
                .help(&installed.info.fqn, tool)
                .map(|text| text.map(Cow::Owned)),
            Err(_) => Ok(None),
        });
        Ok(notes.map(Cow::into_owned))
    }

    pub(crate) fn selected_view(
        &self,
        settings: &BTreeMap<String, Value>,
    ) -> Result<Arc<Self>, Error> {
        for (name, value) in settings {
            if !value.is_object() || self.plugins.iter().filter(|p| p.name() == name).count() != 1 {
                return Err(Error::setup(
                    "plugins",
                    format!("expected one installed Plugin and object settings for {name}"),
                ));
            }
        }
        Ok(Arc::new(Self {
            plugins: self.plugins.clone(),
            packs: self.packs.selected(&self.plugins, settings),
            credentials: self.credentials.clone(),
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

fn optional_notes(
    query: impl FnOnce() -> Result<Option<Cow<'static, str>>, Error>,
) -> Option<Cow<'static, str>> {
    match catch_unwind(AssertUnwindSafe(query)) {
        Ok(Ok(Some(text))) if !text.is_empty() => Some(text),
        _ => None,
    }
}

type Install = Box<dyn FnOnce(&mut PackRegistry) -> Result<(), Error> + Send>;

enum Step {
    Rust(Install),
    Dir(PathBuf),
    File(PathBuf),
    Entry(PluginEntry),
    Loaded(Arc<Plugin>),
}

impl fmt::Debug for Step {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Step::Rust(_) => f.write_str("Rust"),
            Step::Dir(directory) => f.debug_tuple("Dir").field(directory).finish(),
            Step::File(path) => f.debug_tuple("File").field(path).finish(),
            Step::Entry(_) => f.write_str("Entry"),
            Step::Loaded(plugin) => f.debug_tuple("Loaded").field(plugin).finish(),
        }
    }
}

#[derive(Default, Clone)]
pub(crate) struct Credentials(Option<Arc<str>>);

/// Installations queued for [`Self::build`], in the order written.
/// Loading runs foreign code; supply only trusted libraries and entry points
/// that follow the C contract and never unwind.
pub struct PluginSetBuilder {
    steps: Vec<Step>,
    credentials: Credentials,
}

impl fmt::Debug for PluginSetBuilder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PluginSetBuilder")
            .field("steps", &self.steps)
            .finish_non_exhaustive()
    }
}

impl PluginSetBuilder {
    /// Supplies the immutable application credential document to every queued
    /// load. Preloaded instances cannot receive a new document; mixing them is
    /// rejected before any Plugin code runs, regardless of builder order.
    #[must_use]
    pub fn with_credentials(mut self, document: serde_json::Map<String, Value>) -> Self {
        self.credentials = Credentials(Some(Value::Object(document).to_string().into()));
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

    /// Lends the registry to a Rust installer at this point in the build.
    /// Leave linked and library entries intact so each Pack stays bound to its
    /// Plugin run.
    #[must_use]
    pub fn with_rust_plugin(
        mut self,
        install: impl FnOnce(&mut PackRegistry) -> Result<(), Error> + Send + 'static,
    ) -> Self {
        self.steps.push(Step::Rust(Box::new(install)));
        self
    }

    /// Runs every step in order and returns one disposable metadata and failure
    /// report per step. The first registration keeps its Pack id. A failure
    /// leaves previously accepted Packs in place and later steps still run.
    #[must_use]
    pub fn build(self) -> (Arc<PluginSet>, Vec<PluginReport>) {
        let mut installation = Installation::default();
        let mut reports = Vec::with_capacity(self.steps.len());
        let conflict =
            self.credentials.0.is_some() && self.steps.iter().any(|s| matches!(s, Step::Loaded(_)));
        for step in self.steps {
            let report = if conflict {
                make_report(Err(Error::from_text(
                    ErrorCode::InvalidValue,
                    "preloaded Plugins cannot receive new credentials",
                )))
            } else {
                installation.apply(step, self.credentials.0.as_deref().unwrap_or("{}"))
            };
            log_report(&report);
            reports.push(report);
        }
        let Installation {
            registry,
            plugins,
            registrations,
        } = installation;
        let packs = PackTable::new(registry, &registrations);
        (
            Arc::new(PluginSet {
                plugins,
                credentials: self.credentials,
                packs,
            }),
            reports,
        )
    }
}

/// Sentinel factory whose pointer identity binds a C Plugin's Pack registration
/// back to its private [`PluginSlot`].
struct ScopedRegistration;

impl PackFactory for ScopedRegistration {
    fn new_pack(&self, id: &PackId) -> Result<Arc<dyn Pack>, Error> {
        Err(Error::from_text(
            ErrorCode::ToolOther,
            format!("Pack {id} requires a scoped Plugin run; preserve its registry entry"),
        ))
    }
}

#[derive(Default)]
struct Installation {
    registry: PackRegistry,
    plugins: Vec<Arc<Plugin>>,
    registrations: Vec<(Arc<dyn PackFactory>, PluginSlot)>,
}

impl Installation {
    fn apply(&mut self, step: Step, credentials: &str) -> PluginReport {
        let loaded = match step {
            Step::Rust(install) => return make_report(install(&mut self.registry)),
            Step::Entry(entry) => vec![load_with(entry, credentials)],
            Step::Loaded(plugin) => vec![Ok(plugin)],
            Step::File(path) => vec![load_file_with(&path, credentials)],
            Step::Dir(path) => load_directory_with(&path, credentials),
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
            let factory: Arc<dyn PackFactory> = Arc::new(ScopedRegistration);
            match self
                .registry
                .insert_shared(info.clone(), Arc::clone(&factory))
            {
                Ok(()) => self.registrations.push((factory, PluginSlot(index))),
                Err(error) => failures.push(pack_failure(plugin, &info.fqn, &error)),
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
