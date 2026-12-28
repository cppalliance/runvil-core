//! A Host's attachments, default prompt finder and authorized resources.

use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;

use host_plugins::{AttachedPlugins, HostResources, PluginReport, PluginSet, PluginSetBuilder};
use runvil_engine::{Prompt, PromptFinder};
use runvil_plugin::{PackDescriptor, PackRegistry};
use runvil_plugin_sys::PluginEntry;
use runvil_types::Error;

use crate::help::HelpScope;
use crate::packs::PackSet;

/// Default prompt finder, resource policy and one attachment per loaded
/// Plugin. Multiple Hosts can share the same [`PluginSet`].
pub struct Host {
    pub(crate) attached: AttachedPlugins,
    pub(crate) packs: PackSet,
    pub(crate) resources: HostResources,
    prompts: Arc<dyn PromptFinder>,
    reports: Vec<PluginReport>,
}

impl Host {
    /// Starts a Host with the default finder `prompts` and the built-in Packs.
    #[must_use]
    pub fn builder(prompts: Arc<dyn PromptFinder>) -> HostBuilder {
        HostBuilder {
            prompts,
            resources: None,
            plugins: Selection::Private(PluginSet::builder()),
        }
    }

    /// Parses the prompt `name` with `Prompt::parse` over the Host's
    /// finder, which finds and parses every prompt its `prompts:` lists
    /// reach too, then checks the `uses:` of each of them against the
    /// Host's Packs. Returns the parse failure, a finder's included, as
    /// given, or `RequirementsUnmet` naming each declared Pack that no
    /// run of this Host can hold, with its reason: missing, inserted
    /// unavailable or refused at attachment. A Pack that only a linked prompt
    /// declares starts with that prompt's name, as in
    /// `- review.md: web is unavailable: runvil/web is not installed`.
    /// Parsing makes no Pack, so a factory that would refuse a run is
    /// refused at that run's first step instead.
    ///
    /// The parsed prompt comes back behind an `Arc`, which every run of
    /// it shares: a Host parses a prompt once and hands a clone of the
    /// handle to the `Harness` of each run.
    ///
    /// The parse's outcome goes to `tracing` at debug level, as one line;
    /// no run exists yet to record it.
    ///
    /// # Errors
    /// Returns the finder's or the parser's failure unchanged, and
    /// `RequirementsUnmet` whose message and prose list each declared
    /// Pack this Host cannot serve with the reason.
    pub fn parse(&self, name: &str) -> Result<Arc<Prompt>, Error> {
        self.parse_with(&*self.prompts, name)
    }

    /// Parses the root and every linked prompt using this request's finder.
    /// Concurrent requests can resolve the same names independently.
    ///
    /// # Errors
    /// Returns the same finder, syntax or requirements errors as [`Self::parse`].
    pub fn parse_with(&self, finder: &dyn PromptFinder, name: &str) -> Result<Arc<Prompt>, Error> {
        let prompt = match Prompt::parse(finder, name) {
            Ok(prompt) => prompt,
            Err(error) => {
                tracing::debug!(prompt = name, %error, "prompt failed to parse");
                return Err(error);
            }
        };
        if let Err(error) = self.packs.check_declared(&prompt, &self.attached) {
            tracing::debug!(
                prompt = name,
                %error,
                "prompt refused for missing or unavailable packs"
            );
            return Err(error);
        }
        tracing::debug!(prompt = name, "prompt parsed");
        Ok(Arc::new(prompt))
    }

    /// Every Pack of the Host, in the order of their names: each Pack
    /// its Plugins inserted, one inserted as unavailable included, and
    /// the two built-in Packs, `runvil/subagents` and `runvil/user`.
    /// Clone a descriptor to retain its text independently of the Host.
    pub fn packs(&self) -> impl Iterator<Item = &PackDescriptor> {
        self.packs.list()
    }

    /// Renders Markdown documentation for `scopes` into one `String`,
    /// combining the Engine prompt language reference with each installed
    /// Pack's full tool JSON schemas, per-tool authoring notes, and
    /// model-independent Pack documentation. Passing `&[]` renders
    /// [`HelpScope::Index`].
    ///
    /// # Errors
    /// Returns [`InvalidValue`](runvil_types::ErrorCode::InvalidValue) when
    /// a [`HelpScope::Topic`] names no installed Pack or tool, listing valid
    /// scopes in `prose`.
    pub fn help(&self, scopes: &[HelpScope<'_>]) -> Result<String, Error> {
        crate::help::help(self.attached.plugin_set(), scopes)
    }

    /// Metadata and failures for installations requested directly on
    /// [`HostBuilder`]. For a shared set this slice is empty: the application
    /// receives the reports from [`PluginSetBuilder::build`].
    #[must_use]
    pub fn plugin_reports(&self) -> &[PluginReport] {
        &self.reports
    }
}

impl fmt::Debug for Host {
    /// Shows the Packs and the report of each Plugin; omits the finder.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Host")
            .field("plugins", self.attached.plugin_set())
            .field("packs", &self.packs)
            .field("resources", &self.resources)
            .field("reports", &self.reports)
            .finish_non_exhaustive()
    }
}

#[derive(Debug)]
enum Selection {
    Private(PluginSetBuilder),
    Shared(Arc<PluginSet>),
}

impl Selection {
    fn private(self) -> PluginSetBuilder {
        match self {
            Self::Private(builder) => builder,
            Self::Shared(_) => PluginSet::builder(),
        }
    }
}

/// Select a shared set with [`Self::with_plugins`] or queue installations
/// directly to build a private set. Switching modes replaces the selection.
pub struct HostBuilder {
    prompts: Arc<dyn PromptFinder>,
    /// What the Host offers each Plugin of the C contract. `None` inherits
    /// the shared set's resources; `Some` (including empty) replaces them.
    resources: Option<HostResources>,
    plugins: Selection,
}

impl HostBuilder {
    /// Selects an already installed set, replacing any queued installations.
    #[must_use]
    pub fn with_plugins(mut self, plugins: Arc<PluginSet>) -> Self {
        self.plugins = Selection::Shared(plugins);
        self
    }

    /// Sets the defaults for load (private sets), attachment, and tool calls
    /// unless [`crate::RunSetup::resources`] supplies a replacement for an
    /// individual execution. Passing an empty `HostResources` explicitly
    /// replaces a shared set's defaults.
    #[must_use]
    pub fn with_resources(mut self, resources: HostResources) -> HostBuilder {
        self.resources = Some(resources);
        self
    }

    /// Names every library Plugin in `directory`.
    /// [`build`](HostBuilder::build) opens each dynamic library in it, in
    /// file-name order, loads its Plugin, and inserts the Packs that
    /// Plugin offers. One library's failure never stops the others.
    ///
    /// A Plugin name is unique within one directory: a library that
    /// repeats a name this step already loaded is a failure. A directory
    /// that cannot be read is the one failure of its step. The build
    /// reads the path, so a relative `directory` resolves against the
    /// working directory of that moment.
    #[must_use]
    pub fn with_plugin_dir(mut self, directory: impl Into<PathBuf>) -> HostBuilder {
        self.plugins = Selection::Private(self.plugins.private().with_plugin_dir(directory));
        self
    }

    /// Names the library Plugin in the file `path`.
    /// [`build`](HostBuilder::build) opens that dynamic library, loads
    /// its Plugin, and inserts the Packs that Plugin offers, as it does
    /// for each library of a directory. The build reads the path, so a
    /// relative `path` resolves against the working directory of that
    /// moment.
    #[must_use]
    pub fn with_plugin_file(mut self, path: impl Into<PathBuf>) -> HostBuilder {
        self.plugins = Selection::Private(self.plugins.private().with_plugin_file(path));
        self
    }

    /// Names a Plugin of the C contract that is linked into the Host, by
    /// its entry point. [`build`](HostBuilder::build) loads it and
    /// inserts the Packs it offers, as it does for the entry point of a
    /// library. `entry` must follow the C contract in `runvil-plugin-sys`
    /// and must not unwind.
    #[must_use]
    pub fn with_plugin(mut self, entry: PluginEntry) -> HostBuilder {
        self.plugins = Selection::Private(self.plugins.private().with_plugin(entry));
        self
    }

    /// Names a Rust Plugin, which is a function that inserts its Packs
    /// into the registry it is lent. The builder keeps `install`, and
    /// [`build`](HostBuilder::build) calls it with the Host's registry.
    ///
    /// The `install` function of a Plugin crate takes what its Packs
    /// need as further arguments, so a Host passes a closure that
    /// supplies them, as in
    /// `.with_rust_plugin(move |packs| plugin_mcp::install(packs, servers, runtime))`.
    /// Leave linked and library entries intact. The Harness creates those
    /// Packs through the Plugin run that supplies this execution's resources.
    #[must_use]
    pub fn with_rust_plugin(
        mut self,
        install: impl FnOnce(&mut PackRegistry) -> Result<(), Error> + Send + 'static,
    ) -> HostBuilder {
        self.plugins = Selection::Private(self.plugins.private().with_rust_plugin(install));
        self
    }

    /// Bind the built-ins and exactly the named native Plugins to this Host.
    /// An empty slice grants just the built-ins.
    ///
    /// # Errors
    /// Unknown or ambiguous Plugins, or refused attachments, fail the whole
    /// operation before the Host is published.
    pub fn build_selected(self, plugins: &[String]) -> Result<Arc<Host>, Error> {
        let Selection::Shared(set) = self.plugins else {
            return Err(Error::setup(
                "plugins",
                "build_selected requires with_plugins",
            ));
        };
        let resources = self.resources.unwrap_or_else(|| set.resources().clone());
        let attached = set.attach_selected(plugins, &resources)?;
        let packs = PackSet::from_set(attached.plugin_set());
        Ok(Arc::new(Host {
            attached,
            packs,
            resources,
            prompts: self.prompts,
            reports: Vec::new(),
        }))
    }

    /// Installs any queued Plugins, then attaches this Host once per
    /// loaded Plugin. A refusal makes just that Plugin's Packs unavailable
    /// on this Host.
    ///
    /// This safe function runs foreign code: opening a library runs its
    /// initialization code, and each entry point it calls has no way to
    /// be checked, because Rust cannot check the C contract. So a Host
    /// names only libraries and entry points that it trusts, and each
    /// entry point must follow the contract in `runvil-plugin-sys` and
    /// must not unwind.
    #[must_use]
    pub fn build(self) -> Arc<Host> {
        let HostBuilder {
            prompts,
            resources,
            plugins,
        } = self;
        let (plugins, reports, effective) = match plugins {
            Selection::Shared(set) => {
                let effective = resources.unwrap_or_else(|| set.resources().clone());
                (set, Vec::new(), effective)
            }
            Selection::Private(mut builder) => {
                let effective = resources.unwrap_or_default();
                builder = builder.with_resources(effective.clone());
                let (set, reports) = builder.build();
                (set, reports, effective)
            }
        };
        let attached = plugins.attach_with(&effective);
        let packs = PackSet::from_set(attached.plugin_set());
        Arc::new(Host {
            attached,
            packs,
            resources: effective,
            prompts,
            reports,
        })
    }
}

impl fmt::Debug for HostBuilder {
    /// Shows the resources and each step; omits the finder.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HostBuilder")
            .field("resources", &self.resources)
            .field("plugins", &self.plugins)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
#[path = "host-tests.rs"]
mod tests;
