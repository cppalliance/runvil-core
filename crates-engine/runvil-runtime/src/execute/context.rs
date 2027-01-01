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
use std::num::NonZeroU32;
use std::sync::atomic::AtomicU32;
use std::sync::{Arc, LazyLock};

use runvil_context::{resolve_role_descriptor, resolve_role_options};
use runvil_engine_types::cancel::CancelHandle;
use runvil_engine_types::emitter::{Emitter, EventSink};
use runvil_engine_types::event::Event;
use runvil_engine_types::ids::{ChainId, TaskId};
use runvil_engine_types::packs::Prelude;
use runvil_engine_types::seed::LuaRandom;
use runvil_engine_types::untrusted::GuardNonce;
use runvil_lua::{RosterEntry, ToolSet};
use runvil_prompt::{ModelRequirements, Prompt};
use runvil_types::{
    Error, ErrorCode, ErrorFact, ModelBinding, ModelBindingOptions, ModelBindings, ModelRole,
    ModelTarget, PackId, ThinkingSupport, is_reserved_pack_id, place,
};
use runvil_vfs::{Store, VfsRef};

use super::params::{RunLimits, RunParams};

/// A task's reporting handles: its task-scoped event emitter and its
/// model-turn counter.
#[derive(Clone, Debug)]
pub(super) struct ReportingHandles {
    /// The task-scoped event emitter, which also knows whether the run
    /// captures model-turn debug events.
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
    /// The caller's cancel handle, kept distinct from the private child that
    /// stamp exhaustion also cancels.
    caller_cancel: CancelHandle,
    /// The run's cancel flag: polled between chain steps and installed on
    /// every section VM's instruction hook. This private child observes
    /// caller cancellation and also interrupts Lua on stamp exhaustion.
    cancel: CancelHandle,
    /// The first failure after version checks. Invalid arguments take
    /// precedence over missing requirements.
    refusal: Option<Error>,
    /// The run's `started_at` rendered as RFC 3339, stamped into every
    /// section's `sys.when`.
    when: Arc<str>,
    /// Graph-wide model requirements computed once on the root prompt.
    model_requirements: Arc<ModelRequirements>,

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
    model_set: Arc<ModelBindings>,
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
        prompt_order: usize,
        linked: bool,
        model_set: Arc<ModelBindings>,
        params: &RunParams,
        requirements: &mut Requirements,
    ) -> Self {
        let prefix = if linked {
            format!("{}: ", prompt.file())
        } else {
            String::new()
        };
        requirements.check_packs(&prompt, prompt_order, &prefix, params.packs.as_deref());
        let uses = prompt.frontmatter().uses();
        let tool_set = ToolSet::with_shared_roster(
            uses.iter().map(|entry| entry.id().clone()).collect(),
            params.packs.clone(),
            params.tools.clone(),
        );
        let preludes = uses
            .iter()
            .flat_map(|entry| {
                params
                    .preludes
                    .iter()
                    .filter(move |prelude| prelude.pack() == entry.id())
            })
            .cloned()
            .collect();
        Self {
            prompt,
            tool_set: Arc::new(tool_set),
            model_set,
            preludes,
        }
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
/// spawned chain its own task emitter, turn counter and any supplied arguments,
/// [`with_args`](Self::with_args) giving a `call` the arguments it was passed, and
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
    #[cfg(test)]
    pub(super) fn root(prompt: Arc<Prompt>, args: &str, params: RunParams) -> Self {
        Self::prepare(prompt, args, params).0
    }

    pub(super) fn prepare(
        prompt: Arc<Prompt>,
        args: &str,
        params: RunParams,
    ) -> (Self, super::scheduler::models::Snapshot) {
        let model_requirements = Arc::new(prompt.model_requirements().clone());
        let mut prompt_order = BTreeMap::from([(prompt.file().to_owned(), 0usize)]);
        for (index, linked) in prompt.linked().enumerate() {
            prompt_order.insert(linked.file().to_owned(), index + 1);
        }
        let mut requirements = Requirements::default();
        let model_set = Arc::new(requirements.fill_model_set(
            &prompt,
            &model_requirements,
            &prompt_order,
            &params,
        ));
        // Check the main prompt first, then linked prompts in name order.
        let own = Arc::new(PromptState::build(
            prompt,
            0,
            false,
            Arc::clone(&model_set),
            &params,
            &mut requirements,
        ));
        let mut prompts = BTreeMap::from([(own.prompt.file().to_owned(), Arc::clone(&own))]);
        for (index, linked) in own.prompt.linked().enumerate() {
            let state = PromptState::build(
                Arc::clone(linked),
                index + 1,
                true,
                Arc::clone(&model_set),
                &params,
                &mut requirements,
            );
            prompts.insert(linked.file().to_owned(), Arc::new(state));
        }
        let (args, refusal) = match runvil_prompt::detail::accept_args(&own.prompt, args) {
            Ok(args) => (
                Arc::new(args),
                params
                    .selection_error
                    .clone()
                    .or_else(|| requirements.refusal(&params)),
            ),
            Err(error) => (empty_args(), Some(error)),
        };
        let cancel = params.cancel.child();
        let events = EventSink::for_run(own.prompt.frontmatter().name(), cancel.clone());
        // The root chain - the main walk - is task `0`.
        let emitter = Arc::new(Emitter::new(
            events.clone(),
            TaskId::from(ChainId::root()),
            params.report_debug,
        ));
        let initial = super::scheduler::models::Snapshot {
            catalog: params.catalog,
            roles: params.models,
            selection: params.selection,
            requirements: Arc::clone(&model_requirements),
        };
        (
            Self {
                shared: Arc::new(SharedState {
                    prompts,
                    nonce: GuardNonce::from_seed(&params.seed),
                    lua_random: LuaRandom::from_seed(&params.seed),
                    vfs: params.vfs,
                    limits: params.limits,
                    events,
                    caller_cancel: params.cancel,
                    cancel,
                    refusal,
                    when: Arc::from(params.started_at.to_rfc3339()),
                    model_requirements,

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
            },
            initial,
        )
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
    pub(crate) fn with_models_for_test(mut self, set: ModelBindings) -> Self {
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

    /// Whether the caller's own cancel handle is set.
    pub(super) fn caller_canceled(&self) -> bool {
        self.shared.caller_cancel.is_canceled()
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
        let limits = &self.shared.limits;
        self.prompt()
            .frontmatter()
            .max_tool_iterations()
            .unwrap_or(limits.max_tool_iterations)
            .min(limits.tool_iterations_ceiling)
            .get() as usize
    }

    /// The top-level section count of this chain's prompt.
    pub(super) fn section_count(&self) -> usize {
        runvil_prompt::detail::sections(self.prompt()).len()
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

    pub(super) fn stamps_exhausted(&self) -> bool {
        self.shared.events.exhausted()
    }

    #[cfg(test)]
    pub(super) fn set_next_stamp(&self, task: TaskId, next: u32) {
        self.shared.events.set_next_stamp(task, next);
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
    #[cfg(test)]
    pub(super) fn default_binding(&self) -> Option<&ModelBinding> {
        self.prompt.model_set.binding(ModelRole::DEFAULT)
    }

    /// The model set of the prompt this chain runs, shared with every
    /// section VM of that prompt.
    pub(super) fn model_set(&self) -> &Arc<ModelBindings> {
        &self.prompt.model_set
    }

    /// The prompt's base binding for `role` (carrying its merged thinking
    /// and minimum-context requirements even when startup had no models).
    pub(super) fn role_base(&self, role: &ModelRole) -> ModelBinding {
        if let Some(binding) = self.prompt.model_set.binding(role.as_str()) {
            return binding.clone();
        }
        let declared = self.shared.model_requirements.get(role.as_str());
        let thinking = declared.and_then(runvil_prompt::ModelRequirement::thinking);
        let minimum = declared.and_then(runvil_prompt::ModelRequirement::min_context);
        ModelBinding::anonymous(role.clone(), thinking).with_minimum_context(minimum)
    }

    /// The first argument or requirements failure, if any.
    pub(super) fn refusal(&self) -> Option<&Error> {
        self.shared.refusal.as_ref()
    }

    /// The context a `call` runs under with `args` in place of the caller's.
    /// An object is the chain's arguments as given, and a string is the
    /// one field `text` of them. The prompt's `args` declaration describes
    /// what a caller passes a chain that starts the prompt, so nothing
    /// checks these arguments against it.
    #[must_use]
    pub(super) fn with_args(&self, args: serde_json::Value) -> Self {
        Self {
            shared: Arc::clone(&self.shared),
            prompt: Arc::clone(&self.prompt),
            store: self.store.as_ref().map(Arc::clone),
            reporting: self.reporting.clone(),
            args: Arc::new(chain_args(args)),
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

    /// A spawned chain reports under its own task and counts only its own
    /// rounds. It shares the parent's arguments unless given its own.
    #[must_use]
    pub(super) fn with_task(&self, task: TaskId, args: Option<serde_json::Value>) -> Self {
        Self {
            shared: Arc::clone(&self.shared),
            prompt: Arc::clone(&self.prompt),
            store: self.store.as_ref().map(Arc::clone),
            reporting: ReportingHandles {
                emitter: Arc::new(self.reporting.emitter.for_task(task)),
                turns: Arc::new(AtomicU32::new(0)),
            },
            args: match args {
                Some(args) => Arc::new(chain_args(args)),
                None => Arc::clone(&self.args),
            },
        }
    }
}

/// A string argument becomes the single text field without copying its buffer.
pub(super) fn chain_args(args: serde_json::Value) -> serde_json::Value {
    let serde_json::Value::String(text) = args else {
        return args;
    };
    let mut fields = serde_json::Map::new();
    fields.insert(
        runvil_prompt::detail::TEXT_FIELD.to_owned(),
        serde_json::Value::String(text),
    );
    serde_json::Value::Object(fields)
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
            .field("caller_cancel", &self.caller_cancel)
            .field("refusal", &self.refusal)
            .field("when", &self.when)
            .field("model_requirements", &self.model_requirements)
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

enum FirstSite {
    Key {
        prompt: Arc<Prompt>,
        key: &'static str,
    },
    Location {
        file: String,
        line: Option<NonZeroU32>,
    },
}

/// Collects the refusal notice in display order while preserving location
/// priority (`uses` before `models` within each prompt, root before linked).
#[derive(Default)]
struct Requirements {
    first: Option<((usize, bool), FirstSite)>,
    reported: BTreeSet<PackId>,
    missing: String,
    unavailable: String,
    models: String,
}

impl Requirements {
    fn record_site(&mut self, priority: (usize, bool), site: FirstSite) {
        if self
            .first
            .as_ref()
            .is_none_or(|(existing, _)| priority < *existing)
        {
            self.first = Some((priority, site));
        }
    }

    fn check_packs(
        &mut self,
        prompt: &Arc<Prompt>,
        prompt_order: usize,
        prefix: &str,
        roster: Option<&BTreeMap<PackId, RosterEntry>>,
    ) {
        let Some(roster) = roster else { return };
        for entry in prompt.frontmatter().uses() {
            let id = entry.id();
            let reason = match roster.get(id) {
                Some(RosterEntry::Usable { .. }) => continue,
                Some(RosterEntry::Unavailable { reason }) => Some(reason),
                None => None,
            };
            if !self.reported.insert(id.clone()) {
                continue;
            }
            self.record_site(
                (prompt_order, false),
                FirstSite::Key {
                    prompt: Arc::clone(prompt),
                    key: "uses",
                },
            );
            if let Some(reason) = reason {
                let _ = write!(
                    self.unavailable,
                    "\n- {prefix}{id} is unavailable: {reason}"
                );
            } else {
                let _ = write!(self.missing, "\n- {prefix}missing required Pack: {id}");
            }
        }
    }

    /// Binds every declared role (plus optional undeclared `default`) against
    /// `params.models` using declared fallbacks and records any missing or
    /// unmet role requirements before section 1 runs.
    fn fill_model_set(
        &mut self,
        root: &Arc<Prompt>,
        requirements: &ModelRequirements,
        prompt_order: &BTreeMap<String, usize>,
        params: &RunParams,
    ) -> ModelBindings {
        let mut set = ModelBindings::default();
        let root_file = root.file();
        for (role, req) in requirements {
            let minimum = req.min_context();
            let thinking = req.thinking();
            let resolved =
                resolve_role_descriptor(&params.models, role, |r| requirements.fallback_of(r));
            let Some(info) = resolved else {
                let site = &req.locations()[0];
                let order = prompt_order.get(site.file()).copied().unwrap_or(usize::MAX);
                self.record_site(
                    (order, true),
                    FirstSite::Location {
                        file: site.file().to_owned(),
                        line: site.line(),
                    },
                );
                let prefix = if site.file() == root_file {
                    String::new()
                } else {
                    format!("{}: ", site.file())
                };
                if let Some(fallback) = req.fallback() {
                    let _ = write!(
                        self.models,
                        "\n- {prefix}role '{}': no model assigned (fallback '{}' is also unbound)",
                        role.as_str(),
                        fallback.as_str()
                    );
                } else {
                    let _ = write!(
                        self.models,
                        "\n- {prefix}role '{}': no model assigned",
                        role.as_str()
                    );
                }
                continue;
            };
            let caller_opts =
                resolve_role_options(&params.selection, role, |r| requirements.fallback_of(r))
                    .cloned()
                    .unwrap_or_default();
            let binding = ModelBinding::new(
                ModelTarget::role(role.clone()),
                info.description(),
                info.id().clone(),
                ModelBindingOptions::new(),
                info.context(),
            )
            .with_required_thinking(thinking)
            .with_catalog_info(info.clone());
            let mut gap = |site: &runvil_prompt::ModelDeclarationSite,
                           reason: fmt::Arguments<'_>| {
                let order = prompt_order.get(site.file()).copied().unwrap_or(usize::MAX);
                self.record_site(
                    (order, true),
                    FirstSite::Location {
                        file: site.file().to_owned(),
                        line: site.line(),
                    },
                );
                let prefix = if site.file() == root_file {
                    String::new()
                } else {
                    format!("{}: ", site.file())
                };
                let _ = write!(
                    self.models,
                    "\n- {prefix}role '{}': {reason}",
                    role.as_str()
                );
            };
            if let Some(minimum) = minimum
                && info.context().is_none_or(|ctx| ctx < minimum)
            {
                let site = req.min_context_site().unwrap_or(&req.locations()[0]);
                let actual = info
                    .context()
                    .map_or_else(|| "none".to_owned(), |ctx| ctx.to_string());
                gap(
                    site,
                    format_args!(
                        "requires a context of at least {minimum} tokens; \
                        the model filling it provides {actual}"
                    ),
                );
            }
            let mode = info.thinking();
            // A switchable deployment can still require an active default
            // level or budget to honor the prompt's switch.
            let mut role_thinking_failed = false;
            if let Some(on) = thinking
                && let Err(error) = binding.effective_options(false)
            {
                role_thinking_failed = true;
                let site = req.thinking_site().unwrap_or(&req.locations()[0]);
                let mismatch = match (on, mode) {
                    (true, Some(ThinkingSupport::Never)) => Some("Never"),
                    (false, Some(ThinkingSupport::Always)) => Some("Always"),
                    (_, None) => Some("none"),
                    _ => None,
                };
                if let Some(actual) = mismatch {
                    gap(
                        site,
                        format_args!(
                            "requires 'thinking: {on}'; \
                            the thinking capability of the model filling it is {actual}"
                        ),
                    );
                } else {
                    gap(site, format_args!("requires 'thinking: {on}'; {error}"));
                }
            }
            let binding = binding.with_binding_options(caller_opts.clone());
            if !role_thinking_failed
                && !caller_opts.is_empty()
                && let Err(error) = binding.effective_options(false)
            {
                gap(&req.locations()[0], format_args!("{error}"));
            }
            set.push(binding.with_minimum_context(minimum));
        }

        // Undeclared `default` stays optional at launch while remaining
        // available for implicit calls and `models.get("default")`.
        if !requirements.contains(ModelRole::DEFAULT)
            && let Some(info) = params.models.get(ModelRole::DEFAULT)
        {
            let default_role = ModelRole::default_role();
            let caller_opts = resolve_role_options(&params.selection, &default_role, |_| None)
                .cloned()
                .unwrap_or_default();
            let binding = ModelBinding::new(
                ModelTarget::role(default_role),
                info.description(),
                info.id().clone(),
                ModelBindingOptions::new(),
                info.context(),
            )
            .with_catalog_info(info.clone())
            .with_binding_options(caller_opts.clone());
            if !caller_opts.is_empty()
                && let Err(error) = binding.effective_options(false)
            {
                let order = prompt_order.get(root_file).copied().unwrap_or(0);
                self.record_site(
                    (order, true),
                    FirstSite::Location {
                        file: root_file.to_owned(),
                        line: None,
                    },
                );
                let _ = write!(self.models, "\n- role 'default': {error}");
            }
            set.push(binding);
        }
        set
    }

    /// Run-wide gaps have no prompt location and appear once, regardless
    /// of how many prompts share the catalog, roster and role map.
    fn refusal(mut self, params: &RunParams) -> Option<Error> {
        let roster = params.packs.as_deref();
        let mut reserved: BTreeSet<_> = roster
            .into_iter()
            .flat_map(BTreeMap::keys)
            .filter(|id| is_reserved_pack_id(id))
            .cloned()
            .collect();
        // A catalog tool also exposes its Pack in Lua. Keep any earlier
        // declaration's diagnostic and report each conflict only once.
        for (tool, _) in params.tools.tools() {
            let id = tool.pack();
            if is_reserved_pack_id(&id) {
                reserved.insert(id);
            } else if let Some((pack, RosterEntry::Unavailable { reason })) =
                roster.and_then(|entries| entries.get_key_value(&id))
                && self.reported.insert(id)
            {
                let _ = write!(
                    self.unavailable,
                    "\n- the tool catalog includes tools from unavailable Pack {pack}: {reason}"
                );
            }
        }
        if self.first.is_none() && self.unavailable.is_empty() && reserved.is_empty() {
            return None;
        }
        let mut notice = String::from("the environment cannot satisfy this prompt:");
        notice.push_str(&self.missing);
        notice.push_str(&self.unavailable);
        for id in reserved {
            let _ = write!(
                notice,
                "\n- the run's tool catalog or Pack roster names the Pack id {id}, \
                 which the Engine reserves"
            );
        }
        notice.push_str(&self.models);
        let mut error = Error::from_text(ErrorCode::RequirementsUnmet, notice);
        if !self.reported.is_empty() {
            let reason = if self.reported.iter().all(|id| id.as_str() == "user") {
                "user_required"
            } else {
                "packs_unavailable"
            };
            error.facts.insert(ErrorFact::Reason, reason.into());
        } else if !self.models.is_empty() {
            error
                .facts
                .insert(ErrorFact::Reason, "model_requirements".into());
        }
        Some(match self.first {
            Some((_, FirstSite::Key { prompt, key })) => place(
                error,
                prompt.file(),
                runvil_prompt::detail::key_line(&prompt, key),
            ),
            Some((_, FirstSite::Location { file, line })) => place(error, &file, line),
            None => error,
        })
    }
}

#[cfg(test)]
#[path = "context-tests.rs"]
mod tests;
