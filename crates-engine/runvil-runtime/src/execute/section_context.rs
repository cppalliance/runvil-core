//! The per-section frame: one section entry's owned state within a run,
//! including its Lua VM setup from Engine injection through the `require`
//! install.
//!
//! [`SectionContext`] is born at a section entry and dies at its teardown.
//! It owns the section VM plus the state the block walk reads and writes -
//! the section's entry ID and name, a spawned chain's `item`, the tool-call
//! counts, the stack of open [`AdhocCall`]s, and the completion flag its
//! `Drop` reads - and it holds the frame's effective reporting handles
//! (the task-scoped event emitter and the turn counter) seeded out of the
//! run context; a task chain's context is the spawn's fork, so the handles
//! reach the frame and the task's nested chains through the one value.
//! Each section entry is one construct-run-teardown cycle: the constructor
//! builds the frame, the
//! scheduler's chain steps run the blocks, and the frame's [`Drop`] impl is
//! the single teardown boundary.
//!
//! The run-scoped inputs (bindings, models, limits, the shared tools)
//! arrive through the [`ChainState`].

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::num::NonZeroU32;
use std::sync::{Arc, Mutex};

use runvil_engine_types::emitter::Emitter;
use runvil_engine_types::event_lifecycle;
use runvil_engine_types::ids::TaskId;
use runvil_engine_types::packs::Prelude;
use runvil_lua::{
    Library, LibraryKey, ProseState, ScriptReport, SectionRead, SectionVm, ToolCallCounts,
    Uninjected, install_preludes,
};
use runvil_prompt::BodyText;
use runvil_types::{Error, ModelBinding, ToolId};

use super::context::{ChainState, ReportingHandles};
use crate::section_path::{self, SectionPos};
use crate::{Result, error, subst};

/// The seeds a spawned task chain carries across every section entry of
/// that chain: `tasks.spawn`'s `opts.item` (installed as the read-only
/// `item` global and the `{{ item }}` substitution source) and `opts.index`
/// (reported as `sys.index`). Empty on every other chain.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct TaskSeed {
    /// The task chain's `item` global, when the spawn gave one.
    pub(super) item: Option<Arc<serde_json::Value>>,
    /// The task chain's `sys.index`, when the spawn gave one.
    pub(super) index: Option<u64>,
}

/// The values one section entry's Lua reads as `sys`.
///
/// The VM adds `model` on the first tool call. Before then the field is
/// absent, so reading it raises. An unresolved role later reads as nil.
struct SectionSys<'a> {
    /// The run's `started_at` as RFC 3339, the same in every section.
    when: &'a str,
    /// The section entry's hierarchical id: the entering chain's id
    /// extended by its local entry counter, rendered as a dot-separated
    /// path.
    id: &'a str,
    /// The nearest enclosing task: the main walk is task `0`, and a `call`
    /// child reports its caller's task. A chain passes it to `tasks.*` to
    /// speak about itself.
    taskid: String,
    /// The section's name, which is empty for the preamble. Fixed at
    /// construction, and the name the frame's `Drop` reports the teardown
    /// boundary and the completion observation under.
    section_name: &'a str,
    /// The prompt's top-level section count, the preamble included.
    section_count: usize,
    /// A spawned task chain's `opts.index`, across every section entry of
    /// that chain.
    index: Option<u64>,
}

impl SectionSys<'_> {
    /// The JSON object the section VM seals as `sys`.
    fn into_json(self) -> serde_json::Value {
        let mut sys = serde_json::json!({
            "when": self.when,
            "id": self.id,
            "section_name": self.section_name,
            "section_count": self.section_count,
        });
        // json! serializes expressions by reference, copying the rendered path.
        sys["taskid"] = serde_json::Value::String(self.taskid);
        if let Some(index) = self.index {
            sys["index"] = serde_json::Value::from(index);
        }
        sys
    }
}

/// One adhoc tool call whose handler is running in the frame's block
/// coroutine: opened when the `tool_call` is answered with the handler,
/// closed by the shim's `adhoc_tool_done`, which reports under it.
pub(super) struct AdhocCall {
    /// The adhoc tool's id, which its result reports under.
    pub(super) tool: ToolId,
    /// The adhoc tool's wire name.
    pub(super) alias: String,
    /// The model-issued call id, `None` for a script call.
    pub(super) call_id: Option<String>,
    /// The coordinates recorded at dispatch, so the result reports the
    /// model turn the call was made in even when the handler runs model
    /// rounds of its own.
    pub(super) report: ScriptReport,
    /// Whether the handler's own `tools.call` received a listing while
    /// this call was the frame's innermost open one, so its result is
    /// wrapped and reported untrusted.
    pub(super) listing: bool,
}

/// Default cap on consecutive invalid-argument rounds per tool inside one
/// `models.loop` call: up to 3 consecutive rounds return the error to the
/// model, and the 4th aborts the loop.
const DEFAULT_INVALID_ARG_RETRIES: usize = 3;

/// Per-tool argument-validation status accumulated within one model turn.
#[derive(Default)]
struct TurnToolStatus {
    had_valid: bool,
    had_invalid: bool,
}

/// Tracks consecutive invalid-argument turns per tool for the active
/// `models.loop` call on a [`SectionContext`].
///
/// Resets whenever a new `models.loop` generation begins. Within one turn,
/// multiple invalid calls to the same tool count once; at the turn boundary,
/// any invalid-argument failure increments that tool's counter by 1, a turn
/// calling that tool with only valid arguments resets its counter to 0, and
/// turns where that tool is not called leave its counter unchanged.
struct InvalidArgTracker {
    max_retries: usize,
    generation: Option<u64>,
    current_turn: Option<u32>,
    prior: BTreeMap<ToolId, usize>,
    turn_seen: BTreeMap<ToolId, TurnToolStatus>,
}

impl Default for InvalidArgTracker {
    fn default() -> Self {
        Self {
            max_retries: DEFAULT_INVALID_ARG_RETRIES,
            generation: None,
            current_turn: None,
            prior: BTreeMap::new(),
            turn_seen: BTreeMap::new(),
        }
    }
}

impl InvalidArgTracker {
    fn align(&mut self, generation: u64, turn: u32) {
        if self.generation != Some(generation) {
            self.generation = Some(generation);
            self.current_turn = Some(turn);
            self.prior.clear();
            self.turn_seen.clear();
            return;
        }
        if self.current_turn != Some(turn) {
            self.flush_turn();
            self.current_turn = Some(turn);
        }
    }

    fn flush_turn(&mut self) {
        for (tool, status) in std::mem::take(&mut self.turn_seen) {
            if status.had_invalid {
                *self.prior.entry(tool).or_insert(0) += 1;
            } else if status.had_valid {
                self.prior.remove(&tool);
            }
        }
    }

    fn record_valid(&mut self, generation: u64, turn: u32, tool: &ToolId) {
        self.align(generation, turn);
        self.turn_seen.entry(tool.clone()).or_default().had_valid = true;
    }

    fn turn_has_invalid(&self, generation: u64, turn: u32) -> bool {
        self.generation == Some(generation)
            && self.current_turn == Some(turn)
            && self.turn_seen.values().any(|status| status.had_invalid)
    }

    fn record_invalid(
        &mut self,
        generation: u64,
        turn: u32,
        tool: &ToolId,
        alias: &str,
        latest: &str,
    ) -> Result<()> {
        self.align(generation, turn);
        self.turn_seen.entry(tool.clone()).or_default().had_invalid = true;
        let consecutive = self.prior.get(tool).copied().unwrap_or(0) + 1;
        if consecutive > self.max_retries {
            return Err(error::make_tool_invalid_arguments_exhausted_error(
                alias,
                self.max_retries,
                latest,
            ));
        }
        Ok(())
    }
}

/// One section entry's owned frame within a run.
///
/// The frame is born at a section entry and dies at its teardown. One
/// section entry is one frame, regardless of arrival mode (fall-through,
/// jump, call); a jump ends the current frame and the driver builds a
/// fresh one for the target - only `var` crosses, as call data.
/// Not `Clone`: the frame owns the VM and its one teardown.
pub(super) struct SectionContext {
    /// The frame's VM; [`live_vm`] states when the slot holds it.
    vm: Option<SectionVm>,
    /// Whether [`SectionContext::mark_completed`] armed the frame's
    /// `SECTION_FINISHED`.
    completed: bool,
    /// The scheduler borrows the entry ID, and teardown reports the section name.
    section_id: String,
    section_name: Arc<str>,
    /// A spawned task chain's `item` seed (a fanout arm's collection member)
    /// for `{{ item }}` substitution across the chain's sections; `None` on
    /// every other chain. Shared across every section entry and lazy `prose`
    /// closure on this chain without re-cloning.
    item: Option<Arc<serde_json::Value>>,
    /// The per-section tool-call counts, set once a tool call, a script's
    /// or a model's, has fully installed the section's first-call state,
    /// and bumped on the driver thread.
    counts: Option<ToolCallCounts>,
    /// Whether the section's frozen tool ids have already been seeded into
    /// `counts`, so later tool calls in this section skip re-reading
    /// the rendered sets.
    frozen_seeded: bool,
    /// The adhoc tool calls whose handlers are running, innermost last: a
    /// handler that calls another adhoc tool opens a nested entry, and
    /// each `adhoc_tool_done` closes the innermost.
    adhoc_calls: Vec<AdhocCall>,
    /// Per-tool consecutive invalid-argument retry tracker for the active
    /// `models.loop` call in this section.
    invalid_arg_retries: InvalidArgTracker,
    /// The frame's reporting handles: the chain's own, so every report
    /// the frame makes - the teardown boundary, the completion - is
    /// stamped with the chain's task.
    reporting: ReportingHandles,
}

impl SectionContext {
    /// Constructs the frame for one section entry and runs its setup:
    /// the section's `sys`, the section-started observation, VM
    /// construction and limits, and the VM setup, with the `prompt` reads of
    /// the section's own code resolved from the section.
    ///
    /// `pos` is the section's place in the caller's walk. Each `prompt`
    /// read resolves its path against the shared prompt: a relative path
    /// from `pos`, which names a sibling or a direct child, and a path
    /// from the top from the top-level sections. `require` takes only a
    /// path from the top, so it needs no position. `section_id`
    /// is the section's `sys.id`: the entering chain's hierarchical id extended
    /// by its local entry counter, allocated by the scheduler; `task_id`
    /// is the entering chain's `sys.taskid`. `var` is the walk's current
    /// `var` table, seeded into the section's VM. `seed` holds a spawned
    /// task chain's `item` and `sys.index` across every section entry of
    /// that chain and is empty on every other chain.
    ///
    /// # Errors
    /// Returns an `Internal` failure when `pos` is past its slice, and
    /// otherwise the failure of whichever step failed.
    pub(crate) fn new(
        ctx: &ChainState,
        selection: &Arc<Mutex<Option<ModelBinding>>>,
        pos: &SectionPos,
        section_id: String,
        task_id: &TaskId,
        var: &serde_json::Value,
        seed: &TaskSeed,
    ) -> Result<Self> {
        let section = pos.section(ctx.prompt()).ok_or_else(|| {
            error::make_internal_error("an entered section is absent from its slice")
        })?;
        ctx.emitter()
            .report(section.name(), event_lifecycle::SECTION_STARTED);
        let vm = SectionVm::new_for_section(
            ctx.nonce(),
            ctx.tool_set(),
            ctx.model_set(),
            ctx.emitter(),
            section.name(),
        )?
        .with_catalog(ctx.model_catalog());
        vm.set_model_checks(ctx.model_checks());
        vm.set_cancel(ctx.cancel().clone());
        vm.seed_random(ctx.lua_random().entry_seed(&section_id))?;
        vm.apply_lua_limits(ctx.limits().lua_memory_bytes.get())?;
        let sys = SectionSys {
            when: ctx.when(),
            id: &section_id,
            taskid: task_id.to_string(),
            section_name: section.name(),
            section_count: ctx.section_count(),
            index: seed.index,
        };
        let item = seed.item.as_ref().map(Arc::clone);
        let prompt_for_resolve = Arc::clone(ctx.prompt());
        let resolve =
            move |path: String| section_path::resolve_library_key(&prompt_for_resolve, &path);
        let prompt_for_load = Arc::clone(ctx.prompt());
        let load = move |key: &LibraryKey| section_path::load_library(&prompt_for_load, key);
        let render = prose_renderer(ctx, item.as_ref());
        let prompt_for_read = Arc::clone(ctx.prompt());
        let pos_for_read = pos.clone();
        let read = move |path: String, from: Option<LibraryKey>| {
            section_path::read_section(&path, &prompt_for_read, &pos_for_read, from.as_ref())
        };
        let sys_json = sys.into_json();
        let section_name = Arc::from(section.name());
        let vm = setup_section_vm(
            vm,
            ctx.args(),
            sys_json,
            Some(var),
            item.as_deref(),
            selection,
            ctx.emitter(),
            &section_name,
            ctx.prompt().file(),
            ctx.max_tool_iterations(),
            ctx.preludes(),
            #[cfg(test)]
            ctx.raw_shims(),
            read,
            resolve,
            load,
            render,
        )?;
        Ok(Self {
            vm: Some(vm),
            completed: false,
            section_id,
            section_name,
            item,
            counts: None,
            frozen_seeded: false,
            adhoc_calls: Vec::new(),
            invalid_arg_retries: InvalidArgTracker::default(),
            reporting: ctx.reporting().clone(),
        })
    }

    /// Reads the section's final `var` out of the VM, so the walk rolls it
    /// forward. Must run while the frame is live, before its drop: the read
    /// goes through the live VM.
    ///
    /// # Errors
    /// Returns a `LuaRuntime` failure when the section reassigned the `var`
    /// global, which the walk relies on to fail the run, or when `var`
    /// cannot convert back to JSON (the write guard keeps that second case
    /// from happening in practice).
    pub(super) fn read_var(&self) -> Result<serde_json::Value> {
        self.vm().var()
    }

    /// Arms the completion flag: the block walk completed (a jump or
    /// return included) and the final `var` is read back, so the frame's
    /// drop fires `SECTION_FINISHED` after the teardown pair. No error
    /// path arms it, so an error never fires `SECTION_FINISHED`.
    pub(super) fn mark_completed(&mut self) {
        self.completed = true;
    }

    /// Borrows the frame's VM for the scheduler's coroutine driving (block
    /// start, yield validation, answer resume) and model resolution.
    ///
    /// Infallible; [`live_vm`] states why.
    pub(super) fn vm(&self) -> &SectionVm {
        live_vm(self.vm.as_ref())
    }

    /// Shared with the chain so it can still report this name between frames.
    pub(super) fn section_name(&self) -> &Arc<str> {
        &self.section_name
    }

    /// The section entry's id: the value its Lua reads as `sys.id`, which
    /// the walk assigned when it entered the section.
    pub(super) fn entry_id(&self) -> &str {
        &self.section_id
    }

    /// Installs the scheduler's pending Markdown buffer, empty when no
    /// Markdown accumulated, as the VM's lazy `prose` template before one
    /// Lua coroutine starts, rendered through this frame's
    /// [`prose_renderer`] with the buffer's starting prompt line;
    /// [`SectionVm::install_lazy_prose`] states when it renders. Moves the
    /// `Arc`-backed [`BodyText`] into the closure without copying the prose.
    ///
    /// # Errors
    /// Returns a `LuaRuntime` failure if the guard cannot be installed.
    pub(super) fn install_lazy_prose(
        &self,
        ctx: &ChainState,
        pending: Option<(BodyText, NonZeroU32)>,
    ) -> Result<()> {
        let render = prose_renderer(ctx, self.item.as_ref());
        self.vm().install_lazy_prose(move |state: ProseState<'_>| {
            let (template, line) = pending
                .as_ref()
                .map_or(("", None), |(text, line)| (text.as_str(), Some(*line)));
            render(template, line, state)
        })
    }

    /// The frame's effective reporting handles for the `chat` rounds the
    /// scheduler applies on this chain (the `models.loop` shim's among
    /// them), seeded out of the run context (a spawned task's fork) at
    /// construction.
    pub(super) fn reporting_handles(&self) -> &ReportingHandles {
        &self.reporting
    }

    /// Returns the installed tool-call counts directly once the section's
    /// frozen tool ids have already been seeded, avoiding redundant VM reads.
    pub(super) fn frozen_counts(&self) -> Option<&ToolCallCounts> {
        self.frozen_seeded.then_some(self.counts.as_ref()).flatten()
    }

    /// The frame's tool-call counts for a tool call, a script's or a
    /// model's: the section's first call runs the first-call install (the
    /// counts and the Lua `tools.stats` table, and the `sys.model`
    /// enrichment), a later call runs it again when it failed,
    /// and every call then seeds any of `ids` not seeded yet. `ids` is
    /// what Lua can see in the section's two sets, from its live offers
    /// before it freezes them and from its frozen sets after, with the
    /// discovery tools' ids once they are rendered.
    ///
    /// # Errors
    /// Returns the failure of the first-call install or the
    /// id seeding.
    pub(super) fn tool_call_counts<'a>(
        &mut self,
        ids: impl IntoIterator<Item = &'a ToolId>,
        frozen: bool,
    ) -> Result<&ToolCallCounts> {
        let Self {
            vm,
            counts,
            frozen_seeded,
            ..
        } = self;
        let vm = live_vm(vm.as_ref());
        let counts = match counts {
            Some(counts) => {
                let mut key = String::new();
                for id in ids {
                    key.clear();
                    let _ = write!(&mut key, "{id}");
                    counts.ensure(&key)?;
                }
                counts
            }
            None => counts.insert(install_first_call_state(vm, ids)?),
        };
        if frozen {
            *frozen_seeded = true;
        }
        Ok(counts)
    }

    /// Opens an adhoc tool call whose handler the shim is about to run.
    pub(super) fn push_adhoc_call(&mut self, call: AdhocCall) {
        self.adhoc_calls.push(call);
    }

    /// Closes the innermost open adhoc tool call; `None` when none is open.
    pub(super) fn pop_adhoc_call(&mut self) -> Option<AdhocCall> {
        self.adhoc_calls.pop()
    }

    /// Marks the innermost open adhoc tool call as having received a
    /// listing; a frame with no open call marks nothing.
    pub(super) fn mark_listing(&mut self) {
        if let Some(call) = self.adhoc_calls.last_mut() {
            call.listing = true;
        }
    }

    /// Records a call to `tool` in `turn` of `models.loop` `generation` that
    /// passed argument validation.
    pub(super) fn record_valid_arguments(&mut self, generation: u64, turn: u32, tool: &ToolId) {
        self.invalid_arg_retries
            .record_valid(generation, turn, tool);
    }

    /// Whether an earlier tool call in `turn` of `models.loop` `generation`
    /// failed argument validation.
    pub(super) fn turn_has_invalid_arguments(&self, generation: u64, turn: u32) -> bool {
        self.invalid_arg_retries.turn_has_invalid(generation, turn)
    }

    /// Records an invalid-argument failure for `tool` (wire name `alias`) in
    /// `turn` of `models.loop` `generation`.
    ///
    /// # Errors
    /// Returns [`ErrorCode::ToolInvalidArguments`](runvil_types::ErrorCode::ToolInvalidArguments)
    /// when `tool` exceeds the per-tool consecutive invalid-argument retry cap.
    pub(super) fn record_invalid_arguments(
        &mut self,
        generation: u64,
        turn: u32,
        tool: &ToolId,
        alias: &str,
        latest: &str,
    ) -> Result<()> {
        self.invalid_arg_retries
            .record_invalid(generation, turn, tool, alias, latest)
    }
}

/// Runs one section VM's setup sequence against a constructed, limited VM.
///
/// # Errors
/// Returns the [`Error`] of whichever step failed, after tearing the VM
/// down under `section_name`.
pub(crate) fn setup_section_vm<R, K, L, P>(
    vm: SectionVm<Uninjected>,
    args: &serde_json::Value,
    sys: serde_json::Value,
    var: Option<&serde_json::Value>,
    item: Option<&serde_json::Value>,
    selection: &Arc<Mutex<Option<ModelBinding>>>,
    emitter: &Emitter,
    section_name: &Arc<str>,
    file: &str,
    max_tool_iterations: usize,
    preludes: &[Prelude],
    #[cfg(test)] raw_shims: bool,
    read: R,
    resolve: K,
    load: L,
    render: P,
) -> Result<SectionVm>
where
    R: Fn(String, Option<LibraryKey>) -> std::result::Result<SectionRead, Error>
        + Send
        + Sync
        + 'static,
    K: Fn(String) -> std::result::Result<(LibraryKey, String), Error> + Send + Sync + 'static,
    L: Fn(&LibraryKey) -> std::result::Result<Library, Error> + Send + Sync + 'static,
    P: Fn(&str, Option<NonZeroU32>, ProseState<'_>) -> mlua::Result<String> + Send + Sync + 'static,
{
    vm.set_prompt_file(file);
    let mut vm = vm
        .inject_values(args, sys, var, selection)
        .map_err(|failure| failure.teardown(emitter, section_name))?;
    let installed: Result<()> = (|| {
        vm.install_engine_globals(emitter, Arc::clone(section_name))?;
        if let Some(item) = item {
            vm.install_item(item)?;
        }
        vm.install_control_globals(read)?;
        vm.install_coro_shims(max_tool_iterations)?;
        install_preludes(vm.lua(), preludes)?;
        vm.install_require(resolve, load, render, emitter, Arc::clone(section_name))?;
        #[cfg(test)]
        if raw_shims {
            runvil_lua::test_support::install_model_tool_call_shim(vm.lua())?;
        }
        Ok(())
    })();
    match installed {
        Ok(()) => Ok(vm),
        Err(error) => {
            vm.teardown(emitter, section_name);
            Err(error)
        }
    }
}

/// The live VM a frame's slot holds: `Some` from construction until the
/// frame's own [`Drop`] takes it for the teardown boundary, which is the
/// only place the slot clears. Every accessor reads the slot through here,
/// so the invariant is stated once.
#[expect(
    clippy::expect_used,
    reason = "the slot clears only in this frame's own Drop, so a live frame always holds its VM"
)]
fn live_vm(vm: Option<&SectionVm>) -> &SectionVm {
    vm.expect("a live frame holds its VM until drop")
}

/// The `{{ }}` renderer for one frame's prose templates, its own blocks'
/// and the libraries `require` loads alike: each render substitutes from
/// the chain's `args`, shared with the chain rather than copied,
/// the frame's `item`, and the section state the first read snapshots,
/// and places a failure in the file of the chain's prompt from the line
/// the template starts on.
fn prose_renderer(
    ctx: &ChainState,
    item: Option<&Arc<serde_json::Value>>,
) -> impl Fn(&str, Option<NonZeroU32>, ProseState<'_>) -> mlua::Result<String> + Send + Sync + 'static
{
    let args = Arc::clone(ctx.args());
    let prompt = Arc::clone(ctx.prompt());
    let item = item.map(Arc::clone);
    move |template: &str, line: Option<NonZeroU32>, state: ProseState<'_>| -> mlua::Result<String> {
        subst::substitute(
            template,
            &args,
            item.as_deref(),
            &state.var,
            state.sys,
            state.globals,
            prompt.file(),
            line,
        )
        .map_err(mlua::Error::external)
    }
}

/// Installs what a section's first tool call fixes: the counts behind
/// `tools.stats` and the current model (`sys.model`).
///
/// # Errors
/// Returns the failure of the counts install, the model resolution, or
/// the `sys` update.
fn install_first_call_state<'a>(
    vm: &SectionVm,
    ids: impl IntoIterator<Item = &'a ToolId>,
) -> Result<ToolCallCounts> {
    let counts = vm.install_tool_call_counts(ids)?;
    let resolved_model = vm.current_model()?;
    if let Some(binding) = resolved_model.as_ref() {
        let model = vm.model_checks().decide(
            "sys.model",
            Some(binding),
            || Ok(serde_json::Value::Null),
            || Ok(binding.deployment().map(|id| id.name().to_owned())),
        )?;
        vm.install_sys_model(model.as_deref())?;
    }
    Ok(counts)
}

impl Drop for SectionContext {
    fn drop(&mut self) {
        // The single teardown boundary: every exit path - success, error,
        // or early return - drops the frame, so the VM tears down exactly
        // once here. It uses `let-else` rather than `live_vm`, so the
        // destructor never panics.
        let Some(vm) = self.vm.take() else {
            return;
        };
        // The VM's teardown pair reports through the emitter's observer
        // seam, so it lands in the buffer ahead of the completion below.
        vm.teardown(self.reporting.emitter.as_ref(), &self.section_name);
        if self.completed {
            self.reporting
                .emitter
                .report(&self.section_name, event_lifecycle::SECTION_FINISHED);
        }
    }
}

#[cfg(test)]
mod tests {
    //! Tests for the JSON a section's Lua reads as `sys`: its keys, their
    //! value types, and which optional keys are left out.

    use runvil_engine_types::ids::{ChainId, TaskId};
    use serde_json::json;

    use super::SectionSys;

    fn sys() -> SectionSys<'static> {
        SectionSys {
            when: "2026-10-26T18:00:00+00:00",
            id: "0.2.1",
            taskid: TaskId::from(ChainId::root().child(2)).to_string(),
            section_name: "Draft",
            section_count: 3,
            index: None,
        }
    }

    #[test]
    fn sys_json_moves_the_rendered_task_id_into_the_object() {
        let sys = sys();
        let rendered = sys.taskid.as_ptr();
        let json = sys.into_json();
        assert_eq!(json["taskid"].as_str().expect("task id").as_ptr(), rendered);
    }

    #[test]
    fn sys_json_holds_the_five_shared_fields_with_a_string_task_id() {
        assert_eq!(
            sys().into_json(),
            json!({
                "when": "2026-10-26T18:00:00+00:00",
                "id": "0.2.1",
                "taskid": "0.2",
                "section_name": "Draft",
                "section_count": 3,
            })
        );
    }

    #[test]
    fn sys_json_leaves_out_an_unset_index_and_model_instead_of_writing_null() {
        let json = sys().into_json();
        assert!(
            json.get("index").is_none(),
            "an unset index is absent: {json}"
        );
        assert!(
            json.get("model").is_none(),
            "an unset model is absent: {json}"
        );
    }

    #[test]
    fn sys_json_adds_a_set_index_as_a_number_before_the_first_model_install() {
        let sys = SectionSys {
            index: Some(4),
            ..sys()
        };
        assert_eq!(
            sys.into_json(),
            json!({
                "when": "2026-10-26T18:00:00+00:00",
                "id": "0.2.1",
                "taskid": "0.2",
                "section_name": "Draft",
                "section_count": 3,
                "index": 4,
            })
        );
    }
}
