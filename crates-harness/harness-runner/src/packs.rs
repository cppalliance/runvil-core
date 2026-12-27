//! The installed Packs: [`PackSet`], which binds each accepted registration
//! in a [`PackRegistry`] and adds the two built-in Packs
//! (`runvil/subagents` and `runvil/user`), the pick of each run's Packs,
//! the instance each run makes of each of them, and the snapshot each
//! run takes of those instances.
//!
//! `PluginSetBuilder::build` freezes the registry once. Each Host attaches
//! once per loaded Plugin and each execution begins a fresh Plugin run
//! lazily at that Plugin's first eligible Pack.
//!
//! A run's Packs are every Pack the Host installed, whatever each one's
//! vendor and whatever the run's prompt declares under `uses:`. A declared
//! Pack is required, and every other Pack is in the run for a section to
//! offer or call. A run reads the `uses:` entries of its prompt and of
//! every prompt that one links, an entry that two of them declare once,
//! because the linked prompts are part of the run. The registry holds one
//! Pack per Pack id, so when a `uses:` entry names a Pack id under a
//! vendor the Host did not install it from, that Pack id is unavailable
//! to the run, and the run leaves out the Pack another vendor installed
//! under it. Before each run, the
//! Harness's preparation picks those Packs and makes the run's instance of
//! each through its factory. A factory's refusal or panic is not an error: the
//! Pack is unavailable to that run alone, with the refusal or "the Pack's
//! factory panicked" as its reason, and the next run calls the factory
//! again. The built-in `runvil/user` is made only for a run whose setup
//! has a user; any other run holds it unavailable, with the reason "this
//! run has no user". Then it waits for each instance to be ready, and a
//! Pack whose `ready` fails is unavailable to that run the same way. Then
//! it takes a snapshot of the instances: the catalog the Engine offers
//! the run, the roster that says how each Pack stands, a declared Pack
//! the pick could not resolve included, the preludes of the Packs the
//! prompt and the prompts it links declare, and the usable Packs that
//! answer each render and tool call. The instances drop with
//! the snapshot, when the run's future ends.
//!
//! The snapshot reads each usable Pack's tool list once, so the run's
//! catalog stays fixed for the run. A render may add tools only the model
//! sees, which no catalog lists; every render and tool call goes to the
//! Pack its id's first segment names, so a call reaches such a tool as it
//! reaches a catalog tool.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{self, Write as _};
use std::future::Future;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::pin::pin;
use std::sync::Arc;

use futures_util::FutureExt as _;
use futures_util::future::{Either, join_all, select};
use harness_plugin_loader::{Attachment, HostResources, Plugin, PluginSource, RunHandle};
use runvil_engine::Prompt;
use runvil_engine::ToolCatalog;
use runvil_engine::cancel::CancelHandle;
use runvil_engine::effect::PackToolSets;
use runvil_engine::packs::{PackRef, Prelude, RosterEntry};
use runvil_plugin::detail::{BuiltinPack, pack_id};
use runvil_plugin::{
    Pack, PackDescriptor, PackFactory, PackInfo, PackRegistry, RenderContext, ToolContext,
    ToolFiles,
};
use runvil_plugin_sys::{RV_API_MAJOR, RV_API_MINOR};
use runvil_types::{
    BoxFuture, Error, ErrorCode, ModelDescriptor, PackId, ToolCallOrigin, ToolDescriptor, ToolId,
    ToolOutput,
};
use serde_json::{Value, json};

use crate::PluginSet;
use crate::performers::panic_message;
use crate::recorder::make_recorder_error;

/// The Packs every Host has beside the ones its Plugins inserted:
/// `runvil/subagents`, and `runvil/user`, which marks a prompt that needs
/// a human. Neither offers tools or has a prelude. A run holds
/// `runvil/user` only when its setup has a user.
fn builtin_info(pack: BuiltinPack) -> PackInfo {
    let info = PackInfo::new(pack.fqn());
    match pack {
        BuiltinPack::Subagents => info
            .description(
                "Reserves the subagents name for the Engine's subagent tools, which are not built yet",
            )
            .help(
                "# `runvil/subagents`\n\nReserved Pack name for future Engine subagent tools. Declaring `uses: [subagents]` succeeds, but this Pack currently offers no tools or prelude globals.\n",
            ),
        BuiltinPack::User => info
            .description("Marks a prompt that needs a human; only a run with a user holds it")
            .help(
                "# `runvil/user`\n\nDeclare `uses: [user]` in frontmatter when a prompt expects interactive human messages delivered to the main chain via `tasks.receive()`. Runs launched without an interactive user mark `runvil/user` unavailable.\n",
            ),
    }
}

/// The instance of a built-in Pack, which offers no tools; see [`builtin_info`].
struct Builtin;

impl Pack for Builtin {
    fn tools(&self) -> Vec<ToolDescriptor> {
        Vec::new()
    }

    fn call<'a>(
        &'a self,
        cx: ToolContext<'a>,
        _args: Value,
    ) -> BoxFuture<'a, Result<ToolOutput, Error>> {
        let message = format!(
            "{} belongs to a built-in Pack, whose calls the Engine answers",
            cx.tool()
        );
        Box::pin(async move { Err(Error::from_text(ErrorCode::ToolOther, message)) })
    }
}

/// The vendor a bare `uses:` entry means.
const RUNVIL: &str = "runvil";

/// The reason a Pack is unavailable to a run whose call of its factory
/// panicked.
const FACTORY_PANICKED: &str = "the Pack's factory panicked";

/// The reason a Pack is unavailable to a run whose `tools` panicked.
const TOOLS_PANICKED: &str = "the Pack panicked in tools";

/// The reason a Pack is unavailable to a run whose `ready` panicked.
const READY_PANICKED: &str = "the Pack panicked in ready";

/// The built-in a run holds only when a user answers its main chain.
const USER: &str = BuiltinPack::User.fqn();

/// The reason [`USER`] is unavailable to a run with no user.
const NO_USER: &str = "this run has no user";

/// A position in this set's Plugin list, attachment list and execution list.
#[derive(Clone, Copy)]
pub(crate) struct PluginSlot(pub(crate) usize);

#[derive(Clone)]
pub(crate) enum PackBinding {
    Builtin,
    Rust(Arc<dyn PackFactory>),
    Plugin(PluginSlot),
}

/// The same slot indexes the load and its attachment, even on refusal.
#[derive(Default)]
pub(crate) struct HostAttachments(Vec<Result<Arc<Attachment>, Error>>);

impl HostAttachments {
    pub(crate) fn selected(
        plugins: &[Arc<Plugin>],
        settings: &BTreeMap<String, Value>,
    ) -> Result<Self, Error> {
        let mut entries = Vec::new();
        for plugin in plugins {
            if let Some(value) = settings.get(plugin.name()) {
                entries.push(Ok(plugin.attach_with(&value.to_string())?));
            } else {
                entries.push(Err(Error::setup(
                    "plugins",
                    "Plugin disabled for this Host",
                )));
            }
        }
        Ok(Self(entries))
    }

    #[cfg(test)]
    pub(crate) fn new(plugins: &[Arc<Plugin>]) -> Self {
        Self::configured(plugins, |_| None)
    }

    pub(crate) fn configured(
        plugins: &[Arc<Plugin>],
        settings: impl Fn(&Plugin) -> Option<Value>,
    ) -> Self {
        Self(
            plugins
                .iter()
                .map(|plugin| match settings(plugin) {
                    Some(value) => plugin.attach_with(&value.to_string()),
                    None => plugin.attach(),
                })
                .collect(),
        )
    }
}

#[derive(Default)]
struct PluginRuns(Vec<Option<Result<Arc<RunHandle>, Error>>>);

/// Borrow Host and request inputs only through creation. The snapshot
/// keeps the resulting handles, including runs where every Pack refused.
struct Creation<'a> {
    attachments: &'a HostAttachments,
    resources: &'a HostResources,
    runs: PluginRuns,
    required: bool,
    saved: Option<&'a Value>,
}

impl Creation<'_> {
    fn create(
        &mut self,
        binding: &PackBinding,
        installed: &Installed,
    ) -> Result<Arc<dyn Pack>, Error> {
        match binding {
            PackBinding::Builtin => Ok(Arc::new(Builtin)),
            PackBinding::Rust(factory) => factory.new_pack(&installed.id),
            PackBinding::Plugin(PluginSlot(index)) => {
                let host = self.attachments.0[*index].as_ref().map_err(Clone::clone)?;
                let run = self.runs.0[*index]
                    .get_or_insert_with(|| host.begin_run(self.resources.clone()))
                    .as_ref()
                    .map_err(Clone::clone)?;
                let id = installed.id.to_string();
                if let Some(manifest) = self.saved {
                    let metadata = &manifest["metadata"][&id];
                    let tools = manifest["tools"]
                        .as_array()
                        .ok_or_else(|| Error::setup("packs", "missing recorded tool list"))?;
                    run.restore_pack(&installed.info.fqn, tools, metadata)
                } else if self.required {
                    run.new_pack(&installed.info.fqn)
                } else {
                    run.extra_pack(&installed.info.fqn)
                }
            }
        }
    }
}

/// Frozen definitions shared by every Host using one Plugin set.
pub(crate) struct PackSet {
    installed: BTreeMap<Arc<str>, Installed>,
}

/// One installed Pack: its Pack id, its descriptor, and its factory or
/// the reason it was inserted unavailable.
#[derive(Clone)]
pub(crate) struct Installed {
    pub(crate) id: PackId,
    pub(crate) info: PackDescriptor,
    pub(crate) binding: Result<PackBinding, String>,
}

/// One `uses:` entry a run reads, and the prompt that declares it.
struct Declared<'a> {
    /// The entry.
    entry: &'a PackRef,
    /// The file of the linked prompt that declares the entry, or `None`
    /// for an entry of the run's own prompt.
    by: Option<&'a str>,
}

/// The `uses:` entries a run of `prompt` reads: those of `prompt`, in
/// declaration order, then those of each prompt it links, in the order of
/// the linked prompts' names. An entry that two of them declare, the same
/// vendor and Pack id, is read once, for the first of them.
fn declared(prompt: &Prompt) -> Vec<Declared<'_>> {
    let own = prompt
        .frontmatter()
        .uses()
        .iter()
        .map(|entry| Declared { entry, by: None });
    let linked = prompt.linked().flat_map(|linked| {
        let by = Some(linked.file());
        linked
            .frontmatter()
            .uses()
            .iter()
            .map(move |entry| Declared { entry, by })
    });
    let mut seen = BTreeSet::new();
    own.chain(linked)
        .filter(|declared| seen.insert((declared.entry.vendor(), declared.entry.id())))
        .collect()
}

/// One of a run's Packs as the run made it: its Pack id and
/// descriptor, with the run's instance or its refusal reason.
struct Made<'a> {
    id: &'a PackId,
    info: &'a PackDescriptor,
    pack: Result<Arc<dyn Pack>, String>,
    stage: PackStage,
}

/// Keep the actual refusal for the Engine. History gets only a fixed
/// category: a Plugin's error may contain private configuration.
#[derive(Clone, Copy)]
enum PackStage {
    Registration,
    User,
    Factory,
    Ready,
    Tools,
}

impl PackStage {
    fn recorded(manifest: &Value, installed: &Installed) -> Option<Self> {
        let row = manifest["roster"]
            .as_array()?
            .iter()
            .find(|row| row["fqn"] == installed.info.fqn.as_ref() && row["available"] == false)?;
        [Self::Factory, Self::Ready, Self::Tools]
            .into_iter()
            .find(|stage| row["reason"] == stage.refusal())
    }

    fn refusal(self) -> &'static str {
        match self {
            Self::Registration => "installed_unavailable",
            Self::User => "no_user",
            Self::Factory => "creation_failed",
            Self::Ready => "readiness_failed",
            Self::Tools => "tools_panicked",
        }
    }
}

impl PackSet {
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
                Ok(PackBinding::Builtin) => true,
                // Only Rust installers can insert an unavailable descriptor.
                // Neither Rust binding has a named Plugin slot to select.
                Ok(PackBinding::Rust(_)) | Err(_) => false,
            })
            .map(|(key, item)| (key.clone(), item.clone()))
            .collect();
        Self { installed }
    }

    /// A Rust installer can replace the registry. Match the actual factory,
    /// never a name that might now refer to another implementation.
    pub(crate) fn new(
        packs: PackRegistry,
        registrations: &[(Arc<dyn PackFactory>, PluginSlot)],
    ) -> Self {
        let inserted = packs.into_entries().map(|(info, id, factory)| {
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
        });
        let builtins = BuiltinPack::ALL.into_iter().filter_map(|pack| {
            let info = builtin_info(pack);
            let id = pack_id(info.fqn)?;
            let installed = Installed {
                id,
                info: info.into(),
                binding: Ok(PackBinding::Builtin),
            };
            Some((Arc::clone(&installed.info.fqn), installed))
        });
        Self {
            installed: inserted.chain(builtins).collect(),
        }
    }

    /// Every installed Pack, the built-ins and one inserted unavailable
    /// included, in FQN order.
    pub(crate) fn list(&self) -> impl Iterator<Item = &PackDescriptor> {
        self.installed.values().map(|installed| &installed.info)
    }

    /// Every installed Pack entry (id, metadata, and binding/reason), in FQN
    /// order, for cold-path help rendering.
    pub(crate) fn entries(&self) -> impl Iterator<Item = &Installed> {
        self.installed.values()
    }

    /// Picks the Packs a run of `prompt` holds, makes
    /// the run's instance of each, waits until each
    /// is ready or `cancel` fires, and takes the
    /// run's snapshot.
    ///
    /// A Pack whose factory refuses or panics, or whose `ready` fails, is
    /// unavailable to this run, with the reason, and so is `runvil/user`
    /// when `has_user` is false. Returns `None` when `cancel` fires before
    /// or during the ready wait, dropping the Pack instances without
    /// calling `Pack::tools()`.
    pub(crate) async fn snapshot(
        &self,
        prompt: &Prompt,
        has_user: bool,
        cancel: &CancelHandle,
        attachments: &HostAttachments,
        resources: &HostResources,
        saved: Option<&Value>,
    ) -> Option<RunPacks> {
        if cancel.is_canceled() {
            return None;
        }
        let mut creation = Creation {
            attachments,
            resources,
            runs: PluginRuns(vec![None; attachments.0.len()]),
            required: false,
            saved,
        };
        let (mut made, unresolved) = self.make(prompt, has_user, &mut creation);
        if !wait_ready(&mut made, cancel).await {
            return None;
        }
        Some(RunPacks::snapshot(prompt, made, unresolved, creation.runs))
    }

    /// Picks the Packs a run of `prompt` holds and makes the run's instance
    /// of each, in pick order, returning `(made, unresolved)`.
    ///
    /// Every installed Pack is included, the ones the `uses:` entries of
    /// `prompt` and of the prompts it links name first, less a Pack whose
    /// Pack id an unresolved entry names. A Pack inserted unavailable keeps
    /// its reason and is never made, and neither is [`USER`] when `has_user`
    /// is false (it is unavailable with [`NO_USER`]). A factory that refuses
    /// or panics leaves its Pack unavailable to this run with the reason.
    fn make(
        &self,
        prompt: &Prompt,
        has_user: bool,
        creation: &mut Creation<'_>,
    ) -> (Vec<Made<'_>>, BTreeMap<PackId, Option<String>>) {
        let mut fqns = Vec::new();
        let mut unresolved: BTreeMap<PackId, Option<String>> = BTreeMap::new();
        for Declared { entry, .. } in declared(prompt) {
            match self.find(entry) {
                Ok((fqn, _)) => fqns.push(fqn),
                Err(reason) => {
                    let known = unresolved.entry(entry.id().clone()).or_default();
                    if known.is_none() {
                        *known = reason;
                    }
                }
            }
        }
        // One prompt's entries share no Pack id, so only an entry of
        // another of the run's prompts leaves a resolved Pack here to
        // drop.
        fqns.retain(|fqn| {
            self.installed
                .get(*fqn)
                .is_some_and(|installed| !unresolved.contains_key(&installed.id))
        });
        let declared_len = fqns.len();
        fqns.reserve(self.installed.len().saturating_sub(declared_len));
        for (fqn, installed) in &self.installed {
            let fqn = fqn.as_ref();
            if !fqns[..declared_len].contains(&fqn) && !unresolved.contains_key(&installed.id) {
                fqns.push(fqn);
            }
        }
        let made = fqns
            .into_iter()
            .enumerate()
            .filter_map(|(index, fqn)| {
                creation.required = index < declared_len;
                let installed = self.installed.get(fqn)?;
                let (pack, stage) = match &installed.binding {
                    Err(reason) => (Err(reason.clone()), PackStage::Registration),
                    Ok(_) if fqn == USER && !has_user => (Err(NO_USER.to_owned()), PackStage::User),
                    Ok(PackBinding::Plugin(_))
                        if let Some(stage) = creation
                            .saved
                            .and_then(|m| PackStage::recorded(m, installed)) =>
                    {
                        (
                            Err(format!("{fqn} was unavailable in the recorded run")),
                            stage,
                        )
                    }
                    Ok(binding) => (new_pack(creation, binding, installed), PackStage::Factory),
                };
                Some(Made {
                    id: &installed.id,
                    info: &installed.info,
                    pack,
                    stage,
                })
            })
            .collect();
        (made, unresolved)
    }

    /// Checks that every Pack `prompt` or a prompt it links declares is
    /// installed with a factory; returns `RequirementsUnmet` naming each
    /// declared Pack that can serve no run of this Host.
    ///
    /// Only a run makes a Pack, so a factory that would refuse a run is no
    /// refusal here.
    pub(crate) fn check_declared(
        &self,
        prompt: &Prompt,
        attachments: &HostAttachments,
    ) -> Result<(), Error> {
        let mut notice = String::new();
        for Declared { entry, by } in declared(prompt) {
            let reason = match self.find(entry) {
                Ok((_, installed)) => match &installed.binding {
                    Err(reason) => reason.clone(),
                    Ok(PackBinding::Plugin(slot)) => match &attachments.0[slot.0] {
                        Ok(_) => continue,
                        Err(error) => error.to_string(),
                    },
                    Ok(_) => continue,
                },
                Err(reason) => reason.unwrap_or_else(|| {
                    format!("{}/{} is not installed", entry.vendor(), entry.id())
                }),
            };
            if notice.is_empty() {
                notice.push_str("the environment cannot satisfy this prompt:");
            }
            let id = entry.id();
            let _ = match by {
                Some(linked) => write!(notice, "\n- {linked}: {id} is unavailable: {reason}"),
                None => write!(notice, "\n- {id} is unavailable: {reason}"),
            };
        }
        if notice.is_empty() {
            Ok(())
        } else {
            Err(Error::new(
                ErrorCode::RequirementsUnmet,
                notice.clone(),
                notice,
            ))
        }
    }

    /// The installed Pack the `uses:` entry `entry` names, by FQN, or why
    /// the Host installed none.
    ///
    /// A bare entry means the `runvil` Pack of that id. One the Host did
    /// not install is unavailable naming the other vendor's Pack of that
    /// id, or simply missing, with no reason, when no vendor has one; a
    /// `vendor/name` the Host did not install is unavailable.
    fn find(&self, entry: &PackRef) -> Result<(&str, &Installed), Option<String>> {
        let mut other = None;
        for (fqn, installed) in &self.installed {
            if installed.id == *entry.id() {
                if fqn
                    .split_once('/')
                    .is_some_and(|(vendor, _)| vendor == entry.vendor())
                {
                    return Ok((fqn, installed));
                }
                other = Some(fqn);
            }
        }
        let wanted = format!("{}/{}", entry.vendor(), entry.id());
        if entry.vendor() != RUNVIL {
            return Err(Some(format!("{wanted} is not installed")));
        }
        Err(other.map(|other| {
            format!(
                "{id} means {wanted}, which is not installed; write {other} to use that Pack",
                id = entry.id(),
            )
        }))
    }
}

impl fmt::Debug for PackSet {
    /// Shows each installed Pack's FQN and Pack id, and whether it was
    /// inserted unavailable.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let installed = fmt::from_fn(|f| {
            let mut list = f.debug_list();
            for (fqn, installed) in &self.installed {
                let state = if installed.binding.is_ok() {
                    "installed"
                } else {
                    "unavailable"
                };
                list.entry(&(fqn, &installed.id, state));
            }
            list.finish()
        });
        f.debug_struct("PackSet")
            .field("installed", &installed)
            .finish()
    }
}

/// Creates the Pack instance or returns its refusal reason. A refusal is
/// logged at debug, and a panic is caught and logged at error.
fn new_pack(
    creation: &mut Creation<'_>,
    binding: &PackBinding,
    installed: &Installed,
) -> Result<Arc<dyn Pack>, String> {
    let id = &installed.id;
    match catch_unwind(AssertUnwindSafe(|| creation.create(binding, installed))) {
        Ok(Ok(pack)) => Ok(pack),
        Ok(Err(error)) => {
            tracing::debug!(
                pack = %id,
                fqn = installed.info.fqn.as_ref(),
                %error,
                "Pack factory refused this run; the Pack is unavailable to it"
            );
            Err(error.to_string())
        }
        Err(panic) => {
            tracing::error!(
                pack = %id,
                fqn = installed.info.fqn.as_ref(),
                panic = panic_message(&*panic),
                "Pack factory panicked; the Pack is unavailable to this run"
            );
            Err(FACTORY_PANICKED.to_owned())
        }
    }
}

/// Waits until the `ready` of each instance in `made` resolves, polling
/// them together, and updates each failed entry in place to `Err(reason)`.
/// Returns `false` when `cancel` fires before or during the wait.
async fn wait_ready(made: &mut [Made<'_>], cancel: &CancelHandle) -> bool {
    let waits = made.iter_mut().filter_map(|made| {
        let pack = Arc::clone(made.pack.as_ref().ok()?);
        let fqn = made.info.fqn.as_ref();
        // A Pack's `ready` must not panic, and one that does leaves only
        // its own Pack unavailable rather than unwinding through the run's
        // setup future. The call is inside the guarded future, because
        // `ready` can panic either while it builds the future or while the
        // future is polled.
        Some(async move {
            let ready = AssertUnwindSafe(async { pack.ready().await })
                .catch_unwind()
                .await;
            let result = match ready {
                Ok(result) => result,
                Err(panic) => {
                    tracing::error!(
                        fqn,
                        panic = panic_message(&*panic),
                        "Pack panicked in ready; the Pack is unavailable to this run"
                    );
                    Err(Error::from_text(ErrorCode::ToolOther, READY_PANICKED))
                }
            };
            if let Err(error) = result {
                tracing::warn!(
                    fqn,
                    %error,
                    "Pack will not be ready; this run treats it as unavailable"
                );
                made.stage = PackStage::Ready;
                made.pack = Err(error.to_string());
            }
        })
    });
    let joined = pin!(join_all(waits));
    // The cancel arm is polled first, so a run canceled already does not
    // wait.
    match select(cancel.canceled(), joined).await {
        Either::Left(((), _)) => false,
        Either::Right((_, _)) => !cancel.is_canceled(),
    }
}

/// The tool list `pack` offers, or the reason the run has none when
/// `tools` panics. A Pack's `tools` must not panic, and one that does
/// leaves only its own Pack unavailable rather than unwinding through the
/// run's setup future.
fn tools_of(pack: &dyn Pack) -> Result<Vec<ToolDescriptor>, String> {
    match catch_unwind(AssertUnwindSafe(|| pack.tools())) {
        Ok(tools) => Ok(tools),
        Err(panic) => {
            tracing::error!(
                panic = panic_message(&*panic),
                "Pack panicked in tools; the Pack is unavailable to this run"
            );
            Err(TOOLS_PANICKED.to_owned())
        }
    }
}

/// Captured as the prelude is built, so inspection never has to call a
/// Pack a second time or serialize its Lua source or native opener.
struct PreludeKinds {
    lua: bool,
    native: bool,
}

/// One run's frozen snapshot of its Pack instances, roster, preludes, and
/// tool catalog. It performs the run's renders and tool calls, and the
/// instances drop with it.
#[derive(Default)]
pub(crate) struct RunPacks {
    usable: BTreeMap<PackId, Arc<dyn Pack>>,
    pub(crate) roster: BTreeMap<PackId, RosterEntry>,
    pub(crate) catalog: ToolCatalog,
    pub(crate) preludes: Vec<Prelude>,
    refusals: BTreeMap<Arc<str>, PackStage>,
    prelude_kinds: Vec<PreludeKinds>,
    // Drop after the usable Packs and preludes. Pending calls also retain
    // their own parents through the loader's Pack handles.
    _plugins: PluginRuns,
}

impl RunPacks {
    /// Takes the snapshot of the run's `made` Packs, which share no Pack id.
    ///
    /// Every Pack in `made` whose `pack` is `Ok` and whose `tools` succeeds is
    /// usable, and its validated tools join the run's catalog in Pack id order.
    /// Each declared Pack id the pick could not resolve that `unresolved` gives
    /// a reason for is unavailable with that reason; one with no reason stays
    /// out, so the run finds it missing.
    fn snapshot(
        prompt: &Prompt,
        made: Vec<Made<'_>>,
        unresolved: BTreeMap<PackId, Option<String>>,
        plugins: PluginRuns,
    ) -> RunPacks {
        let mut seen = BTreeSet::new();
        let mut usable_tools: BTreeMap<&PackId, Vec<ToolDescriptor>> = BTreeMap::new();
        let mut usable_infos: BTreeMap<&PackId, &PackDescriptor> = BTreeMap::new();
        let mut usable: BTreeMap<PackId, Arc<dyn Pack>> = BTreeMap::new();
        let mut roster: BTreeMap<PackId, RosterEntry> = BTreeMap::new();
        let mut refusals = BTreeMap::new();

        for mut made in made {
            let entry = match made.pack.and_then(|pack| {
                made.stage = PackStage::Tools;
                let tools = tools_of(pack.as_ref())?;
                Ok((pack, tools))
            }) {
                Ok((pack, tools)) => {
                    usable_tools.insert(made.id, validated(made.id, tools, &mut seen));
                    usable_infos.insert(made.id, made.info);
                    usable.insert(made.id.clone(), pack);
                    let vendor = made
                        .info
                        .fqn
                        .split_once('/')
                        .map_or(made.info.fqn.as_ref(), |(vendor, _)| vendor);
                    RosterEntry::Usable {
                        vendor: vendor.to_owned(),
                    }
                }
                Err(reason) => {
                    refusals.insert(Arc::clone(&made.info.fqn), made.stage);
                    RosterEntry::Unavailable { reason }
                }
            };
            roster.insert(made.id.clone(), entry);
        }
        roster.extend(unresolved.into_iter().filter_map(|(name, reason)| {
            Some((name, RosterEntry::Unavailable { reason: reason? }))
        }));
        let catalog =
            ToolCatalog::new(usable_tools.into_values().flatten()).unwrap_or_else(|error| {
                tracing::warn!(%error, "the run's catalog failed after per-tool validation");
                ToolCatalog::default()
            });
        let mut seen_preludes = BTreeSet::new();
        let (preludes, prelude_kinds) = declared(prompt)
            .into_iter()
            .filter(|Declared { entry, .. }| seen_preludes.insert(entry.id()))
            .filter_map(|Declared { entry, .. }| {
                let info = usable_infos.get(entry.id())?;
                let native = usable.get(entry.id()).and_then(|pack| {
                    match catch_unwind(AssertUnwindSafe(|| pack.native_prelude())) {
                        Ok(native) => native,
                        Err(panic) => {
                            tracing::error!(
                                pack = %entry.id(),
                                panic = panic_message(&*panic),
                                "Pack panicked in native_prelude"
                            );
                            None
                        }
                    }
                });
                let kinds = PreludeKinds {
                    lua: info.prelude.is_some(),
                    native: native.is_some(),
                };
                let prelude = match (native, info.prelude.as_deref()) {
                    (None, None) => return None,
                    (None, Some(source)) => Prelude::new(entry.id().clone(), source),
                    (Some(native), source) => runvil_plugin::detail::attach_native(
                        Prelude::new(entry.id().clone(), source.unwrap_or_default()),
                        native,
                    ),
                };
                Some((prelude, kinds))
            })
            .unzip();
        RunPacks {
            usable,
            roster,
            catalog,
            preludes,
            refusals,
            prelude_kinds,
            _plugins: plugins,
        }
    }

    /// Describe only the approved loads and the snapshot the Engine will
    /// receive. A winning slot is the final binding, even if a Rust
    /// installer replaced an earlier registration with the same name.
    pub(crate) fn manifest(&self, set: &PluginSet) -> Result<Value, Error> {
        let plugins = set.plugins().iter().enumerate().map(|(slot, plugin)| {
            let kind = match plugin.source() {
                PluginSource::Linked => "linked",
                PluginSource::Library(_) => "library",
                _ => "unknown",
            };
            let offered: Vec<_> = plugin
                .packs()
                .iter()
                .map(|info| info.fqn.as_ref())
                .collect();
            let winning: Vec<_> = offered
                .iter()
                .copied()
                .filter(|fqn| {
                    matches!(
                        set.packs.installed.get(*fqn).map(|pack| &pack.binding),
                        Some(Ok(PackBinding::Plugin(PluginSlot(winner)))) if *winner == slot
                    )
                })
                .collect();
            json!({
                "slot": slot,
                "kind": kind,
                "name": plugin.name(),
                "version": plugin.version(),
                "abi": {"major": RV_API_MAJOR, "minor": RV_API_MINOR},
                "offered": offered,
                "winning": winning,
            })
        });
        let installed: BTreeMap<_, _> = set.packs.entries().map(|pack| (&pack.id, pack)).collect();
        let roster = self.roster.iter().map(|(id, entry)| {
            let pack = installed.get(id);
            let fqn = pack.map(|pack| pack.info.fqn.as_ref());
            let (kind, slot) = match pack.map(|pack| &pack.binding) {
                Some(Ok(PackBinding::Builtin)) => ("builtin", None),
                Some(Ok(PackBinding::Plugin(PluginSlot(slot)))) => ("plugin", Some(*slot)),
                Some(Ok(PackBinding::Rust(_)) | Err(_)) => ("rust", None),
                None => ("missing", None),
            };
            let reason = match entry {
                RosterEntry::Usable { .. } => None,
                RosterEntry::Unavailable { .. } => Some(
                    fqn.and_then(|name| self.refusals.get(name))
                        .map_or("not_installed", |stage| stage.refusal()),
                ),
            };
            json!({
                "id": id,
                "fqn": fqn,
                "kind": kind,
                "plugin_slot": slot,
                "available": reason.is_none(),
                "reason": reason,
            })
        });
        let preludes = self.preludes.iter().zip(&self.prelude_kinds).map(|(prelude, kinds)| {
            json!({"pack": prelude.pack(), "lua": kinds.lua, "native": kinds.native})
        });
        let tools = self
            .catalog
            .tools()
            .iter()
            .map(|(_, info)| serde_json::to_value(info.as_ref()))
            .collect::<Result<Vec<_>, _>>()
            .map_err(make_recorder_error)?;
        let metadata: serde_json::Map<String, Value> = self
            .usable
            .iter()
            .filter_map(|(id, pack)| {
                let value = catch_unwind(AssertUnwindSafe(|| pack.catalog_metadata()))
                    .unwrap_or_else(|_| {
                        tracing::warn!(pack = %id, "Pack panicked while reading catalog metadata");
                        Value::Null
                    });
                (!value.is_null()).then(|| (id.to_string(), value))
            })
            .collect();
        Ok(Value::Object(
            [
                ("plugins".into(), plugins.collect()),
                ("roster".into(), roster.collect()),
                ("preludes".into(), preludes.collect()),
                ("tools".into(), Value::Array(tools)),
                ("metadata".into(), Value::Object(metadata)),
            ]
            .into_iter()
            .collect(),
        ))
    }

    /// Only a winning catalog entry can subscribe to completed history.
    pub(crate) fn observer(&self, tool: &ToolId) -> Option<Arc<dyn Pack>> {
        self.catalog.get(tool).filter(|info| info.observe_replay)?;
        self.usable.get(&tool.pack()).cloned()
    }

    /// Calls `tool` on its Pack instance with `args`, lending it `origin`,
    /// `model`, and `files`.
    pub(crate) fn call(
        &self,
        tool: ToolId,
        alias: String,
        origin: ToolCallOrigin,
        model: Option<ModelDescriptor>,
        args: Value,
        files: Arc<dyn ToolFiles>,
    ) -> impl Future<Output = Result<ToolOutput, Error>> + Send + 'static {
        let pack = self.usable.get(&tool.pack()).cloned();
        async move {
            let Some(pack) = pack else {
                tracing::error!(
                    tool = %tool,
                    alias = %alias,
                    "a ToolCall names a tool of no usable Pack of the run"
                );
                return Err(Error::new(
                    ErrorCode::Internal,
                    format!("tool `{alias}` ({tool}) belongs to no usable Pack of this run"),
                    ErrorCode::Internal.prose(),
                ));
            };
            let cx = ToolContext::new(&tool, &origin, files.as_ref());
            let cx = match &model {
                Some(model) => cx.with_model(model)?,
                None => cx,
            };
            pack.call(cx, args).await
        }
    }

    /// Asks each usable Pack's `render` once per non-empty set, one at a
    /// time. A Pack the run cannot use has no catalog tool, so no render
    /// asks for it; should one, its tools pass through as offered. A Pack
    /// whose render fails fails the whole render, with an error that names
    /// the Pack and holds the Pack's own as its cause.
    pub(crate) fn render(
        &self,
        entry: String,
        model: ModelDescriptor,
        offered: Vec<PackToolSets<ToolDescriptor>>,
    ) -> impl Future<Output = Result<Vec<PackToolSets<ToolDescriptor>>, Error>> + Send + 'static
    {
        let packs: Vec<Option<Arc<dyn Pack>>> = offered
            .iter()
            .map(|sets| self.usable.get(&sets.pack).cloned())
            .collect();
        async move {
            let mut rendered = offered;
            for (sets, pack) in rendered.iter_mut().zip(packs) {
                let Some(pack) = pack else {
                    tracing::error!(pack = %sets.pack, "a Render names no usable Pack of the run");
                    continue;
                };
                let pack_id = &sets.pack;
                for set in [&mut sets.static_set, &mut sets.dynamic_set] {
                    if !set.is_empty() {
                        let tools = std::mem::take(set);
                        *set = pack
                            .render(RenderContext::new(&entry, &model), tools)
                            .await
                            .map_err(|error| {
                                Error::from_text(
                                    ErrorCode::ToolOther,
                                    format!("the {pack_id} Pack could not render its tools"),
                                )
                                .with_cause(&error)
                            })?;
                    }
                }
            }
            Ok(rendered)
        }
    }
}

impl fmt::Debug for RunPacks {
    /// Shows each Pack's name and state, and the catalog's tool ids.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let packs = fmt::from_fn(|f| {
            let mut list = f.debug_list();
            for (name, entry) in &self.roster {
                let state = match entry {
                    RosterEntry::Usable { .. } => "usable",
                    RosterEntry::Unavailable { .. } => "unavailable",
                };
                list.entry(&(name, state));
            }
            list.finish()
        });
        f.debug_struct("RunPacks")
            .field("packs", &packs)
            .field("catalog", &self.catalog)
            .finish_non_exhaustive()
    }
}

/// The tools of the Pack whose id is `pack` that pass validation: a
/// tool must sit under the Pack's id and must not repeat an id in
/// `seen`. A tool that fails is logged and dropped, so it costs only
/// itself.
fn validated(
    pack: &PackId,
    tools: Vec<ToolDescriptor>,
    seen: &mut BTreeSet<ToolId>,
) -> Vec<ToolDescriptor> {
    tools
        .into_iter()
        .filter(|tool| {
            let Ok(id) = ToolId::from_tool_info(tool) else {
                tracing::warn!(
                    pack = %pack,
                    tool = %tool.qualified_name(),
                    "a Pack's tool id escapes its Pack id; dropped"
                );
                return false;
            };
            if !pack.contains(&id) {
                tracing::warn!(
                    pack = %pack,
                    tool = %id,
                    "a Pack's tool id escapes its Pack id; dropped"
                );
                return false;
            }
            if !seen.insert(id.clone()) {
                tracing::warn!(
                    pack = %pack,
                    tool = %id,
                    "a Pack's tool id repeats an earlier tool; dropped"
                );
                return false;
            }
            true
        })
        .collect()
}

#[cfg(test)]
#[path = "packs-tests.rs"]
mod tests;

#[cfg(test)]
mod manifest_tests {
    use runvil_plugin_sdk as sdk;

    use super::*;

    struct Linked;

    impl sdk::Plugin for Linked {
        const NAME: &'static str = "pair";
        const VERSION: &'static str = "1.2";
        const PACKS: &'static [sdk::PackInfo] = &[
            sdk::PackInfo::new("vendor/extra"),
            sdk::PackInfo::new("vendor/other"),
        ];

        fn load() -> Result<Self, sdk::Refusal> {
            Ok(Self)
        }
    }

    struct Extra;

    impl Pack for Extra {
        fn tools(&self) -> Vec<ToolDescriptor> {
            let tool = ToolDescriptor::new("z", "unused", json!({"type": "object"}))
                .with_pack("extra")
                .with_wire_name("Z")
                .with_output_schema(json!({"type": "string"}))
                .with_destructive_hint(Some(false))
                .with_survives_stop(true);
            vec![
                tool.clone(),
                tool.clone().with_pack("outside"),
                tool,
                ToolDescriptor::new("a", "second", json!({})).with_pack("extra"),
            ]
        }

        fn call<'a>(
            &'a self,
            _: ToolContext<'a>,
            _: Value,
        ) -> BoxFuture<'a, Result<ToolOutput, Error>> {
            unreachable!()
        }
    }

    #[tokio::test]
    async fn manifest_uses_final_slots_and_validated_catalog_without_private_data() {
        let (set, _) = PluginSet::builder()
            .with_rust_plugin(|registry| {
                registry.insert(PackInfo::new("vendor/extra"), |_: &PackId| {
                    Ok(Arc::new(Extra) as Arc<dyn Pack>)
                })?;
                registry.insert(
                    PackInfo::new("vendor/declared").prelude("private prelude"),
                    |_: &PackId| Ok(Arc::new(Builtin) as Arc<dyn Pack>),
                )?;
                registry.insert_unavailable(
                    PackInfo::new("vendor/disabled"),
                    Error::from_text(ErrorCode::ToolOther, "private configuration"),
                )
            })
            .with_plugin(sdk::entry::<Linked>)
            .with_plugin(sdk::entry::<Linked>)
            .build();
        let source = "---\nname: demo\ndescription: d\nrunvil: 0\nuses: [vendor/declared]\n---\n\n## Only\n\nDone.\n";
        let prompt = Prompt::parse(&|_: &str| Ok(source.to_owned()), "demo").unwrap();
        let mut resources = HostResources::new();
        resources
            .provide("vendor/private", || unreachable!())
            .unwrap();
        let packs = set
            .packs
            .snapshot(
                &prompt,
                false,
                &CancelHandle::new(),
                &HostAttachments::new(set.plugins()),
                &resources,
                None,
            )
            .await
            .unwrap();
        let manifest = packs.manifest(&set).unwrap();
        assert!(!manifest.to_string().contains("private"));
        assert_eq!(
            manifest["plugins"][0],
            json!({
                "slot": 0, "name": "pair", "version": "1.2", "kind": "linked",
                "abi": {"major": RV_API_MAJOR, "minor": RV_API_MINOR},
                "offered": ["vendor/extra", "vendor/other"], "winning": ["vendor/other"]
            })
        );
        assert_eq!(manifest["plugins"][1]["winning"], json!([]));
        let pack = |id: &str| {
            manifest["roster"]
                .as_array()
                .unwrap()
                .iter()
                .find(|pack| pack["id"] == id)
                .unwrap()
        };
        assert_eq!(pack("disabled")["reason"], "installed_unavailable");
        assert_eq!(pack("extra")["kind"], "rust");
        assert_eq!(pack("extra")["available"], true);
        assert_eq!(pack("other")["plugin_slot"], 0);
        assert_eq!(pack("other")["reason"], "creation_failed");
        let mut saved = manifest.clone();
        for row in saved["roster"].as_array_mut().unwrap() {
            if row["id"] == "other" {
                row["reason"] = json!("readiness_failed");
            }
        }
        let replay = set
            .packs
            .snapshot(
                &prompt,
                false,
                &CancelHandle::new(),
                &HostAttachments::new(set.plugins()),
                &resources,
                Some(&saved),
            )
            .await
            .unwrap();
        assert_eq!(replay.manifest(&set).unwrap(), saved);
        assert_eq!(pack("user")["kind"], "builtin");
        assert_eq!(pack("user")["reason"], "no_user");
        assert_eq!(
            manifest["preludes"],
            json!([{"pack":"declared","lua":true,"native":false}])
        );
        let tools = Extra.tools();
        assert_eq!(manifest["tools"], json!([tools[0], tools[3]]));
    }
}
