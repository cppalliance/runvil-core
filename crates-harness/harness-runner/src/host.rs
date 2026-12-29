//! A Host's attachments, default prompt finder and authorized resources.

use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;

use host_plugins::{AttachedPlugins, HostResources, PluginReport, PluginSet, PluginSetBuilder};
use runvil_engine::{Prompt, PromptFinder};
use runvil_plugin::PackDescriptor;
use runvil_plugin_sys::PluginEntry;
use runvil_types::Error;

use crate::help::HelpScope;
use crate::packs::PackSet;

/// Default prompt finder, resource policy and one attachment per loaded
/// Plugin. Multiple Hosts can share the same [`PluginSet`].
///
/// Construction, finder reads and final release can block. Packs keep their
/// runs and attachments alive. Only the last owner releases a load, whose
/// Plugin must stop its workers before unload returns. The application
/// chooses where to do this work and how long to wait.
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
            plugins: PluginSet::builder(),
        }
    }

    /// Reuses installed loads with new attachments. Until a default finder
    /// is supplied, [`Self::parse`] returns `NotFound` with the requested
    /// name. [`Self::parse_with`] always uses its request's finder.
    #[must_use]
    pub fn from_plugins(plugins: Arc<PluginSet>) -> SharedHostBuilder {
        SharedHostBuilder {
            resources: plugins.resources().clone(),
            plugins,
            prompts: Arc::new(crate::PromptSet::new()),
        }
    }

    /// Defaults for runs on this Host. Clone and edit when inheriting the
    /// other readers, or start empty for a restricted replacement.
    #[must_use]
    pub fn resources(&self) -> &HostResources {
        &self.resources
    }

    /// Parses the prompt `name` with `Prompt::parse` over the Host's
    /// finder, which finds and parses every prompt its `prompts:` lists
    /// reach too, then checks versions and the `uses:` of each against the
    /// Host's Packs. Returns the parse failure, a finder's included, as
    /// given, or `RequirementsUnmet` naming each declared Pack that no
    /// run of this Host can hold: missing or refused at attachment. A Pack that only a linked prompt
    /// declares starts with that prompt's name, as in
    /// `- review.md: web is unavailable: runvil/web is not installed`.
    /// Parsing checks attachment. Pack creation happens during execution.
    ///
    /// The parsed prompt comes back behind an `Arc`, which every run of
    /// it shares: a Host parses a prompt once and hands a clone of the
    /// handle to the `Harness` of each run.
    ///
    /// The parse's outcome goes to `tracing` at debug level, as one line;
    /// no run exists yet to record it.
    ///
    /// # Errors
    /// Returns finder, parser or [`Prompt::check_version`] failures unchanged, or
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
        if let Err(error) = self.check_prompt(&prompt) {
            if error.code == runvil_types::ErrorCode::RequirementsUnmet {
                tracing::debug!(prompt = name, %error, "prompt refused for missing or unavailable packs");
            } else {
                tracing::debug!(prompt = name, %error, "prompt refused for its version");
            }
            return Err(error);
        }
        tracing::debug!(prompt = name, "prompt parsed");
        Ok(Arc::new(prompt))
    }

    /// Checks an already parsed graph without consulting its finder again.
    /// Arguments and Pack preparation are still checked per run.
    ///
    /// # Errors
    /// Returns [`Prompt::check_version`] failures first, then `RequirementsUnmet`
    /// with reason `packs_unavailable` for unsatisfied Pack declarations.
    pub fn check_prompt(&self, prompt: &Prompt) -> Result<(), Error> {
        prompt.check_version()?;
        self.packs.check_declared(prompt, &self.attached)
    }

    /// Every Pack of the Host, in the order of their names: each Pack
    /// accepted from a Plugin plus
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
    /// a [`HelpScope::Topic`] is unknown, suggesting a valid topic in `prose`.
    /// An unavailable tool catalog returns its own error.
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

/// Queues installations for one private set. Use [`Host::from_plugins`]
/// to reuse a shared installation instead.
pub struct HostBuilder {
    prompts: Arc<dyn PromptFinder>,
    plugins: PluginSetBuilder,
}

impl HostBuilder {
    /// Sets resources for loading, attachment and the default for each run.
    #[must_use]
    pub fn with_resources(mut self, resources: HostResources) -> HostBuilder {
        self.plugins = self.plugins.with_resources(resources);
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
        self.plugins = self.plugins.with_plugin_dir(directory);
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
        self.plugins = self.plugins.with_plugin_file(path);
        self
    }

    /// Names a Plugin of the C contract that is linked into the Host, by
    /// its entry point. [`build`](HostBuilder::build) loads it and
    /// inserts the Packs it offers, as it does for the entry point of a
    /// library. `entry` must follow the C contract in `runvil-plugin-sys`
    /// and must not unwind.
    #[must_use]
    pub fn with_plugin(mut self, entry: PluginEntry) -> HostBuilder {
        self.plugins = self.plugins.with_plugin(entry);
        self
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
        let (plugins, reports) = self.plugins.build();
        Host::from_plugins(plugins)
            .with_prompts(self.prompts)
            .attach(reports)
    }
}

/// Configures a new Host over an existing installation.
pub struct SharedHostBuilder {
    plugins: Arc<PluginSet>,
    prompts: Arc<dyn PromptFinder>,
    resources: HostResources,
}

impl SharedHostBuilder {
    /// Sets the default finder used by [`Host::parse`].
    #[must_use]
    pub fn with_prompts(mut self, prompts: Arc<dyn PromptFinder>) -> Self {
        self.prompts = prompts;
        self
    }

    /// Replaces the set's defaults for attachment and runs, even when empty.
    /// Each Plugin retains its original load environment.
    #[must_use]
    pub fn with_resources(mut self, resources: HostResources) -> Self {
        self.resources = resources;
        self
    }

    /// Attaches all Plugins. A refusal affects only that Plugin's Packs.
    #[must_use]
    pub fn build(self) -> Arc<Host> {
        self.attach(Vec::new())
    }

    /// Attaches just the named Plugins. An empty list keeps only built-ins.
    ///
    /// # Errors
    /// Unknown or ambiguous names and attachment failures abort the build
    /// and release any attachments already made for this Host.
    pub fn build_selected(self, plugins: &[String]) -> Result<Arc<Host>, Error> {
        let attached = self.plugins.attach_selected(plugins, &self.resources)?;
        Ok(self.finish(attached, Vec::new()))
    }

    fn attach(self, reports: Vec<PluginReport>) -> Arc<Host> {
        let attached = self.plugins.attach_with(&self.resources);
        self.finish(attached, reports)
    }

    fn finish(self, attached: AttachedPlugins, reports: Vec<PluginReport>) -> Arc<Host> {
        let packs = PackSet::from_set(attached.plugin_set());
        Arc::new(Host {
            attached,
            packs,
            resources: self.resources,
            prompts: self.prompts,
            reports,
        })
    }
}

impl fmt::Debug for SharedHostBuilder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SharedHostBuilder")
            .field("resources", &self.resources)
            .field("plugins", &self.plugins)
            .finish_non_exhaustive()
    }
}

impl fmt::Debug for HostBuilder {
    /// Shows the installation steps; omits the finder.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HostBuilder")
            .field("plugins", &self.plugins)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
#[path = "host-tests.rs"]
mod tests;
