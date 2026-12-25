//! Application-owned Plugin loads and ordered Pack registration.

use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;

use harness_plugin_loader::{
    Plugin, PluginReport, load_directory_with, load_file_with, load_with, make_report, pack_failure,
};
use runvil_engine::{Error, ErrorCode, ErrorFact};
use runvil_plugin::{Pack, PackDescriptor, PackFactory, PackId, PackRegistry};
use runvil_plugin_sys::PluginEntry;
use serde_json::Value;

use crate::help::{self, HelpScope};
use crate::packs::{PackSet, PluginSlot};

/// Immutable Plugin loads and accepted Packs shared by any number of Hosts.
/// Keep the set between Hosts to keep the libraries loaded.
pub struct PluginSet {
    plugins: Vec<Arc<Plugin>>,
    credentials: Credentials,
    pub(crate) packs: PackSet,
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
    pub(crate) fn selected(
        &self,
        settings: &std::collections::BTreeMap<String, Value>,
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

    /// Starts an installation. An empty builder supplies the Harness built-ins.
    #[must_use]
    pub fn builder() -> PluginSetBuilder {
        PluginSetBuilder {
            steps: Vec::new(),
            credentials: Credentials::default(),
        }
    }

    /// Distinct loads in installation order, including those offering zero Packs.
    #[must_use]
    pub fn plugins(&self) -> &[Arc<Plugin>] {
        &self.plugins
    }

    /// Accepted Packs in fully qualified name order, including unavailable
    /// entries and the two Harness built-ins.
    pub fn packs(&self) -> impl Iterator<Item = &PackDescriptor> {
        self.packs.list()
    }

    /// Renders model-independent documentation directly from the loaded
    /// Plugins and Rust factories. An empty request renders the index.
    ///
    /// # Errors
    /// Returns `InvalidValue` for an unknown topic, or the Pack's error
    /// when its tool metadata cannot be queried for a named tool.
    pub fn help(&self, scopes: &[HelpScope<'_>]) -> Result<String, Error> {
        help::render(self, scopes)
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

/// Installations queued for [`Self::build`], in the order written.
/// Loading runs foreign code. Supply only trusted libraries and entry
/// points that follow the C contract and never unwind.
pub struct PluginSetBuilder {
    steps: Vec<Step>,
    credentials: Credentials,
}

#[derive(Default, Clone)]
struct Credentials(Option<Arc<str>>);
impl fmt::Debug for PluginSetBuilder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PluginSetBuilder")
            .field("steps", &self.steps)
            .finish_non_exhaustive()
    }
}

impl PluginSetBuilder {
    /// Supply the immutable application credential document to every queued load.
    /// Preloaded instances cannot receive a new document. Mixing them is rejected
    /// before any Plugin code runs, regardless of builder order.
    #[must_use]
    pub fn with_credentials(mut self, document: serde_json::Map<String, Value>) -> Self {
        self.credentials = Credentials(Some(Value::Object(document).to_string().into()));
        self
    }

    /// Loads trusted libraries in file-name order. Duplicate Plugin names
    /// within the directory and individual load failures are reported
    /// without stopping the remaining libraries.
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

    /// Registers the descriptors of an existing load in this set, with
    /// the same duplicate checks and precedence as a fresh load.
    #[must_use]
    pub fn with_loaded_plugin(mut self, plugin: Arc<Plugin>) -> Self {
        self.steps.push(Step::Loaded(plugin));
        self
    }

    /// Lends the registry to a Rust installer at this point in the build.
    /// Leave linked and library entries intact so the Harness can bind
    /// each Pack to the right Plugin run.
    #[must_use]
    pub fn with_rust_plugin(
        mut self,
        install: impl FnOnce(&mut PackRegistry) -> Result<(), Error> + Send + 'static,
    ) -> Self {
        self.steps.push(Step::Rust(Box::new(install)));
        self
    }

    /// Runs every step in order and returns one disposable metadata and
    /// failure report per step. The first registration keeps its Pack id.
    /// A failure leaves previously accepted Packs in place and later steps
    /// still run. Only the set retains the live Plugin handles.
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
        let packs = PackSet::new(registry, &registrations);
        (
            Arc::new(PluginSet {
                plugins,
                packs,
                credentials: self.credentials,
            }),
            reports,
        )
    }
}

/// The registry uses this allocation's identity to bind a Plugin slot.
/// Only the scoped path has the Host attachment and this run's resources.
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
        // Repeating the same handle still checks every descriptor, but
        // all accepted Packs from this load use one Host attachment.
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
