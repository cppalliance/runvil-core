//! Per-run params and resource limits: [`RunParams`] and [`RunLimits`].

use std::collections::BTreeMap;
use std::fmt;
use std::num::{NonZero, NonZeroU32, NonZeroUsize};
use std::sync::Arc;

use runvil_engine_types::cancel::CancelHandle;
use runvil_engine_types::packs::Prelude;
use runvil_engine_types::seed::RunSeed;
use runvil_engine_types::tools::ToolCatalog;
use runvil_lua::RosterEntry;
use runvil_prompt::MAX_TOOL_ITERATIONS;
use runvil_types::{ModelCatalog, ModelDecisions, ModelDescriptor, ModelRole, PackId, Timestamp};
use runvil_vfs::VfsRef;

/// The inputs for one run of a prompt.
///
/// The caller builds the params with `new` and the `with_*` builder
/// methods, among them the run's tool catalog
/// ([`with_tools`](RunParams::with_tools)), Pack roster
/// ([`with_packs`](RunParams::with_packs)), Pack preludes
/// ([`with_preludes`](RunParams::with_preludes)), and role map
/// ([`with_models`](RunParams::with_models)). Building the run fills the
/// five model roles from the role map, and the run's first step checks
/// the params against what the prompt requires. The Engine owns the
/// params for the run. Each `RunParams` belongs to exactly one run.
///
/// The params hold only the Engine's input. The observer, client, tool
/// implementations, broker, and capture belong to the caller. The Engine
/// reports events and issues effects as values: each effect comes back from
/// `step`, and each event comes back from `step` or from `deliver`.
///
/// The caller supplies the run's clock and randomness through `new`.
pub struct RunParams {
    /// The run's seed, as the caller supplied it: the source of the
    /// untrusted-envelope nonce and every other in-run random choice.
    pub(super) seed: RunSeed,
    /// When the run began, as the caller stamped it: rendered as `sys.when`
    /// in every section.
    pub(super) started_at: Timestamp,
    /// Whether the run reports debug events for model rounds; set by `with_report_debug`.
    pub(super) report_debug: bool,
    /// The run's cancel flag, minted by `new` and replaced by `with_cancel`.
    pub(super) cancel: CancelHandle,
    /// The run's resource limits; set by `with_limits`.
    pub(super) limits: RunLimits,
    /// The filesystem the run's tool calls work in; set by `with_vfs`.
    pub(super) vfs: VfsRef,
    /// The caller's role map, which fills the run's five roles; set by
    /// `with_models`.
    pub(super) models: BTreeMap<ModelRole, ModelDescriptor>,
    pub(super) resolution: ModelResolution,
    /// The caller's model catalog exposed to `models.available`; set by
    /// `with_catalog`.
    pub(super) catalog: ModelCatalog,
    /// The run's tool catalog; set by `with_tools`.
    pub(super) tools: ToolCatalog,
    /// Each roster Pack by name, with its vendor when it can serve and the
    /// reason when it's unavailable; set by `with_packs`, and `None` without a
    /// roster.
    pub(super) packs: Option<Arc<BTreeMap<PackId, RosterEntry>>>,
    /// The run's Pack preludes; set by `with_preludes`.
    pub(super) preludes: Vec<Prelude>,
}

/// A caller can defer live binding even with a history that stores only
/// effect answers. Fresh recordings still check the complete role map.
#[derive(Default)]
pub(super) struct ModelResolution {
    pub(super) deferred: bool,
    pub(super) decisions: Option<Arc<dyn ModelDecisions>>,
}

impl RunParams {
    /// Params for one run with the given `seed` and `started_at`.
    ///
    /// The new params have a fresh cancel flag, debug reporting off,
    /// default [`RunLimits`], and the default filesystem, which is one
    /// empty memory mount at `/`.
    ///
    /// `seed` is the source of the untrusted-envelope nonce. For a live
    /// run, the caller must draw its 32 bytes from a CSPRNG,
    /// because a predictable seed makes a guessable nonce. `started_at` is
    /// the instant every section reads as `sys.when`. The caller records
    /// both values, and a replay passes them back verbatim.
    #[must_use]
    pub fn new(seed: RunSeed, started_at: Timestamp) -> RunParams {
        RunParams {
            seed,
            started_at,
            report_debug: false,
            cancel: CancelHandle::new(),
            limits: RunLimits::default(),
            vfs: VfsRef::default(),
            models: BTreeMap::new(),
            resolution: ModelResolution::default(),
            catalog: ModelCatalog::empty(),
            tools: ToolCatalog::default(),
            packs: None,
            preludes: Vec::new(),
        }
    }

    /// Reports `Request` and `Response` debug events for model answers.
    /// A successful reply supplies the attached exchange or two JSON nulls.
    /// A failed round reports a request summary (or null) and a synthesized
    /// error response, including for an empty reply.
    ///
    /// The default, `false`, turns both events off, so the rounds never
    /// clone a body for them. A caller that wants the pair in the event
    /// stream, such as for a debug capture, passes `true`.
    #[must_use]
    pub fn with_report_debug(mut self, report: bool) -> RunParams {
        self.report_debug = report;
        self
    }

    /// Sets the run's cancel flag, replacing the one that `new` created.
    ///
    /// The caller keeps its own clone of `handle` and cancels the run by
    /// setting it, from any thread. The flag `new` created is the run's
    /// alone, so a run built without this call cannot be canceled.
    ///
    /// The flag is a synchronous [`CancelHandle`] that the Engine polls
    /// between chain steps and from the Lua instruction hook, so running
    /// Lua code sees it too. The next [`step`](super::Run::step) tears down
    /// every chain and lists every effect still outstanding in its
    /// `withdrawn`. The run then reports itself as canceled once every
    /// outstanding effect is answered. Cancellation is a request that later
    /// steps complete: the caller answers each effect it abandons with
    /// [`EffectAnswer::Dropped`](super::EffectAnswer::Dropped).
    ///
    /// A caller that cancels through an awaitable token must bridge the
    /// token to this flag by setting the flag when the token fires.
    #[must_use]
    pub fn with_cancel(mut self, handle: CancelHandle) -> RunParams {
        self.cancel = handle;
        self
    }

    /// Sets the resource limits honored across the run.
    #[must_use]
    pub fn with_limits(mut self, limits: RunLimits) -> RunParams {
        self.limits = limits;
        self
    }

    /// Sets the run's VFS handle: the filesystem the run's tool calls work
    /// in.
    ///
    /// Every file operation a tool call asks for works on this
    /// filesystem, so the run's tools share one set of files, which the
    /// caller can fill before the run and read after it through its own
    /// clone of `vfs`. The default is one empty memory mount at `/`.
    ///
    /// No store of the run is part of it. Every section's `store` table
    /// operates on a store the Engine makes empty and keeps to the run:
    /// one for the run's own prompt, and one more for each prompt an
    /// `execute` runs. So nothing the caller puts in `vfs` reaches
    /// `store`, and what a prompt hands back is the text it returns.
    #[must_use]
    pub fn with_vfs(mut self, vfs: VfsRef) -> RunParams {
        self.vfs = vfs;
        self
    }

    /// Sets the run's tool catalog: the `ToolDescriptor` values of every tool of
    /// every Pack the caller can serve this run, declared by the prompt or
    /// not. Lua calls a catalog tool by id, and a section offers one to its
    /// model with `tools.offer`. A run uses more than the catalog holds: a
    /// section's adhoc tools, the two discovery tools, and the model-only
    /// tools a Pack's render adds. The caller performs every call.
    #[must_use]
    pub fn with_tools(mut self, tools: ToolCatalog) -> RunParams {
        self.tools = tools;
        self
    }

    /// Sets the run's roster: every installed Pack that can serve the run,
    /// declared by the prompt or not, with its vendor, and every one that
    /// can't, with the reason. A Pack listed twice keeps its last entry.
    ///
    /// Each usable Pack gets an object in the run's Lua, with or without
    /// tools. An unavailable one gets none, and offering it raises its
    /// reason. The first step refuses a run whose tool catalog includes
    /// a tool from a Pack marked unavailable, even if no prompt declares
    /// that Pack. An undeclared Pack with catalog tools still gets an
    /// object when it has no roster entry. Without a roster, the run's
    /// Lua sees the declared Packs and the Packs with a tool in the catalog.
    ///
    /// The run's first step checks each Pack that the prompt, or a prompt
    /// it links, declares against the roster by [`PackId`] (matching a
    /// `uses:` entry's vendor is the caller's job before assembling the
    /// roster): one the roster lacks is missing, and one it lists as
    /// unavailable fails the run with its reason. Reserved Pack ids (`adhoc`,
    /// `dynamic`, and `engine`) in the roster or tool catalog also count as
    /// gaps. Omitting `with_packs` skips declared-Pack checks, whereas
    /// passing an empty roster rejects every declared Pack as missing.
    ///
    /// The caller reports each usable Pack's vendor, as it picked the
    /// Pack. Every tool-call and tool-result event for a catalog tool of
    /// that Pack records the vendor, and a run given no roster records
    /// none.
    #[must_use]
    pub fn with_packs(
        mut self,
        roster: impl IntoIterator<Item = (PackId, RosterEntry)>,
    ) -> RunParams {
        self.packs = Some(Arc::new(roster.into_iter().collect()));
        self
    }

    /// Sets the run's Pack preludes, which the section VMs of the run
    /// install.
    ///
    /// A prelude contributes Lua source, a native opener
    /// ([`Prelude::native`](crate::Prelude::native)), or both
    /// ([`Prelude::with_native`](crate::Prelude::with_native)). When both are
    /// present, the native opener runs first. A section VM
    /// installs the preludes of the Packs its own prompt declares, in the
    /// order that prompt declares them, and no other: the run's prompt and
    /// each prompt it links has its own `uses:` list. So the caller passes
    /// the prelude of each Pack that any of those prompts declares, in any
    /// order. A section VM installs each of its preludes after the other
    /// Engine globals and before `require` and any block, so a prelude
    /// cannot call `require` while it installs, while every block, and
    /// every library a block loads with `require`, can call what the
    /// preludes define.
    ///
    /// A prelude fails the run with an `ErrorCode::LuaRuntime` error if it
    /// fails to load, or if it defines a global that another prelude of
    /// the same prompt, an Engine global, or a reserved name already
    /// holds. The failure happens when the first section VM that installs
    /// the prelude is set up. For a Pack that the run's prompt declares,
    /// that is before the run issues any effect.
    #[must_use]
    pub fn with_preludes(mut self, preludes: Vec<Prelude>) -> RunParams {
        self.preludes = preludes;
        self
    }

    /// Sets the caller's role map, which fills the run's five model roles
    /// (`default`, `strong`, `small`, `fast` and `creative`) when the run
    /// is built.
    ///
    /// A role's model is its own entry in `models`, else the `default`
    /// entry, so one entry for `default` fills all five roles. Every prompt
    /// gets all five roles, whether or not it declares them. A role's
    /// declared `thinking` requirement turns thinking on or off for the
    /// rounds that role makes in the sections of the prompt that declares
    /// it.
    ///
    /// A fresh run's first step checks the `min_context` and `thinking`
    /// requirements of each role that the prompt, or a prompt it links,
    /// declares against the info of the model that fills the role, and
    /// fails the run naming each one that falls short, with the required
    /// and actual values.
    ///
    /// On a fresh run an empty `models` skips these checks and model rounds
    /// fail at run time. A nonempty map must include `default`. During
    /// playback, [`Self::with_deferred_models`] allows a partial or empty
    /// map; an unresolved role keeps its requirements for live dispatch.
    #[must_use]
    pub fn with_models(mut self, models: BTreeMap<ModelRole, ModelDescriptor>) -> RunParams {
        self.models = models;
        self
    }

    /// Treat the supplied roles as a partial local view. The caller must
    /// bind and validate each live request before sending it. Use this for
    /// replay even if the history supplies only recorded answers.
    #[must_use]
    pub fn with_deferred_models(mut self) -> RunParams {
        self.resolution.deferred = true;
        self
    }

    /// Records or replays each task's model-dependent checks and Lua model
    /// observations (`models.available`, handle reads, and `sys.model`) before
    /// dispatch. During playback, recorded observations replay up to each
    /// task's cutoff, while new reads inspect the current catalog; role
    /// requirements are checked when the caller binds new work. An undecodable
    /// outcome notifies [`ModelDecisions::invalid_outcome`] and interrupts
    /// only the affected run through its private child cancel handle. The
    /// caller must rebind resumed requests before sending them to a deployment.
    #[must_use]
    pub fn with_model_decisions(mut self, decisions: Arc<dyn ModelDecisions>) -> RunParams {
        self.resolution.decisions = Some(decisions);
        self
    }

    /// Sets the catalog of models `models.available` exposes to Lua during
    /// the run.
    #[must_use]
    pub fn with_catalog(mut self, catalog: ModelCatalog) -> RunParams {
        self.catalog = catalog;
        self
    }
}

impl fmt::Debug for RunParams {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut state = f.debug_struct("RunParams");
        state
            .field("started_at", &self.started_at)
            .field("report_debug", &self.report_debug)
            .field("cancel", &self.cancel)
            .field("limits", &self.limits)
            .field("vfs", &self.vfs)
            .field("models", &self.models)
            .field("catalog", &self.catalog)
            .field("tools", &self.tools)
            .field("packs", &self.packs)
            .field(
                "preludes",
                &self.preludes.iter().map(Prelude::pack).collect::<Vec<_>>(),
            )
            .finish_non_exhaustive()
    }
}

/// Resource limits for one run.
///
/// The defaults are built-in constants and are safe to use as they are. A
/// caller changes one by setting its field:
/// `let mut limits = RunLimits::default(); limits.max_concurrency = n;`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct RunLimits {
    /// The default maximum number of tool iterations per `models.loop` call.
    ///
    /// A tool iteration is one model round of such a call; `models.infer`
    /// rounds do not count. A prompt's frontmatter `max_tool_iterations`
    /// field overrides this default for that prompt, and
    /// [`tool_iterations_ceiling`](Self::tool_iterations_ceiling) caps
    /// both.
    pub max_tool_iterations: NonZeroU32,
    /// The most tool iterations any `models.loop`
    /// call may run, whatever the prompt's
    /// `max_tool_iterations` declares; it caps
    /// `max_tool_iterations` too. The default is
    /// 1000, the most a prompt may declare.
    pub tool_iterations_ceiling: NonZeroU32,
    /// The run's concurrency ceiling: the most tasks the scheduler admits
    /// at once across the whole run.
    ///
    /// A chain's `tasks.concurrency` call sets its own limit, clamped to its
    /// enclosing chain's limit, and this ceiling is the root's. Each spawned
    /// task counts against its owner's limit and every ancestor's, so limits
    /// nest: a fanout started inside one arm of another fanout runs within
    /// that arm's remaining share.
    pub max_concurrency: NonZeroUsize,
    /// The most tasks the run holds idle after a
    /// reply. One more reply closes another, its
    /// latest reply its result: the one idle longest
    /// that owns no live task, or else the one idle
    /// longest. Defaults to 8.
    pub max_idle_tasks: NonZeroUsize,
    /// The memory ceiling for each Lua virtual machine, in bytes.
    pub lua_memory_bytes: NonZeroUsize,
}

impl Default for RunLimits {
    /// Returns limits with the default values: 24 tool iterations under a
    /// ceiling of 1000, 8 concurrent tasks, 8 idle tasks, and 64 MiB of Lua
    /// memory.
    fn default() -> RunLimits {
        RunLimits {
            max_tool_iterations: const { NonZero::new(24).unwrap() },
            tool_iterations_ceiling: const { NonZero::new(MAX_TOOL_ITERATIONS).unwrap() },
            max_concurrency: const { NonZero::new(8).unwrap() },
            max_idle_tasks: const { NonZero::new(8).unwrap() },
            lua_memory_bytes: const { NonZero::new(64 * 1024 * 1024).unwrap() },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_limits_pins_all_five_defaults() {
        let defaults = RunLimits::default();
        assert_eq!(defaults.max_tool_iterations.get(), 24);
        assert_eq!(defaults.tool_iterations_ceiling.get(), 1000);
        assert_eq!(
            defaults.tool_iterations_ceiling.get(),
            MAX_TOOL_ITERATIONS,
            "the default ceiling is the most a prompt may declare"
        );
        assert_eq!(defaults.max_concurrency.get(), 8);
        assert_eq!(defaults.max_idle_tasks.get(), 8);
        assert_eq!(defaults.lua_memory_bytes.get(), 64 * 1024 * 1024);
    }

    #[test]
    fn limits_compare_and_hash_by_value() {
        let tighter = RunLimits {
            max_tool_iterations: const { NonZero::new(8).unwrap() },
            ..RunLimits::default()
        };
        assert_ne!(RunLimits::default(), tighter);
        let distinct: std::collections::HashSet<RunLimits> =
            [RunLimits::default(), RunLimits::default(), tighter]
                .into_iter()
                .collect();
        assert_eq!(distinct.len(), 2, "equal limits hash alike");
    }
}
