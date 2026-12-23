//! The execute subtree's ambient run state, model role fill, and startup
//! requirements check.
//!
//! [`ChainState`] is built once in [`run`](super::run), as the root
//! chain's state, and travels through the execute subtree as parameter one
//! (`ctx: &ChainState`). It holds the run's one [`SharedState`], the
//! [`PromptState`] of the prompt its chain runs, and the fields a chain's
//! fork replaces. The invariant: a new run-scoped concern becomes a field
//! here, never a new parameter: a field of [`SharedState`] when it is the
//! same for every chain, a field of [`PromptState`] when it is the same
//! for every chain that runs one prompt, and a field of [`ChainState`]
//! when a fork replaces it. Per-call data (a section, a `var` snapshot)
//! stays in parameters or on the per-section frame.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fmt::Write as _;
use std::sync::atomic::AtomicU32;
use std::sync::{Arc, LazyLock};

use runvil_engine_types::cancel::CancelHandle;
use runvil_engine_types::emitter::{Emitter, EventSink};
use runvil_engine_types::error::place;
use runvil_engine_types::event::Event;
use runvil_engine_types::ids::{ChainId, TaskId};
use runvil_engine_types::models::{ModelCatalog, ModelInfo, ModelRole, ThinkingMode};
use runvil_engine_types::packs::{PackId, Prelude};
use runvil_engine_types::seed::LuaRandom;
use runvil_engine_types::tools::ToolCatalog;
use runvil_engine_types::untrusted::GuardNonce;
use runvil_lua::{RosterEntry, ToolSet};
use runvil_prompt::{Prompt, RoleRequirements};
use runvil_types::{ModelBinding, ModelInvocation, ModelSet};
use runvil_vfs::{Store, VfsRef};

use super::params::{RunLimits, RunParams};
use crate::{Error, error};

/// A task's reporting handles: its task-scoped event emitter and its
/// model-turn counter.
#[derive(Clone, Debug)]
pub(super) struct ReportingHandles {
    /// The task-scoped event emitter, which also knows whether the run
    /// captures raw model-turn bodies.
    pub(super) emitter: Arc<Emitter>,
    /// The model-turn counter the task advances.
    pub(super) turns: Arc<AtomicU32>,
}

/// The run-wide state every chain of one run shares: one `Arc` per run,
/// built with the root chain's state and never forked.
///
/// Every field is the same for every chain. Its handles are fixed for the
/// run, though the cancel flag and the event buffer change behind them.
struct SharedState {
    /// Each prompt of the run with its sets, under the name
    /// [`Prompt::file`] gives it: the run's own prompt and every prompt
    /// that one links.
    prompts: BTreeMap<String, Arc<PromptState>>,
    /// The untrusted-envelope nonce, derived once here from the run's seed
    /// so every wrap in the run shares it.
    nonce: GuardNonce,
    /// The source of each section VM's `math.random` seed, derived once
    /// here from the run's seed. A section entry's own seed comes from it
    /// and the entry's id.
    lua_random: LuaRandom,
    /// The run's VFS handle: the files the run's tool calls work in. Chain
    /// steps acquire or spawn their access capabilities from it.
    vfs: VfsRef,
    /// The run's resource limits.
    limits: RunLimits,
    /// The run's event buffer, shared by every chain's emitter, spawned
    /// task chains' included, and drained through the context's
    /// `take_events`.
    events: EventSink,
    /// The run's cancel flag: polled between chain steps and installed on
    /// every section VM's instruction hook. It is the one handle the params
    /// hold, the flag the caller supplies with `RunParams::with_cancel` and
    /// keeps its own clone of.
    cancel: CancelHandle,
    /// The refusal the run's first step fails with: what the run's
    /// prompts require that the params lack, or `None` when they lack
    /// nothing.
    refusal: Option<Error>,
    /// The failure the run's first step fails with when the caller's
    /// arguments are not a JSON object or do not match the `args`
    /// declaration of the run's own prompt, or `None` when they match.
    args_refusal: Option<Error>,
    /// The run's `started_at` rendered as RFC 3339, stamped into every
    /// section's `sys.when`.
    when: Arc<str>,
    /// The caller's model catalog, shared across every section VM.
    catalog: Arc<ModelCatalog>,
    /// Test-only: installs the raw `tools.call_as_model` shim in every
    /// section VM, so a fixture section can yield one model-issued
    /// `tool_call` at the scheduler's dispatch arm without going through a
    /// loop shim.
    #[cfg(test)]
    raw_shims: bool,
}

/// One prompt of a run with the sets its sections run over: built once
/// with the run, for the run's own prompt and for each prompt that one
/// links, and shared by every chain that runs the prompt.
///
/// Nothing changes a set during the run, so every reader, every section
/// VM among them, shares it with no lock and no copy.
#[derive(Clone)]
struct PromptState {
    /// The prompt.
    prompt: Arc<Prompt>,
    /// The prompt's tool set: the run's catalog and roster, with the Packs
    /// this prompt declares as the declared ones.
    tool_set: Arc<ToolSet>,
    /// The prompt's model set: filled from the params' role map, with the
    /// thinking switch each role of this prompt declares.
    model_set: Arc<ModelSet>,
    /// The preludes of the Packs the prompt declares, in declaration
    /// order: every section VM of the prompt installs each one before
    /// `require`.
    preludes: Arc<[Prelude]>,
}

impl PromptState {
    /// Builds the state of `prompt`, one of the run's prompts, and records in
    /// `requirements` what the prompt requires that the run lacks: each
    /// declared Pack the roster lacks or lists as unable to serve, and each
    /// declared role requirement the role's model falls short of. `linked`
    /// says whether `prompt` is one the run's own prompt links, so its gaps
    /// name it.
    ///
    /// The prompt's preludes are those whose Pack the prompt declares, in the
    /// prompt's declaration order, so a section installs no prelude of a Pack
    /// that only another prompt declares.
    fn build(
        prompt: Arc<Prompt>,
        linked: bool,
        models: &BTreeMap<ModelRole, ModelInfo>,
        tools: &ToolCatalog,
        roster: Option<&BTreeMap<PackId, RosterEntry>>,
        preludes: &[Prelude],
        requirements: &mut Requirements,
    ) -> Self {
        let by = linked.then(|| prompt.file());
        let model_set = fill_model_set(&prompt, by, models, requirements);
        requirements.check_packs(&prompt, by, roster);
        let uses = prompt.frontmatter().uses();
        let tool_set = ToolSet::new(
            uses.iter().map(|entry| entry.id().clone()).collect(),
            roster.cloned().unwrap_or_default(),
            tools.clone(),
        );
        let preludes = uses
            .iter()
            .flat_map(|entry| {
                preludes
                    .iter()
                    .filter(move |prelude| prelude.pack() == entry.id())
            })
            .cloned()
            .collect();
        Self {
            prompt,
            tool_set: Arc::new(tool_set),
            model_set: Arc::new(model_set),
            preludes,
        }
    }

    /// The resolved tool-loop cap per `models.loop` call in the prompt's
    /// sections: its frontmatter's `max_tool_iterations` over the default
    /// of `limits`, held to their ceiling.
    fn max_tool_iterations(&self, limits: &RunLimits) -> usize {
        let cap = self
            .prompt
            .frontmatter()
            .max_tool_iterations()
            .unwrap_or(limits.max_tool_iterations);
        cap.min(limits.tool_iterations_ceiling).get() as usize
    }

    /// The prompt's top-level section count, the preamble included, which
    /// its sections read as `sys.section_count`.
    fn section_count(&self) -> usize {
        runvil_prompt::detail::sections(&self.prompt).len()
    }
}

/// A store, with the id of the chain it was made for.
pub(super) struct ChainStore {
    /// The store: a set of files in memory that sits outside the run's
    /// VFS handle and never leaves the run, so the caller reaches it only
    /// through the store view of a `Vfs` effect.
    pub(super) store: Store,
    /// The id of the chain the store was made for: the root chain's for
    /// the store the run starts with, and the chain of an executed prompt
    /// for a store an `execute` made. A `Vfs` effect names its store by
    /// it.
    pub(super) made_for: ChainId,
}

impl ChainStore {
    /// A new, empty store made for the chain `made_for`.
    fn new(made_for: ChainId) -> Arc<Self> {
        Arc::new(Self {
            store: Store::new(),
            made_for,
        })
    }
}

/// One chain's state: the run's [`SharedState`], the [`PromptState`] of
/// the prompt the chain runs, and the fields a chain's fork replaces.
///
/// Cheap to clone: a clone shares the run's state, the prompt's state,
/// this chain's store, and its reporting handles, so it advances the same
/// turn counter.
/// The three sanctioned forks: [`with_task`](Self::with_task) giving a
/// spawned chain its own task emitter and turn counter,
/// [`with_args`](Self::with_args) giving the chain of a `call` or a
/// `tasks.spawn` the arguments it was passed, and
/// [`with_prompt`](Self::with_prompt) giving the chain of an `execute`
/// another of the run's prompts to run, with its arguments and a store of
/// its own.
#[derive(Clone)]
pub(crate) struct ChainState {
    /// The run-wide state every chain of the run shares.
    shared: Arc<SharedState>,
    /// The prompt this chain runs, with its sets: the run's own prompt for
    /// the root chain, and the prompt of the chain it was forked from
    /// unless [`with_prompt`](Self::with_prompt) replaced it.
    prompt: Arc<PromptState>,
    /// The store this chain's `store` calls operate on: the one made with
    /// the run for the root chain, and the store of the chain it was
    /// forked from unless [`with_prompt`](Self::with_prompt) made it a new
    /// one. `None` once [`release_ended`](Self::release_ended) let go of
    /// it at the chain's end, so a store is freed when the last chain that
    /// shared it has ended.
    store: Option<Arc<ChainStore>>,
    /// This context's reporting handles: the root task's at construction,
    /// a spawned chain's own after [`with_task`](Self::with_task). The Lua
    /// layer's seams (`require`'s library loads, `log`, teardown, the
    /// shared tool-dispatch body) take the emitter too, so their reports
    /// land in the buffer in order with the scheduler's own.
    reporting: ReportingHandles,
    /// The chain's arguments, a JSON object: the `args` global of every
    /// section the chain enters and the `{{ args }}` substitution source.
    /// Nothing writes it.
    args: Arc<serde_json::Value>,
}

impl ChainState {
    /// Builds the run's shared state and the root chain's state for one
    /// run of `prompt` over `params`, which it consumes.
    #[must_use]
    pub(super) fn root(prompt: Arc<Prompt>, args: &str, params: RunParams) -> Self {
        let RunParams {
            seed,
            started_at,
            report_debug,
            cancel,
            limits,
            vfs,
            models,
            catalog,
            tools,
            packs,
            preludes,
        } = params;
        let mut requirements = Requirements::default();
        requirements.check_run(&models, &tools, packs.as_ref());
        // The run's own prompt first, then each prompt it links in the
        // order of their names: the order the refusal notice lists their
        // gaps in.
        let own = Arc::new(PromptState::build(
            prompt,
            false,
            &models,
            &tools,
            packs.as_ref(),
            &preludes,
            &mut requirements,
        ));
        let mut prompts = BTreeMap::from([(own.prompt.file().to_owned(), Arc::clone(&own))]);
        for linked in own.prompt.linked() {
            let state = PromptState::build(
                Arc::clone(linked),
                true,
                &models,
                &tools,
                packs.as_ref(),
                &preludes,
                &mut requirements,
            );
            prompts.insert(linked.file().to_owned(), Arc::new(state));
        }
        let prompt = &own.prompt;
        let refusal = requirements.refusal(prompt);
        let events = EventSink::default();
        // The root chain - the main walk - is task `0`.
        let emitter = Arc::new(Emitter::new(
            events.clone(),
            TaskId::from(ChainId::root()),
            report_debug,
        ));
        let (args, args_refusal) = match runvil_prompt::detail::accept_args(prompt, args) {
            Ok(args) => (Arc::new(args), None),
            Err(refusal) => (empty_args(), Some(refusal)),
        };
        Self {
            shared: Arc::new(SharedState {
                prompts,
                nonce: GuardNonce::from_seed(&seed),
                lua_random: LuaRandom::from_seed(&seed),
                vfs,
                limits,
                events,
                cancel,
                refusal,
                args_refusal,
                when: Arc::from(started_at.to_rfc3339()),
                catalog: Arc::new(catalog),
                #[cfg(test)]
                raw_shims: false,
            }),
            prompt: own,
            store: Some(ChainStore::new(ChainId::root())),
            reporting: ReportingHandles {
                emitter,
                turns: Arc::new(AtomicU32::new(0)),
            },
            args,
        }
    }

    /// The run-wide state, for a test hook that writes it.
    ///
    /// # Panics
    /// Panics once the state has been cloned, because every clone shares
    /// the one [`SharedState`]. The hooks run before the run starts, when
    /// nothing has cloned it yet.
    #[cfg(test)]
    fn shared_mut_for_test(&mut self) -> &mut SharedState {
        Arc::get_mut(&mut self.shared)
            .expect("a test hook writes the run-wide state before anything clones it")
    }

    /// Exposes the raw `tools.call_as_model` shim in every section VM this
    /// run starts, so a test fixture can drive the scheduler's `tool_call`
    /// arm with one model-issued call.
    #[cfg(test)]
    pub(crate) fn expose_raw_shims_for_test(&mut self) {
        self.shared_mut_for_test().raw_shims = true;
    }

    /// Sets the model set of the run's own prompt to `set`, so a test can
    /// run a prompt over bindings it builds by hand. Call it on the root
    /// chain's state before the run starts: every section VM of that
    /// prompt shares the set it finds here.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn with_models_for_test(mut self, set: ModelSet) -> Self {
        let own = Arc::new(PromptState {
            model_set: Arc::new(set),
            ..PromptState::clone(&self.prompt)
        });
        self.shared_mut_for_test()
            .prompts
            .insert(own.prompt.file().to_owned(), Arc::clone(&own));
        self.prompt = own;
        self
    }

    /// The prompt this chain runs.
    pub(super) fn prompt(&self) -> &Arc<Prompt> {
        &self.prompt.prompt
    }

    /// The run's cancel flag.
    pub(super) fn cancel(&self) -> &CancelHandle {
        &self.shared.cancel
    }

    /// The run's untrusted-envelope nonce.
    pub(super) fn nonce(&self) -> &GuardNonce {
        &self.shared.nonce
    }

    /// The run's source of each section VM's `math.random` seed.
    pub(super) fn lua_random(&self) -> &LuaRandom {
        &self.shared.lua_random
    }

    /// The run's VFS handle.
    pub(super) fn vfs(&self) -> &VfsRef {
        &self.shared.vfs
    }

    /// The run's `started_at` rendered as RFC 3339.
    pub(super) fn when(&self) -> &Arc<str> {
        &self.shared.when
    }

    /// The preludes of the Packs this chain's prompt declares.
    pub(super) fn preludes(&self) -> &[Prelude] {
        &self.prompt.preludes
    }

    /// The resolved tool-loop cap per `models.loop` call in this prompt's
    /// sections.
    pub(super) fn max_tool_iterations(&self) -> usize {
        self.prompt.max_tool_iterations(&self.shared.limits)
    }

    /// The top-level section count of this chain's prompt.
    pub(super) fn section_count(&self) -> usize {
        self.prompt.section_count()
    }

    /// Test-only: whether raw shims are enabled for this run.
    #[cfg(test)]
    pub(super) fn raw_shims(&self) -> bool {
        self.shared.raw_shims
    }

    /// The store this chain's `store` calls operate on, with the id of the
    /// chain it was made for. Every store view the Engine makes for the
    /// chain derives from it.
    ///
    /// # Errors
    /// Returns an `Internal` failure once the chain has ended and let go
    /// of its store: a live chain always holds one.
    pub(super) fn store(&self) -> crate::Result<&ChainStore> {
        self.store
            .as_deref()
            .ok_or_else(|| crate::error::make_internal_error("a live chain holds its store"))
    }

    /// Lets go of the chain's store and arguments at the chain's end. The
    /// store itself goes once every chain that shared it has let go, and
    /// `args` resets to a shared empty JSON object so an ended chain in the
    /// append-only arena drops its strong reference to large `args` payloads.
    pub(super) fn release_ended(&mut self) {
        self.store = None;
        self.args = empty_args();
    }

    /// The prompt the run holds under `name`, the name [`Prompt::file`]
    /// gives it: the run's own prompt or one it links. `None` when the
    /// run holds no prompt under that name.
    pub(super) fn prompt_named(&self, name: &str) -> Option<&Arc<Prompt>> {
        self.shared.prompts.get(name).map(|state| &state.prompt)
    }

    /// The chain's arguments, a JSON object.
    pub(super) fn args(&self) -> &Arc<serde_json::Value> {
        &self.args
    }

    /// The run's resource limits.
    pub(super) fn limits(&self) -> RunLimits {
        self.shared.limits
    }

    /// This context's reporting handles: its task-scoped emitter and its
    /// model-turn counter.
    pub(super) fn reporting(&self) -> &ReportingHandles {
        &self.reporting
    }

    /// This context's task-scoped emitter: where every report the
    /// scheduler makes on this chain goes.
    pub(super) fn emitter(&self) -> &Arc<Emitter> {
        &self.reporting.emitter
    }

    /// Drains the run's event buffer: every event pushed since the last
    /// drain, in push order. The run's `step` calls this once per step,
    /// and its `deliver` once per message, and each returns the batch to
    /// the caller.
    pub(super) fn take_events(&self) -> Vec<Event> {
        self.shared.events.take()
    }

    /// The model-turn counter this context advances.
    pub(super) fn turns(&self) -> &Arc<AtomicU32> {
        &self.reporting.turns
    }

    /// The tool set of the prompt this chain runs, the one every section
    /// VM of that prompt holds.
    pub(super) fn tool_set(&self) -> &Arc<ToolSet> {
        &self.prompt.tool_set
    }

    /// The binding of the `default` role in the model set of the prompt
    /// this chain runs: the model a chain that starts that prompt starts
    /// on. It is `None` when the caller supplied no model.
    pub(super) fn default_binding(&self) -> Option<&ModelBinding> {
        self.prompt.model_set.binding(ModelRole::Default.as_str())
    }

    /// The model set of the prompt this chain runs, shared with every
    /// section VM of that prompt.
    pub(super) fn model_set(&self) -> &Arc<ModelSet> {
        &self.prompt.model_set
    }

    /// The caller's model catalog, shared with every section VM of the run.
    pub(super) fn model_catalog(&self) -> &Arc<ModelCatalog> {
        &self.shared.catalog
    }

    /// The refusal the run's first step fails with, or `None` when the
    /// params lack nothing the run's prompts require.
    pub(super) fn refusal(&self) -> Option<&Error> {
        self.shared.refusal.as_ref()
    }

    /// The failure the run's first step fails with, or `None` when the
    /// `args` declaration of the run's own prompt accepts the caller's
    /// arguments.
    pub(super) fn args_refusal(&self) -> Option<&Error> {
        self.shared.args_refusal.as_ref()
    }

    /// The context a contained chain runs under when a `call` or a
    /// `tasks.spawn` passed it arguments: `args` in place of the caller's.
    /// An object is the chain's arguments as given, and a string is the
    /// one field `text` of them. The prompt's `args` declaration describes
    /// what a caller passes a chain that starts the prompt, so nothing
    /// checks these arguments against it.
    #[must_use]
    pub(super) fn with_args(&self, args: serde_json::Value) -> Self {
        let args = match args {
            serde_json::Value::String(text) => {
                serde_json::json!({ runvil_prompt::detail::TEXT_FIELD: text })
            }
            object => object,
        };
        Self {
            shared: Arc::clone(&self.shared),
            prompt: Arc::clone(&self.prompt),
            store: self.store.as_ref().map(Arc::clone),
            reporting: self.reporting.clone(),
            args: Arc::new(args),
        }
    }

    /// The context the chain of an `execute` runs under: the prompt the
    /// run holds under `name`, with that prompt's own sets; `args`, a JSON
    /// object, as the chain's arguments; and a new, empty store made for
    /// the chain `made_for`, in place of this chain's. The reporting
    /// handles stay, as does everything the run shares. `None` when the
    /// run holds no prompt under `name`.
    #[must_use]
    pub(super) fn with_prompt(
        &self,
        name: &str,
        args: serde_json::Value,
        made_for: ChainId,
    ) -> Option<Self> {
        let prompt = Arc::clone(self.shared.prompts.get(name)?);
        Some(Self {
            shared: Arc::clone(&self.shared),
            prompt,
            store: Some(ChainStore::new(made_for)),
            reporting: self.reporting.clone(),
            args: Arc::new(args),
        })
    }

    /// The context a spawned task chain runs under: an emitter stamping
    /// the chain's own `task` on every report, and `turns` in place of the
    /// run's counter, so its turn numbers, and `tasks.status`'s `turns`,
    /// count only its own rounds.
    #[must_use]
    pub(super) fn with_task(&self, task: TaskId, turns: Arc<AtomicU32>) -> Self {
        Self {
            shared: Arc::clone(&self.shared),
            prompt: Arc::clone(&self.prompt),
            store: self.store.as_ref().map(Arc::clone),
            reporting: ReportingHandles {
                emitter: Arc::new(self.reporting.emitter.for_task(task)),
                turns,
            },
            args: Arc::clone(&self.args),
        }
    }
}

/// One shared empty JSON object installed in place of an ended chain's
/// `args` or a fresh chain's `var` so no new empty map is allocated.
pub(super) fn empty_args() -> Arc<serde_json::Value> {
    static EMPTY: LazyLock<Arc<serde_json::Value>> =
        LazyLock::new(|| Arc::new(serde_json::Value::Object(serde_json::Map::new())));
    Arc::clone(&EMPTY)
}

impl fmt::Debug for ChainState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ChainState")
            .field("shared", &self.shared)
            .field("prompt", &self.prompt)
            .field(
                "store_made_for",
                &self.store.as_ref().map(|held| &held.made_for),
            )
            .field("reporting", &self.reporting)
            .field("args", &self.args)
            .finish()
    }
}

impl fmt::Debug for SharedState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut state = f.debug_struct("SharedState");
        #[cfg(test)]
        state.field("raw_shims", &self.raw_shims);
        state
            .field("prompts", &self.prompts.keys().collect::<Vec<_>>())
            .field("nonce", &self.nonce)
            .field("lua_random", &self.lua_random)
            .field("vfs", &"<VfsRef>")
            .field("limits", &self.limits)
            .field("events", &self.events)
            .field("cancel", &self.cancel)
            .field("refusal", &self.refusal)
            .field("args_refusal", &self.args_refusal)
            .field("when", &self.when)
            .field("catalog", &self.catalog)
            .finish()
    }
}

impl fmt::Debug for PromptState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PromptState")
            .field("prompt", &self.prompt)
            .field("tool_set", &self.tool_set)
            .field("model_set", &self.model_set)
            .field(
                "preludes",
                &self.preludes.iter().map(Prelude::pack).collect::<Vec<_>>(),
            )
            .finish()
    }
}

/// Builds the model set of `prompt` from the caller's role map and checks
/// what the prompt declares against the models that fill the roles. `by`
/// is the name of `prompt` when it is a linked prompt, and `None` for the
/// run's own.
fn fill_model_set(
    prompt: &Prompt,
    by: Option<&str>,
    models: &BTreeMap<ModelRole, ModelInfo>,
    requirements: &mut Requirements,
) -> ModelSet {
    let mut set = ModelSet::default();
    let Some(default) = models.get(&ModelRole::Default) else {
        return set;
    };
    for role in ModelRole::ALL {
        let info = models.get(&role).unwrap_or(default).clone();
        let declared = prompt.frontmatter().role_requirements(role);
        let minimum = declared.and_then(RoleRequirements::min_context);
        let thinking = declared.and_then(RoleRequirements::thinking);
        if let Some(minimum) = minimum
            && info.context().is_none_or(|ctx| ctx < minimum)
        {
            requirements.push_model(UnmetRequirement {
                by: by.map(str::to_owned),
                role,
                check: RequirementCheck::ContextMinimum,
                required: minimum.to_string(),
                actual: info
                    .context()
                    .map_or_else(|| "none".to_owned(), |ctx| ctx.to_string()),
            });
        }
        if let Some((required, actual)) = failed_thinking(thinking, &info) {
            requirements.push_model(UnmetRequirement {
                by: by.map(str::to_owned),
                role,
                check: RequirementCheck::Thinking,
                required: required.to_owned(),
                actual: actual.to_owned(),
            });
        }
        let binding = ModelBinding::new(
            role.as_str(),
            info.description(),
            info.id().clone(),
            ModelInvocation::new().with_thinking(thinking),
            info.context(),
        )
        .with_max_output(info.max_output())
        .with_catalog_info(info);
        set.push(binding);
    }
    set
}

/// The thinking requirement `info`'s thinking mode fails, as what the
/// prompt required and what the model provides, or `None` when the mode
/// meets it: `thinking: true` needs a model that can think, and
/// `thinking: false` needs one that can run without thinking.
fn failed_thinking(
    thinking: Option<bool>,
    info: &ModelInfo,
) -> Option<(&'static str, &'static str)> {
    match (thinking, info.thinking()) {
        (Some(true), Some(ThinkingMode::Never)) => Some(("thinking: true", "Never")),
        (Some(true), None) => Some(("thinking: true", "none")),
        (Some(false), Some(ThinkingMode::Always)) => Some(("thinking: false", "Always")),
        (Some(false), None) => Some(("thinking: false", "none")),
        _ => None,
    }
}

/// The first line of every refusal notice.
const NOTICE_HEADER: &str = "the environment cannot satisfy this prompt:";

/// What the run's params lack for the run's prompts, its own and every
/// prompt that one links, gathered when the run is built. The run's first
/// step fails with its notice unless it is empty.
#[derive(Debug, Default)]
struct Requirements {
    /// The model requirements that the models filling the roles fall short
    /// of, and the `default` role a non-empty role map leaves unfilled.
    unmet_models: Vec<UnmetRequirement>,
    /// The declared Packs the roster lacks or lists as unable to serve,
    /// each prompt's in declaration order. A Pack two prompts declare is
    /// here once, for the first of them.
    unmet_packs: Vec<UnmetPack>,
    /// The reserved Pack ids, such as `adhoc`, that the run's tool catalog
    /// or Pack roster names. The Engine holds the tools under a reserved
    /// Pack id itself, so no Pack may take one.
    reserved: BTreeSet<PackId>,
}

impl Requirements {
    /// Checks what the params give every prompt of the run alike: records
    /// each reserved Pack id that a tool of `catalog` or a Pack of
    /// `roster`, usable or not, has, and the `default` role when `models`
    /// holds entries but none for it.
    fn check_run(
        &mut self,
        models: &BTreeMap<ModelRole, ModelInfo>,
        catalog: &ToolCatalog,
        roster: Option<&BTreeMap<PackId, RosterEntry>>,
    ) {
        self.reserved = catalog
            .tools()
            .iter()
            .map(|(id, _)| id.pack())
            .chain(roster.into_iter().flat_map(BTreeMap::keys).cloned())
            .filter(PackId::is_reserved)
            .collect();
        if !models.is_empty() && !models.contains_key(&ModelRole::Default) {
            self.unmet_models.push(UnmetRequirement {
                by: None,
                role: ModelRole::Default,
                check: RequirementCheck::Unbound,
                required: "a model".to_owned(),
                actual: "none".to_owned(),
            });
        }
    }

    /// Checks each Pack `prompt` declares against `roster`, when the run
    /// has one. `by` is the name of `prompt` when it is a linked prompt,
    /// and `None` for the run's own. A Pack that an earlier prompt's check
    /// already recorded is not recorded again.
    fn check_packs(
        &mut self,
        prompt: &Prompt,
        by: Option<&str>,
        roster: Option<&BTreeMap<PackId, RosterEntry>>,
    ) {
        let Some(roster) = roster else {
            return;
        };
        for entry in prompt.frontmatter().uses() {
            let id = entry.id();
            let reason = match roster.get(id) {
                None => None,
                Some(RosterEntry::Unavailable { reason }) => Some(reason.clone()),
                Some(RosterEntry::Usable { .. }) => continue,
            };
            if self.unmet_packs.iter().all(|unmet| unmet.id != *id) {
                self.unmet_packs.push(UnmetPack {
                    by: by.map(str::to_owned),
                    id: id.clone(),
                    reason,
                });
            }
        }
    }

    /// Records a model requirement that the model filling a role falls
    /// short of.
    fn push_model(&mut self, unmet: UnmetRequirement) {
        self.unmet_models.push(unmet);
    }

    /// Returns the `RequirementsUnmet` failure the run's first step ends
    /// with, whose message and prose are the refusal notice, or `None` when
    /// nothing blocks the run. `prompt` is the run's own prompt.
    fn refusal(&self, prompt: &Prompt) -> Option<Error> {
        let notice = self.notice()?;
        let error = error::make_requirements_unmet_error(notice);
        let own = std::iter::once((prompt, None));
        let linked = prompt
            .linked()
            .map(|linked| (&**linked, Some(linked.file())));
        let placed = own.chain(linked).find_map(|(prompt, by)| {
            let key = self.gap_key(by)?;
            Some((prompt, runvil_prompt::detail::key_line(prompt, key)))
        });
        Some(match placed {
            Some((prompt, line)) => place(error, prompt.file(), line),
            None => error,
        })
    }

    /// The frontmatter key of the first gap in the notice that the prompt
    /// `by` names caused, or `None` when it caused none.
    fn gap_key(&self, by: Option<&str>) -> Option<&'static str> {
        if self
            .unmet_packs
            .iter()
            .any(|unmet| unmet.by.as_deref() == by)
        {
            return Some("uses");
        }
        self.unmet_models
            .iter()
            .any(|unmet| {
                unmet.by.as_deref() == by
                    && matches!(
                        unmet.check,
                        RequirementCheck::ContextMinimum | RequirementCheck::Thinking
                    )
            })
            .then_some("models")
    }

    /// Returns the refusal notice, which explains what blocks the run, or
    /// `None` when nothing does.
    fn notice(&self) -> Option<String> {
        if self.unmet_models.is_empty() && self.unmet_packs.is_empty() && self.reserved.is_empty() {
            return None;
        }
        let write_prefix = |out: &mut String, by: Option<&str>| {
            if let Some(linked) = by {
                let _ = write!(out, "{linked}: ");
            }
        };
        let mut notice = String::from(NOTICE_HEADER);
        for UnmetPack { by, id, reason } in &self.unmet_packs {
            if reason.is_none() {
                notice.push_str("\n- ");
                write_prefix(&mut notice, by.as_deref());
                let _ = write!(notice, "missing required Pack: {id}");
            }
        }
        for UnmetPack { by, id, reason } in &self.unmet_packs {
            if let Some(reason) = reason {
                notice.push_str("\n- ");
                write_prefix(&mut notice, by.as_deref());
                let _ = write!(notice, "{id} is unavailable: {reason}");
            }
        }
        for id in &self.reserved {
            let _ = write!(
                notice,
                "\n- the run's tool catalog or Pack roster names the Pack id {id}, \
                 which the Engine reserves"
            );
        }
        for unmet in &self.unmet_models {
            let role = unmet.role.as_str();
            notice.push_str("\n- ");
            write_prefix(&mut notice, unmet.by.as_deref());
            let _ = match unmet.check {
                RequirementCheck::ContextMinimum => write!(
                    notice,
                    "role '{role}': requires a context of at least {} tokens; \
                     the model filling it provides {}",
                    unmet.required, unmet.actual
                ),
                RequirementCheck::Thinking => write!(
                    notice,
                    "role '{role}': requires '{}'; \
                     the thinking capability of the model filling it is {}",
                    unmet.required, unmet.actual
                ),
                RequirementCheck::Unbound => write!(
                    notice,
                    "role '{role}': requires {}; \
                     the caller's role map has no '{role}' entry",
                    unmet.required
                ),
            };
        }
        Some(notice)
    }
}

/// A declared Pack the roster cannot give the run.
#[derive(Debug)]
struct UnmetPack {
    /// The name of the linked prompt that declares the Pack, or `None`
    /// when the run's own prompt declares it.
    by: Option<String>,
    /// The Pack's id.
    id: PackId,
    /// Why the roster lists the Pack as unable to serve, or `None` for a
    /// Pack the roster lacks.
    reason: Option<String>,
}

/// A model requirement that the model filling a role falls short of, or a
/// role the caller left without a model.
#[derive(Debug)]
struct UnmetRequirement {
    /// The name of the linked prompt that declares the requirement, or
    /// `None` when the run's own prompt declares it or no prompt does.
    by: Option<String>,
    /// The role whose requirement failed.
    role: ModelRole,
    /// Which requirement check failed.
    check: RequirementCheck,
    /// What the prompt required.
    required: String,
    /// What the filling model provides.
    actual: String,
}

/// Which model requirement check failed.
#[derive(Debug, Clone, Copy)]
enum RequirementCheck {
    /// The role's context minimum exceeds the context of the model that
    /// fills the role.
    ContextMinimum,
    /// The role's thinking requirement is one the filling model's info
    /// fails to satisfy.
    Thinking,
    /// The caller's role map holds entries but none for the `default`
    /// role.
    Unbound,
}

#[cfg(test)]
#[path = "context-tests.rs"]
mod tests;
