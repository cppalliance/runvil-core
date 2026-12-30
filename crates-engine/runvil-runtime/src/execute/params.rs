//! Configures one prompt execution through [`RunParams`] and [`RunLimits`].
//!
//! Reach for this module when constructing inputs for [`Run::new`](super::Run::new):
//! the run's seed, start timestamp, cancel handle, resource limits, filesystem,
//! tool catalog, Pack roster, Pack preludes, model role map, model catalog, and
//! optional deferred-binding or model-decision hooks. The Engine validates most
//! of these inputs on the run's first [`Run::step`](super::Run::step) rather
//! than when builder methods are called.
//!
//! This module carries only Engine inputs. Use [`Run`](super::Run),
//! [`Step`](super::Step), [`Effect`](super::Effect), and
//! [`EffectAnswer`](super::EffectAnswer) to drive execution and handle side
//! effects, and manage model clients, observers, tool implementations, and
//! captures outside the Engine. Installing Packs and assembling each run's
//! catalog and roster is the Harness's responsibility.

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

/// All caller-supplied inputs for one run of a prompt.
///
/// Start with [`RunParams::new`] to supply the run's seed and start timestamp,
/// then chain builder methods such as [`with_tools`](Self::with_tools),
/// [`with_packs`](Self::with_packs), [`with_preludes`](Self::with_preludes),
/// [`with_models`](Self::with_models), and [`with_catalog`](Self::with_catalog).
/// Passing `RunParams` to [`Run::new`](super::Run::new) consumes it for that
/// single run: building the run populates all five model roles from the role
/// map when `default` is present or when
/// [`with_deferred_models`](Self::with_deferred_models) or
/// [`with_model_decisions`](Self::with_model_decisions) is set (an empty map
/// without either hook leaves the role set empty), attaches each prompt's Pack
/// and prelude slices, and the first [`Run::step`](super::Run::step) checks the
/// inputs against what the prompt and its linked prompts require.
///
/// This type carries only Engine inputs. The observer, model client, tool
/// implementations, broker, and debug capture live outside the Engine: the
/// Engine returns effects from `step` and events from `step` or `deliver` as
/// values. Its `Debug` output prints the configured fields (formatting
/// `preludes` as Pack ids) while omitting `seed` and replay-resolution state,
/// ending with `..`.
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
    /// The caller's role map, which fills the run's five roles when `default`
    /// is present or deferred or decision hooks are set; set by `with_models`.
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
    /// Creates inputs for one run with the given `seed` and `started_at`.
    ///
    /// Defaults to a fresh unshared cancel handle (so the run cannot be
    /// canceled unless you call [`Self::with_cancel`]), debug reporting off,
    /// [`RunLimits::default`], an empty memory VFS mounted at `/`, empty tool
    /// and model catalogs, an empty role map, no Pack roster (skipping
    /// declared-Pack checks), no preludes, and eager model binding without
    /// decision recording.
    ///
    /// `seed` drives derived randomness inside the Engine (the untrusted-envelope
    /// nonce and each section's `math.random` source). For a live run, draw its
    /// 32 bytes from a CSPRNG so derived values stay unpredictable. `started_at`
    /// is rendered as RFC 3339 into every section's `sys.when`. Record both
    /// values and pass them back verbatim when replaying.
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

    /// Controls whether model rounds emit `Request` and `Response` debug events.
    ///
    /// When `true`, a successful round reports its attached raw exchange or two
    /// JSON nulls, and a failed round (including an empty reply) reports the
    /// request summary (or JSON null) paired with a synthesized
    /// `{"error": {"code", "message"}}` payload. When `false` (the default),
    /// rounds skip building and cloning debug bodies. Pass `true` only when
    /// attaching a debug capture.
    #[must_use]
    pub fn with_report_debug(mut self, report: bool) -> RunParams {
        self.report_debug = report;
        self
    }

    /// Installs a caller-owned [`CancelHandle`] so the run can be canceled from
    /// outside, replacing the unshared handle created by [`Self::new`].
    ///
    /// Keep your own clone of `handle` and set it from any thread to request
    /// cancellation; without calling this method, a run cannot be canceled by
    /// the caller. Internally the Engine wraps `handle` in a private child
    /// handle, so Engine-triggered interruption (for example, a corrupt
    /// model-decision outcome or stamp exhaustion) cancels only this run
    /// without flipping `handle`.
    ///
    /// The Engine polls this synchronous flag between chain steps and from the
    /// Lua instruction hook so running Lua code observes it. Once set, the next
    /// [`Run::step`](super::Run::step) tears down active chains and lists every
    /// still-outstanding effect in `withdrawn`. Cancellation finishes only
    /// after the caller answers every withdrawn effect, typically with
    /// [`EffectAnswer::Dropped`](super::EffectAnswer::Dropped).
    ///
    /// If you cancel through an awaitable token, bridge that token to set
    /// `handle` when it fires.
    #[must_use]
    pub fn with_cancel(mut self, handle: CancelHandle) -> RunParams {
        self.cancel = handle;
        self
    }

    /// Sets the [`RunLimits`] enforced across the run, replacing
    /// [`RunLimits::default`].
    ///
    /// Use this to override tool-loop iteration caps, task concurrency, idle
    /// task retention, or per-VM Lua memory.
    #[must_use]
    pub fn with_limits(mut self, limits: RunLimits) -> RunParams {
        self.limits = limits;
        self
    }

    /// Sets the [`VfsRef`] filesystem that tool-call file operations act on,
    /// replacing the default empty memory mount at `/`.
    ///
    /// Every tool file operation in the run shares this filesystem, so the
    /// caller can populate inputs before the run and inspect outputs afterward
    /// through its own clone of `vfs`.
    ///
    /// This filesystem is separate from prompt stores. Each section's `store`
    /// table uses an empty in-memory store created by the Engine per prompt
    /// (one for the root prompt and one for each prompt run via `execute`), so
    /// files placed in `vfs` never appear in `store`, and the caller cannot
    /// widen or retain Engine stores directly.
    #[must_use]
    pub fn with_vfs(mut self, vfs: VfsRef) -> RunParams {
        self.vfs = vfs;
        self
    }

    /// Sets the run's [`ToolCatalog`] containing the `ToolDescriptor` of every
    /// Pack tool the caller can serve during this run, whether or not a prompt
    /// declares that Pack.
    ///
    /// Lua invokes catalog tools by id and offers them to a model with
    /// `tools.offer`. This catalog excludes a section's adhoc tools, the
    /// Engine's two discovery tools, and model-only tools added by a Pack's
    /// render. The caller performs every issued tool call. Use
    /// [`Self::with_packs`] to report Pack availability and vendors, and
    /// [`Self::with_preludes`] to install Lua or native definitions for
    /// declared Packs.
    #[must_use]
    pub fn with_tools(mut self, tools: ToolCatalog) -> RunParams {
        self.tools = tools;
        self
    }

    /// Sets the run's Pack roster: every installed Pack that can serve (with
    /// its vendor) and every Pack that cannot serve (with a model-facing
    /// reason).
    ///
    /// If the same [`PackId`] appears more than once in `roster`, the last
    /// entry wins. Every declared Pack, every usable roster Pack (with or
    /// without tools), every other Pack with a catalog tool, and `adhoc` get a
    /// Pack object in Lua. An undeclared Pack marked unavailable gets no
    /// object, and offering it by name raises its `reason`.
    ///
    /// On the first [`Run::step`](super::Run::step), the Engine checks each
    /// Pack declared under `uses:` by the root prompt or any linked prompt
    /// against this roster by [`PackId`] (matching a `uses:` entry's vendor
    /// before building the roster is the caller's job). A missing or
    /// unavailable declared Pack fails the run with
    /// `ErrorCode::RequirementsUnmet`. A catalog tool belonging to a Pack
    /// marked unavailable also fails the first step even when no prompt
    /// declares that Pack, and reserved Pack ids (`adhoc`, `dynamic`, and
    /// `engine`) in either the roster or tool catalog are rejected.
    ///
    /// Omitting `with_packs` skips declared-Pack checks, whereas passing an
    /// empty roster rejects every declared Pack as missing. Tool-call and
    /// tool-result events record the vendor from each usable roster entry
    /// (none for unavailable or unlisted Packs, or when no roster is given).
    /// Engine discovery tools always report `runvil` regardless of the roster.
    #[must_use]
    pub fn with_packs(
        mut self,
        roster: impl IntoIterator<Item = (PackId, RosterEntry)>,
    ) -> RunParams {
        self.packs = Some(Arc::new(roster.into_iter().collect()));
        self
    }

    /// Sets the Pack [`Prelude`]s that section VMs install before running
    /// prompt Lua blocks.
    ///
    /// Each prelude supplies Lua source ([`Prelude::new`]), a native opener
    /// ([`Prelude::native`]), or both ([`Prelude::new`] combined with
    /// [`Prelude::with_native`], which runs the native opener first). Each
    /// section VM installs only the preludes of Packs its own prompt declares
    /// under `uses:`, in that prompt's declaration order, so the caller passes
    /// the preludes for all Packs declared by the root prompt and its linked
    /// prompts in any order.
    ///
    /// Preludes install after the Engine globals, control globals, and
    /// coroutine shims, and before `require` and any prompt block. A prelude
    /// therefore cannot call `require` while installing, while every block and
    /// every library loaded with `require` can call the globals the preludes
    /// define.
    ///
    /// Installation runs when each section VM for a prompt starts (for the root
    /// prompt, the first VM starts before any effect is issued). Load failures,
    /// non-string or invalid UTF-8 global keys, Lua prelude cancel-hook aborts,
    /// non-preserved native opener errors, and collisions with an earlier
    /// prelude, a reserved name, or any non-`nil` raw-bound `_G` global fail
    /// the run with `ErrorCode::LuaRuntime` (check the cancel handle after
    /// `ErrorCode::LuaRuntime` to distinguish cancellation). Native openers
    /// preserve `ErrorCode::Canceled`, `ErrorCode::LuaQuota`, and
    /// `ErrorCode::Internal`, and Rust panics report `ErrorCode::Internal`.
    #[must_use]
    pub fn with_preludes(mut self, preludes: Vec<Prelude>) -> RunParams {
        self.preludes = preludes;
        self
    }

    /// Sets the role map used to populate the five model roles (`default`,
    /// `strong`, `small`, `fast`, and `creative`) when the run is built.
    ///
    /// When `default` is present or when [`Self::with_deferred_models`] or
    /// [`Self::with_model_decisions`] is set, each role takes its own entry
    /// from `models` when present and otherwise falls back to `default`, so a
    /// single `default` entry fills all five roles; every prompt receives all
    /// five roles whether or not it declares them. A role's declared `thinking`
    /// requirement enables or disables thinking for rounds that role makes in
    /// sections of that prompt.
    ///
    /// On a fresh run, the first [`Run::step`](super::Run::step) checks each
    /// declared role's `min_context` and `thinking` requirements across the
    /// root prompt and its linked prompts against the filling model, failing
    /// with `ErrorCode::RequirementsUnmet` and naming each shortfall (with
    /// required and actual values for `min_context` and fixed `thinking`
    /// capabilities, or the validation error otherwise).
    ///
    /// Without [`Self::with_deferred_models`] or [`Self::with_model_decisions`],
    /// an empty `models` map leaves the role set empty and skips those startup
    /// checks (model rounds then fail at run time), while a nonempty map
    /// lacking `default` fails the first step with
    /// `ErrorCode::RequirementsUnmet`. For replay, combine this with
    /// [`Self::with_deferred_models`] to allow a partial or empty map while
    /// keeping role requirements attached for live dispatch. Use
    /// [`Self::with_catalog`] separately to control what `models.available`
    /// exposes to Lua.
    #[must_use]
    pub fn with_models(mut self, models: BTreeMap<ModelRole, ModelDescriptor>) -> RunParams {
        self.models = models;
        self
    }

    /// Treats the supplied role map as a partial local view and defers role
    /// binding checks until live dispatch.
    ///
    /// Call this for replay even when the history stores only recorded answers.
    /// Startup skips `min_context`, `thinking`, and missing-`default` refusals
    /// while keeping each role's prompt requirements attached (including the
    /// largest `min_context` across the root and linked prompts). The caller
    /// must bind and validate every live request before sending it.
    #[must_use]
    pub fn with_deferred_models(mut self) -> RunParams {
        self.resolution.deferred = true;
        self
    }

    /// Attaches a [`ModelDecisions`] stream to record or replay each task's
    /// model-dependent checks and Lua observations (`models.available`,
    /// `models.current`, handle reads, and `sys.model`) before dispatch.
    ///
    /// During playback, recorded observations replay up to each task's cutoff
    /// while new reads inspect the current catalog; role requirements are
    /// checked when the caller binds new work. If a recorded outcome fails to
    /// decode, the Engine returns `ErrorCode::RecorderFailed`, notifies
    /// [`ModelDecisions::invalid_outcome`], and permanently cancels the run's
    /// private child cancel handle (leaving caller-held handles unchanged).
    /// Retrying after a corrupt outcome is unsafe because `invalid_outcome` has
    /// fired and the stream may have advanced. The caller must rebind resumed
    /// requests before sending them to a deployment.
    #[must_use]
    pub fn with_model_decisions(mut self, decisions: Arc<dyn ModelDecisions>) -> RunParams {
        self.resolution.decisions = Some(decisions);
        self
    }

    /// Sets the [`ModelCatalog`] exposed to Lua via `models.available` during
    /// the run, defaulting to [`ModelCatalog::empty`].
    ///
    /// Choose [`Self::with_models`] to bind the five model roles used for
    /// inference rounds; this method controls only the catalog list Lua can
    /// inspect.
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

/// Resource limits enforced across one run.
///
/// The defaults from [`RunLimits::default`] are safe for ordinary runs. Because
/// this struct is `#[non_exhaustive]`, start from [`RunLimits::default`] and
/// update individual fields (for example,
/// `let mut limits = RunLimits::default(); limits.max_concurrency = n;`), then
/// pass the result to `RunParams::with_limits` or `RunSetup::limits`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct RunLimits {
    /// Default maximum number of tool iterations per `models.loop` call.
    ///
    /// One tool iteration equals one model round inside `models.loop`;
    /// `models.infer` rounds do not count. A prompt's frontmatter
    /// `max_tool_iterations` overrides this default for that prompt, and
    /// [`Self::tool_iterations_ceiling`] caps both values. Defaults to 24.
    pub max_tool_iterations: NonZeroU32,
    /// Hard upper bound on tool iterations for any `models.loop` call in the
    /// run.
    ///
    /// Clamps both [`Self::max_tool_iterations`] and any prompt's frontmatter
    /// `max_tool_iterations`. Defaults to `MAX_TOOL_ITERATIONS` (1000), the
    /// highest value a prompt may declare.
    pub tool_iterations_ceiling: NonZeroU32,
    /// Maximum number of tasks the scheduler admits concurrently across the
    /// whole run.
    ///
    /// This value is the root chain's limit. A chain calling
    /// `tasks.concurrency` sets its own limit clamped to its enclosing chain's
    /// limit, so nested fanouts share their parent's remaining allowance.
    /// Defaults to 8.
    pub max_concurrency: NonZeroUsize,
    /// Maximum number of idle tasks kept open after a task replies.
    ///
    /// When a reply leaves more than this many tasks idle, the scheduler closes
    /// one other idle task (not the task that just replied), preferring the
    /// longest-idle task that owns no live task, or else the longest-idle task
    /// overall. Closing abandons any tasks it still owns and reports
    /// `Event::TaskSucceeded` with its latest reply as its result. Defaults
    /// to 8.
    pub max_idle_tasks: NonZeroUsize,
    /// Per-VM memory ceiling in bytes for each Lua virtual machine created
    /// during the run.
    ///
    /// Applied independently to every section VM rather than summed across the
    /// run. Defaults to 64 MiB.
    pub lua_memory_bytes: NonZeroUsize,
}

impl Default for RunLimits {
    /// Returns the default limits: 24 tool iterations under a ceiling of 1000,
    /// 8 concurrent tasks, 8 idle tasks, and 64 MiB of memory per Lua VM.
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
