//! The chain scheduler: the coroutine protocol's state machine.
//!
//! One [`Scheduler`] per run, owned by the [`Run`](super::run::Run) that
//! the caller steps: no `Arc`, no `Mutex`, no sharing. One caller at a time
//! runs every chain step, and the Lua shims only yield (they never call
//! into Rust for suspending operations), so the scheduler state is
//! unreachable from Lua. Nothing here awaits, spawns, or sleeps: a leaf
//! request becomes an [`Effect`] the step hands out,
//! and the caller's [`EffectAnswer`] comes back through `resume`. The
//! scheduler is `Send` and moves between threads between calls.

mod admission;
mod chain;
pub(in crate::execute) mod chat;
mod effects;
mod inbox;
pub(super) mod models;
mod tasks;
#[cfg(test)]
pub(crate) mod test_hooks;
mod tool_call;

use std::collections::VecDeque;
use std::sync::Arc;

use runvil_engine_types::cancel::CancelHandle;
use runvil_engine_types::event_lifecycle::{self as lifecycle, Lifecycle};
use runvil_engine_types::ids::AbandonReason;
use runvil_lua::{Answer, Blocked, CoroStep, LibraryKey, LuaBlockResult, Request, YieldParse};
use runvil_prompt::{Block, Prompt, Section};
use runvil_types::{Error, ErrorCode, place};
use runvil_vfs::{ExecId, Origin, ScopeHandle, VfsError, VfsOp, VfsOutcome};

use crate::execute::context::{ChainState, chain_args, empty_args};
use crate::execute::run::{Effect, EffectAnswer, EffectId, Step, VfsAsker};
use crate::execute::section_context::TaskSeed;
use crate::section_path::{SectionIndex, SectionPos};
use crate::{Result, error};
use admission::TaskQueue;
use chain::{Chain, ChainArena, ChainIndex, ChainKind, Parked, Running};
use chat::accept_infer;
use effects::{
    Arrival, Asking, CallSite, Continuation, EffectTable, Pending, StoreOp, ToolCallContinuation,
};
use inbox::{Inboxes, main_task};
use tasks::{TaskArena, TaskEntry};

/// The run's final result when the root walk ends with no text: by running
/// past its last top-level section, a prompt with no section included, or
/// at a `return` that gave no value.
const GENERIC_COMPLETION: &str = "done";

/// The most precise prompt-source line known for `blocks`: the first
/// compiled chunk's absolute source line, else the prompt's opening line.
fn first_chunk_line(blocks: &[Block]) -> u32 {
    blocks
        .iter()
        .find_map(|block| match block {
            Block::Lua(program) => Some(program.source_line().get()),
            _ => None,
        })
        .unwrap_or(1)
}

/// The observability origin for a capability the run acquires.
fn prompt_origin(prompt: &Prompt, label: &str, blocks: &[Block]) -> Origin {
    Origin::at(label, prompt.frontmatter().name(), first_chunk_line(blocks))
}

/// Whether `op` mutates files or directories.
fn is_mutating(op: &VfsOp) -> bool {
    matches!(
        op,
        VfsOp::Write { .. }
            | VfsOp::Append { .. }
            | VfsOp::StrReplace { .. }
            | VfsOp::Delete { .. }
            | VfsOp::Mkdir { .. }
            | VfsOp::Remove { .. }
            | VfsOp::Rename { .. }
            | VfsOp::Copy { .. }
    )
}

/// The path reported when a tool file request is refused before issue.
fn op_path(op: &VfsOp) -> &str {
    match op {
        VfsOp::Write { path, .. }
        | VfsOp::Append { path, .. }
        | VfsOp::StrReplace { path, .. }
        | VfsOp::Delete { path }
        | VfsOp::Mkdir { path, .. }
        | VfsOp::Remove { path, .. }
        | VfsOp::Read { path, .. }
        | VfsOp::ReadNumbered { path, .. }
        | VfsOp::Exists { path }
        | VfsOp::Stat { path }
        | VfsOp::List { path }
        | VfsOp::ReadRange { path, .. } => path,
        VfsOp::Glob { pattern } => pattern,
        VfsOp::Rename { from, .. } | VfsOp::Copy { from, .. } => from,
    }
}

/// The run's phase, as the step loop reads it.
enum Phase {
    /// No chain has started: the next step checks that the run can start,
    /// then starts the root walk.
    Fresh,
    /// Chains run; the result is undecided.
    Running,
    /// The result is decided and the run's end boundary reported, unless
    /// the run ended before it started and so reported nothing; `Done`
    /// waits on the outstanding effects.
    Ending(Result<String>),
    /// `Done` was returned.
    Done,
}

/// What a chain parks on when it yields `request`; `None` for the arms
/// answered inline.
fn parked_on(request: &Request) -> Option<Parked> {
    match request {
        Request::Infer { .. }
        | Request::Chat { .. }
        | Request::ModelGetAll { .. }
        | Request::ModelAvailable { .. }
        | Request::ModelSelect { .. }
        | Request::ModelCurrent => Some(Parked::Simple(Blocked::Chat)),
        Request::Call { .. } | Request::Execute { .. } => Some(Parked::Simple(Blocked::Call)),
        Request::JoinAny { .. } => Some(Parked::Tasks(Vec::new())),
        Request::Receive | Request::Reply { .. } => Some(Parked::Inbox { waiting: false }),
        Request::ToolCall { .. } => Some(Parked::Simple(Blocked::ToolCall)),
        Request::ToolCalls { .. } => Some(Parked::Batch {
            slots: Box::default(),
            pending: 0,
        }),
        Request::Store { .. } => Some(Parked::Simple(Blocked::Store)),
        Request::Spawn { .. }
        | Request::TryReceive
        | Request::Timer { .. }
        | Request::Ready { .. }
        | Request::Status { .. }
        | Request::Pending
        | Request::Concurrency { .. }
        | Request::Note { .. }
        | Request::Send { .. }
        | Request::Arrivals
        | Request::Cancel { .. }
        | Request::CancelTimer { .. }
        | Request::AdhocToolDone { .. } => None,
    }
}

/// The succeeded/failed observation pair one store operation reports;
/// nothing for an operation that no `store` function asks for.
fn vfs_observations(op: StoreOp) -> Option<(Lifecycle, Lifecycle)> {
    let pair = match op {
        StoreOp::Write => (lifecycle::VFS_WRITE_SUCCEEDED, lifecycle::VFS_WRITE_FAILED),
        StoreOp::Append => (
            lifecycle::VFS_APPEND_SUCCEEDED,
            lifecycle::VFS_APPEND_FAILED,
        ),
        StoreOp::Read => (lifecycle::VFS_READ_SUCCEEDED, lifecycle::VFS_READ_FAILED),
        StoreOp::ReadNumbered => (
            lifecycle::VFS_READ_NUMBERED_SUCCEEDED,
            lifecycle::VFS_READ_NUMBERED_FAILED,
        ),
        StoreOp::StrReplace => (
            lifecycle::VFS_REPLACE_SUCCEEDED,
            lifecycle::VFS_REPLACE_FAILED,
        ),
        StoreOp::Delete => (
            lifecycle::VFS_DELETE_SUCCEEDED,
            lifecycle::VFS_DELETE_FAILED,
        ),
        StoreOp::Glob => (lifecycle::VFS_GLOB_SUCCEEDED, lifecycle::VFS_GLOB_FAILED),
        StoreOp::Exists => (
            lifecycle::VFS_EXISTS_SUCCEEDED,
            lifecycle::VFS_EXISTS_FAILED,
        ),
        StoreOp::Other => return None,
    };
    Some(pair)
}

/// Classifies one store operation's failure for the answer channel.
fn classify_vfs_failure(op: StoreOp, cause: &VfsError) -> Error {
    match cause {
        VfsError::Conflict { detail, .. } => error::make_determinism_error(detail),
        cause => error::make_store_op_kind_error(op == StoreOp::Glob, cause),
    }
}

/// Exhaustion interrupts Lua through the run-local cancel flag. It can
/// also happen during teardown or the terminal report itself. Resolve it
/// after the last report so a failed stamp always wins, even over success.
fn ending(result: Result<String>, exhausted: bool) -> Result<String> {
    if exhausted {
        Err(error::make_stamp_limit_error())
    } else {
        result
    }
}

/// The result `Done` reports for a run that ended with `result`.
fn finished(result: Result<String>) -> Result<String> {
    result.map_err(|error| {
        if error.code.number() / 100 != 8 {
            return error;
        }
        Error {
            code: ErrorCode::Internal,
            prose: ErrorCode::Internal.prose().to_owned(),
            ..error
        }
    })
}

/// The coroutine protocol's driver: the chain arena, ready queue, effect
/// table, task arena, and admission, owned outright by the run.
pub(crate) struct Scheduler {
    models: runvil_models::ModelSnapshot,
    pub(super) inference_refusal: Option<Error>,
    /// The root chain's state: cloned to start the root walk, and read for
    /// the root task's emitter, which reports the run's end.
    ctx: ChainState,
    /// The chain arena: append-only, indexed by [`ChainIndex`].
    chains: ChainArena,
    /// Chains eligible to resume (FIFO); empty whenever a step returns,
    /// because `drain` runs it dry or the run's end clears it.
    ready: VecDeque<ChainIndex>,
    /// The effect table: every issued effect the caller has not answered
    /// yet, and the step's outgoing queue of issued and withdrawn effects.
    effects: EffectTable,
    /// The task arena.
    tasks: TaskArena,
    /// The inboxes.
    inboxes: Inboxes,
    /// Task admission queue: the chains waiting for slots and holding them.
    admission: TaskQueue,
    /// Post-render chat rounds deferred until `step()` so model replacements
    /// applied between `resume()` and `step()` govern the issued `Effect::Chat`.
    pending_renders: Vec<(
        ChainIndex,
        runvil_lua::MessageList,
        Box<runvil_types::ModelBinding>,
        Arc<runvil_lua::RenderedTools>,
    )>,
    /// Where the step loop stands.
    phase: Phase,
    /// Whether the most recent [`Self::step`] ended the run via cancellation.
    canceled_in_step: bool,
    /// The handle on the run's scope.
    scope: Option<ScopeHandle>,
}

impl Drop for Scheduler {
    fn drop(&mut self) {
        self.end_scope();
    }
}

impl Scheduler {
    /// Builds the scheduler for one run over `ctx`'s prompt. Nothing runs
    /// or reports until the first step.
    pub(super) fn new(ctx: ChainState, models: runvil_models::ModelSnapshot) -> Self {
        Self {
            models,
            inference_refusal: None,
            ctx,
            chains: ChainArena::new(),
            ready: VecDeque::new(),
            effects: EffectTable::default(),
            tasks: TaskArena::default(),
            inboxes: Inboxes::default(),
            admission: TaskQueue::default(),
            pending_renders: Vec::new(),
            phase: Phase::Fresh,
            canceled_in_step: false,
            scope: None,
        }
    }

    /// Ends the run's scope, once: every access still held in it refuses
    /// its next operation, and its claims stop conflicting.
    fn end_scope(&mut self) {
        if let Some(scope) = self.scope.take() {
            scope.end();
        }
    }

    /// The handle on the run's scope, for a fork of one of the run's
    /// accesses.
    fn run_scope(&self) -> Result<&ScopeHandle> {
        self.scope
            .as_ref()
            .ok_or_else(|| error::make_internal_error("the run holds no scope handle"))
    }

    /// Issues one leaf effect for chain `id`, stamped with the chain's task
    /// provenance, into the effect table with `resume`.
    fn issue(&mut self, id: ChainIndex, effect: Effect, resume: Continuation) -> Option<EffectId> {
        let provenance = self.chains[id].ctx.emitter().stamp_effect()?;
        Some(self.effects.issue(id, provenance, effect, resume))
    }

    /// Whether the run's result is decided.
    pub(crate) fn is_ended(&self) -> bool {
        matches!(self.phase, Phase::Ending(_) | Phase::Done)
    }

    pub(crate) fn canceled_in_step(&self) -> bool {
        self.canceled_in_step
    }

    fn check_canceled(&mut self) -> bool {
        let canceled = self.ctx.cancel().is_canceled();
        if canceled && self.ctx.caller_canceled() {
            self.canceled_in_step = true;
        }
        canceled
    }

    /// Whether the run's result is decided.
    #[cfg(test)]
    pub(super) fn decided(&self) -> bool {
        self.is_ended()
    }

    /// The run's cancel flag.
    pub(super) fn cancel_handle(&self) -> &CancelHandle {
        self.ctx.cancel()
    }

    /// The name of the run's phase, for the run's `Debug` output.
    pub(super) fn phase_name(&self) -> &'static str {
        match self.phase {
            Phase::Fresh => "fresh",
            Phase::Running => "running",
            Phase::Ending(_) => "ending",
            Phase::Done => "done",
        }
    }

    /// Answers `id` at once with `answer` and queues it to resume.
    fn answer_inline(&mut self, id: ChainIndex, answer: Result<Answer>) -> Result<()> {
        self.chains[id].deliver(answer)?;
        self.ready.push_back(id);
        Ok(())
    }

    fn report_started(&self) {
        self.ctx.emitter().report(
            self.ctx.prompt().frontmatter().name(),
            lifecycle::RUN_STARTED,
        );
    }

    fn report_ended(&self, success: bool) {
        self.ctx.emitter().report(
            self.ctx.prompt().frontmatter().name(),
            if success {
                lifecycle::RUN_SUCCEEDED
            } else {
                lifecycle::RUN_FAILED
            },
        );
    }

    /// Drains the ready queue and returns the step's outcome.
    pub(crate) fn step(&mut self) -> Step {
        self.canceled_in_step = false;
        if !matches!(self.phase, Phase::Ending(_) | Phase::Done) && !self.pending_renders.is_empty()
        {
            if self.check_canceled() {
                self.pending_renders.clear();
                self.end(Err(Error::canceled()));
            } else {
                for (chain, list, binding, frozen) in std::mem::take(&mut self.pending_renders) {
                    if self.chains[chain].access.is_none() {
                        continue;
                    }
                    if self.models.catalog().models().is_empty()
                        && let Some(error) = self.inference_refusal.clone()
                    {
                        self.pending_renders.clear();
                        self.end(Err(error));
                        break;
                    }
                    if let Err(error) =
                        self.dispatch_round(chain, &list, Some(*binding), Some(frozen))
                    {
                        self.end(Err(error));
                        break;
                    }
                }
            }
        }
        if matches!(self.phase, Phase::Ending(_)) {
            self.inboxes.keep_undelivered();
        } else if let Err(error) = self.apply_deliveries() {
            self.end(Err(error));
        }
        if matches!(self.phase, Phase::Fresh) {
            if let Err(error) = self.check_start() {
                let error = if self.check_canceled() {
                    Error::canceled()
                } else {
                    error
                };
                self.phase = Phase::Ending(Err(error));
            } else {
                self.phase = Phase::Running;
                self.report_started();
                if self.ctx.stamps_exhausted() {
                    self.end(Err(error::make_stamp_limit_error()));
                } else if let Err(error) = self.start_root_walk() {
                    self.end(Err(error));
                }
            }
        }
        if matches!(self.phase, Phase::Running) {
            self.drain();
        }
        let waiting_for_input = self.chains.inbox_reader(main_task()).is_some();
        if matches!(self.phase, Phase::Running)
            && self.ready.is_empty()
            && !self.effects.has_awaited()
            && !waiting_for_input
        {
            let waiting = self.chains.inbox_waiters();
            let error = if waiting.is_empty() {
                error::make_internal_error(
                    "the scheduler stalled with no ready chain, no in-flight request, \
                     and no queued chain that can be admitted",
                )
            } else {
                error::make_stalled_error(&waiting)
            };
            self.end(Err(error));
        }
        let (effects, withdrawn) = self.effects.take_step();
        let events = self.ctx.take_events();
        let answered = self.effects.all_answered();
        match std::mem::replace(&mut self.phase, Phase::Done) {
            Phase::Ending(result) if answered => {
                self.end_scope();
                Step::Done {
                    result: finished(result),
                    events,
                    unread: self.inboxes.take_unread(),
                }
            }
            Phase::Done => Step::Done {
                result: Err(error::make_internal_error(
                    "a finished run cannot be stepped again",
                )),
                events,
                unread: self.inboxes.take_unread(),
            },
            phase @ (Phase::Fresh | Phase::Running | Phase::Ending(_)) => {
                self.phase = phase;
                Step::Pending {
                    effects,
                    events,
                    withdrawn,
                    waiting_for_input,
                }
            }
        }
    }

    /// Applies one effect's answer.
    pub(crate) fn resume(&mut self, id: EffectId, answer: EffectAnswer) {
        if matches!(self.phase, Phase::Done) {
            return;
        }
        let parked = match self.effects.arrive(id) {
            Arrival::Awaited(parked) => parked,
            Arrival::Orphaned => return,
            Arrival::Unknown => {
                self.end(Err(error::make_internal_error(
                    "an answer arrived for an effect the run did not issue or already answered",
                )));
                return;
            }
        };
        if let Err(error) = self.apply_answer(parked, answer) {
            self.end(Err(error));
        }
    }

    /// Applies one file request of the open tool call `call`.
    ///
    /// Returns `Ok(Some(id))` for the issued `Vfs` effect, or `Ok(None)` when
    /// no effect is issued (withdrawn call, exhausted stamps, invalid call
    /// ending the run, or finished run).
    ///
    /// # Errors
    /// Returns [`VfsError::PermissionDenied`] when a tool whose descriptor
    /// leaves `changes_files` false asks for a mutating file operation.
    pub(crate) fn request_file(
        &mut self,
        call: EffectId,
        op: VfsOp,
    ) -> std::result::Result<Option<EffectId>, VfsError> {
        if matches!(self.phase, Phase::Done) {
            return Ok(None);
        }
        match self.effects.asking(call) {
            Asking::Awaited(chain, access, changes_files) => {
                if !changes_files && is_mutating(&op) {
                    return Err(VfsError::PermissionDenied {
                        path: op_path(&op).to_owned(),
                        reason: "tool does not declare changes_files".to_owned(),
                    });
                }
                let effect = Effect::Vfs {
                    asker: VfsAsker::Tool { call },
                    access,
                    op,
                };
                if let Some(id) = self.issue(chain, effect, Continuation::ToolVfs) {
                    Ok(Some(id))
                } else {
                    self.end(Err(error::make_stamp_limit_error()));
                    Ok(None)
                }
            }
            Asking::Orphaned => Ok(None),
            Asking::NotACall => {
                self.end(Err(error::make_internal_error(
                    "a file request named an effect that is no outstanding tool call of the run",
                )));
                Ok(None)
            }
        }
    }

    /// Checks that the run can start.
    fn check_start(&self) -> Result<()> {
        self.ctx.prompt().check_version()?;
        if let Some(refusal) = self.ctx.refusal() {
            return Err(refusal.clone());
        }
        Ok(())
    }

    /// Runs every ready chain to its next suspension point.
    fn drain(&mut self) {
        while matches!(self.phase, Phase::Running) {
            if self.check_canceled() {
                self.end(Err(Error::canceled()));
                return;
            }
            let Some(id) = self.ready.pop_front() else {
                if let Err(error) = self.admit() {
                    self.end(Err(error));
                    return;
                }
                if self.ready.is_empty() {
                    return;
                }
                continue;
            };
            let ended = match self.step_chain(id) {
                Ok(ended) => ended,
                Err(error) => {
                    if self.check_canceled() {
                        self.end(Err(Error::canceled()));
                        return;
                    }
                    self.finish(id, Err(error))
                }
            };
            if let Some(result) = ended {
                self.end(result);
                return;
            }
        }
    }

    /// Decides the run.
    pub(super) fn end(&mut self, result: Result<String>) {
        match self.phase {
            Phase::Ending(_) | Phase::Done => return,
            Phase::Fresh => {}
            Phase::Running => {
                self.settle_all_tasks(AbandonReason::RunTerminated);
                self.teardown();
                self.report_ended(result.is_ok());
            }
        }
        self.phase = Phase::Ending(ending(result, self.ctx.stamps_exhausted()));
    }

    /// Drops every chain's live state in the teardown order, orphans every
    /// awaited effect, and withdraws every outstanding effect.
    fn teardown(&mut self) {
        self.ready.clear();
        self.pending_renders.clear();
        self.admission.clear();
        self.join_all_owned_tasks();
        for chain in self.chains.iter_mut() {
            let unread = chain.take_unread_messages();
            self.inboxes.put_back(&chain.task, unread);
            chain.entered = None;
            chain.access = None;
            chain.clear_ended();
        }
        self.effects.orphan_all();
    }

    fn join_all_owned_tasks(&self) {
        for (owner, chain) in self.chains.iter() {
            let Some(access) = chain.access.as_ref() else {
                continue;
            };
            self.join_owned_tasks(owner, access);
        }
    }

    /// Runs one ready chain to its next suspension point. Returns
    /// `Ok(Some(result))` when the step ended the run.
    fn step_chain(&mut self, id: ChainIndex) -> Result<Option<Result<String>>> {
        if let Some(Parked::Deferred(request)) = self.chains[id].parked.take() {
            self.dispatch(id, *request)?;
            return Ok(None);
        }
        let Chain {
            ctx,
            walk,
            entered,
            entered_name,
            ..
        } = &mut self.chains[id];
        let Some(entered) = entered.as_mut() else {
            return self.advance_entry(id);
        };
        let prompt = ctx.prompt().as_ref();
        let blocks = walk
            .current()
            .section(prompt)
            .map_or(&[][..], Section::blocks);
        let name = entered_name.get(walk, ctx);
        let emitter = ctx.emitter();
        let result = if let Some(running) = entered.running.take() {
            let Running {
                coroutine,
                answer: Some(answer),
            } = running
            else {
                return Err(error::make_internal_error(
                    "a ready chain's suspended coroutine waits on its answer",
                ));
            };
            let Some(Block::Lua(program)) = entered.block_in(blocks) else {
                return Err(error::make_internal_error(
                    "a suspended coroutine's block is Lua",
                ));
            };
            entered
                .frame
                .vm()
                .resume_block_coro_answer(program, &coroutine, answer)
        } else {
            match entered.block_in(blocks) {
                Some(Block::Lua(program)) => {
                    emitter.report(name, lifecycle::LUA_CHUNK_STARTED);
                    let pending = entered.pending_prose.take();
                    if let Err(error) = entered.frame.install_lazy_prose(ctx, pending) {
                        emitter.report(name, lifecycle::LUA_CHUNK_FAILED);
                        return Err(place(error, prompt.file(), Some(program.source_line())));
                    }
                    entered.frame.vm().start_block_coro(program)
                }
                Some(Block::Prose { text, line, .. }) => {
                    entered.pending_prose = Some((text.clone(), *line));
                    entered.block = entered.block.next();
                    self.ready.push_back(id);
                    return Ok(None);
                }
                Some(_) => {
                    return Err(error::make_internal_error(
                        "an unrecognized block kind cannot advance",
                    ));
                }
                None => {
                    self.chains[id].end_section()?;
                    self.ready.push_back(id);
                    return Ok(None);
                }
            }
        };
        let step = match result {
            Ok(step) => step,
            Err(error) => {
                emitter.report(name, lifecycle::LUA_CHUNK_FAILED);
                return Err(error);
            }
        };
        match step {
            CoroStep::Yielded(coroutine, values) => {
                let parsed = entered.frame.vm().request_from_yield(&values);
                if let YieldParse::Malformed(malformed) = parsed {
                    emitter.report(name, lifecycle::LUA_CHUNK_FAILED);
                    return Err(place(
                        malformed,
                        prompt.file(),
                        entered.frame.vm().call_line(),
                    ));
                }
                entered.running = Some(Running {
                    coroutine,
                    answer: None,
                });
                match parsed {
                    YieldParse::Request(request) => self.dispatch(id, request)?,
                    YieldParse::Refused(refusal) => self.answer_inline(id, Err(refusal))?,
                    YieldParse::Malformed(_) => unreachable!(),
                }
            }
            CoroStep::Done(done) => {
                emitter.report(name, lifecycle::LUA_CHUNK_SUCCEEDED);
                match done {
                    LuaBlockResult::Jump(path, line) => {
                        self.chains[id].apply_jump(&path, line)?;
                        self.ready.push_back(id);
                    }
                    LuaBlockResult::Returned(value) => return Ok(self.finish(id, Ok(value))),
                    LuaBlockResult::RanOff => {
                        entered.block = entered.block.next();
                        self.ready.push_back(id);
                    }
                }
            }
        }
        Ok(None)
    }

    /// Dispatches one validated request from a suspended chain.
    fn dispatch(&mut self, id: ChainIndex, request: Request) -> Result<()> {
        // Timer recovery can inspect, signal or cancel the task holding
        // the last slot. Queue new work before it produces any effects.
        if matches!(
            request,
            Request::Infer { .. }
                | Request::Chat { .. }
                | Request::ToolCall { .. }
                | Request::ToolCalls { .. }
                | Request::Store { .. }
                | Request::Call { .. }
                | Request::Execute { .. }
                | Request::Spawn { .. }
        ) && self.wake_for_slots(id)?
        {
            self.chains[id].parked = Some(Parked::Deferred(Box::new(request)));
            return Ok(());
        }
        self.chains[id].parked = parked_on(&request);
        if matches!(request, Request::Infer { .. } | Request::Chat { .. })
            && self.models.catalog().models().is_empty()
            && let Some(error) = self.inference_refusal.clone()
        {
            self.end(Err(error));
            return Ok(());
        }
        match request {
            Request::Infer { prompt, binding } => self.dispatch_infer(id, prompt, binding),
            Request::Call {
                target,
                args,
                var,
                from,
            } => self.dispatch_call(id, &target, args, var, from.as_ref()),
            Request::Execute { name, args } => self.dispatch_execute(id, &name, args),
            Request::Spawn {
                target,
                args,
                item,
                index,
                var,
                from,
            } => self.dispatch_spawn(
                id,
                &target,
                args,
                TaskSeed {
                    item: item.map(Arc::new),
                    index,
                },
                var,
                from.as_ref(),
            ),
            Request::Timer { duration } => {
                let answer = self.prepare_timer(id, duration).map(Answer::Timer);
                self.answer_inline(id, answer)
            }
            Request::JoinAny { tasks, timer } => self.dispatch_join_any(id, tasks, timer),
            Request::Ready { task } => {
                let answer = self.tasks.owned(id, &task).map(TaskEntry::is_ready);
                self.answer_inline(id, answer.map(Answer::Ready))
            }
            Request::Status { task } => {
                let answer = self.task_status(id, &task).map(Box::new);
                self.answer_inline(id, answer.map(Answer::Status))
            }
            Request::Pending => {
                let tasks = self.tasks.live_author_tasks(id);
                self.answer_inline(id, Ok(Answer::Pending(tasks)))
            }
            Request::Concurrency { limit } => self.dispatch_concurrency(id, limit),
            Request::Note { text } => {
                self.tasks.set_note(&self.chains[id].task, text);
                self.answer_inline(id, Ok(Answer::Note))
            }
            Request::Receive => self.dispatch_receive(id),
            Request::TryReceive => self.dispatch_try_receive(id),
            Request::Send { task, text } => self.dispatch_send(id, &task, text),
            Request::Reply { text } => self.dispatch_reply(id, text),
            Request::Arrivals => {
                let arrived = self.inboxes.take_all(&self.chains[id].task);
                self.answer_inline(id, Ok(Answer::Arrivals(arrived)))
            }
            Request::Cancel { task } => {
                let answer = self.cancel_task(id, &task);
                self.answer_inline(id, answer.map(|()| Answer::Cancel))
            }
            Request::CancelTimer { task } => {
                let answer = self.cancel_timer(id, &task);
                self.answer_inline(id, answer.map(|()| Answer::Cancel))
            }
            Request::ToolCall { alias, args, model } => {
                self.dispatch_tool_call(id, &alias, args, model)
            }
            Request::ToolCalls { calls, turn } => self.dispatch_tool_calls(id, calls, turn),
            Request::AdhocToolDone { outcome } => self.dispatch_adhoc_tool_done(id, outcome),
            Request::Store { op } => self.dispatch_vfs(id, op),
            Request::Chat { list, binding } => self.dispatch_round(id, &list, binding, None),
            Request::ModelGetAll { name } => {
                let answer = self
                    .models
                    .get_all(&name)
                    .map(|bindings| Answer::ModelHandleList(bindings.to_vec()));
                self.answer_inline(id, answer)
            }
            Request::ModelAvailable { kind } => self.dispatch_model_available(id, kind),
            Request::ModelSelect {
                target,
                changes,
                reset_thinking,
                set_current,
            } => self.dispatch_model_select(id, target, changes, reset_thinking, set_current),
            Request::ModelCurrent => self.dispatch_model_current(id),
        }
    }

    /// Dispatches a `call` request: constructs the child chain and
    /// enqueues it.
    fn dispatch_call(
        &mut self,
        id: ChainIndex,
        target: &str,
        args: Option<serde_json::Value>,
        var: Arc<serde_json::Value>,
        from: Option<&LibraryKey>,
    ) -> Result<()> {
        let prepared: Result<ChainIndex> = (|| {
            let chain = &self.chains[id];
            let depth = chain.call_depth.deeper()?;
            let child_ctx = match args {
                Some(args) => chain.ctx.with_args(args),
                None => chain.ctx.clone(),
            };
            let access = Arc::clone(chain.access()?);
            let child_concurrency = chain.concurrency;
            let model = chain.current_model()?;
            let resolved = chain.resolve_chain_target(target, from)?;
            let lineage = self.chains[id].next_child_id()?;
            self.start_chain(
                lineage,
                child_ctx,
                model,
                access,
                resolved.pos,
                ChainKind::Call { parent: id },
                var,
                depth,
                child_concurrency,
            )
        })();
        match prepared {
            Ok(child) => {
                self.ready.push_back(child);
                Ok(())
            }
            Err(error) => self.answer_inline(id, Err(error)),
        }
    }

    /// Dispatches an `execute` request: constructs the chain that runs
    /// the named prompt and enqueues it.
    fn dispatch_execute(
        &mut self,
        id: ChainIndex,
        name: &str,
        args: Option<serde_json::Value>,
    ) -> Result<()> {
        let prepared: Result<ChainIndex> = (|| {
            let chain = &self.chains[id];
            let depth = chain.call_depth.deeper()?;
            let caller = chain.ctx.prompt();
            let listed = caller.frontmatter().prompts();
            if !listed.iter().any(|listed| listed == name) {
                return Err(error::make_prompt_not_listed_error(
                    name,
                    caller.file(),
                    listed,
                ));
            }
            let executed = chain
                .ctx
                .prompt_named(name)
                .ok_or_else(|| error::make_prompt_not_held_error(name, caller.file()))?;
            let given = match args {
                None => serde_json::json!({}),
                Some(args) => chain_args(args),
            };
            let accepted = runvil_prompt::detail::accept_args_value(executed, given)?;
            let access = Arc::clone(chain.access()?);
            let child_concurrency = chain.concurrency;
            let lineage = self.chains[id].next_child_id()?;
            let child_ctx = self.chains[id]
                .ctx
                .with_prompt(name, accepted, lineage.clone())
                .ok_or_else(|| {
                    error::make_internal_error(
                        "the run holds the prompt whose arguments it just checked",
                    )
                })?;
            let model = self.models.initial_default(child_ctx.model_set());
            self.start_chain(
                lineage,
                child_ctx,
                model,
                access,
                SectionPos::top(SectionIndex::FIRST),
                ChainKind::Call { parent: id },
                empty_args(),
                depth,
                child_concurrency,
            )
        })();
        match prepared {
            Ok(child) => {
                self.ready.push_back(child);
                Ok(())
            }
            Err(error) => self.answer_inline(id, Err(error)),
        }
    }

    /// Dispatches a `store` request.
    fn dispatch_vfs(&mut self, id: ChainIndex, op: VfsOp) -> Result<()> {
        let chain = &self.chains[id];
        let held = chain.ctx.store()?;
        let view = held.store.view(chain.access()?).map_err(|cause| {
            let line = chain.frame().ok().and_then(|frame| frame.vm().call_line());
            place(
                error::make_store_error(&cause),
                chain.ctx.prompt().file(),
                line,
            )
        })?;
        // A view error takes precedence. Only a stamped effect needs an
        // owned store path and a shared view.
        let provenance = chain
            .ctx
            .emitter()
            .stamp_effect()
            .ok_or_else(error::make_stamp_limit_error)?;
        let kind = StoreOp::from_op(&op);
        let effect = Effect::Vfs {
            asker: VfsAsker::Lua {
                store: held.made_for.clone(),
            },
            access: Arc::new(view),
            op,
        };
        self.effects
            .issue(id, provenance, effect, Continuation::Vfs(kind));
        Ok(())
    }

    /// Applies one performed effect's answer to `parked`.
    fn apply_answer(&mut self, parked: Pending, answer: EffectAnswer) -> Result<()> {
        let Pending { chain, resume } = parked;
        let slot = match &resume {
            Continuation::ToolCall(call) => {
                self.end_tool_call(chain, call.exec());
                match call.site {
                    CallSite::Batch { slot, .. } => Some(slot),
                    CallSite::Script | CallSite::Model { .. } => None,
                }
            }
            Continuation::Infer { .. }
            | Continuation::Chat { .. }
            | Continuation::Render(_)
            | Continuation::Vfs(_)
            | Continuation::ToolVfs
            | Continuation::Timer(_) => None,
        };
        let answer = match (resume, answer) {
            (Continuation::Timer(task), EffectAnswer::Dropped) => return self.drop_timer(&task),
            (Continuation::ToolVfs, EffectAnswer::VfsReceipt(_) | EffectAnswer::Dropped) => {
                return Ok(());
            }
            (_, EffectAnswer::Dropped) => Err(Error::canceled()),
            (
                Continuation::Infer {
                    round,
                    debug_request,
                },
                EffectAnswer::Chat(result),
            ) => {
                let chain_ref = &self.chains[chain];
                accept_infer(
                    result.map(|(completion, _)| completion),
                    round,
                    debug_request,
                    chain_ref.ctx.reporting(),
                    chain_ref.section_name(),
                )
                .map(Answer::Infer)
            }
            (
                Continuation::Chat {
                    round,
                    debug_request,
                    binding,
                },
                EffectAnswer::Chat(result),
            ) => self.accept_chat(chain, round, debug_request, *binding, result)?,
            (Continuation::Render(_), EffectAnswer::RenderFailed(error)) => return Err(error),
            (Continuation::Render(binding), EffectAnswer::Render(rendered)) => {
                return match self.chains[chain].merge_render(rendered) {
                    Ok((list, frozen)) => {
                        self.pending_renders.push((chain, list, binding, frozen));
                        Ok(())
                    }
                    Err(error) => self.answer_inline(chain, Err(error)),
                };
            }
            (Continuation::ToolCall(call), EffectAnswer::ToolCall(result)) => self
                .accept_tool_call(chain, call, result)
                .map(Answer::ToolCallResult),
            (Continuation::Vfs(op), EffectAnswer::Vfs(result)) => {
                match self.accept_vfs(chain, op, result) {
                    Err(error) if error.code == ErrorCode::Determinism => return Err(error),
                    result => result.map(Answer::Store),
                }
            }
            (Continuation::Timer(task), EffectAnswer::Timer) => return self.fire_timer(&task),
            (
                Continuation::Infer { .. }
                | Continuation::Chat { .. }
                | Continuation::Render(_)
                | Continuation::ToolCall(_)
                | Continuation::Vfs(_)
                | Continuation::ToolVfs
                | Continuation::Timer(_),
                EffectAnswer::Chat(_)
                | EffectAnswer::Render(_)
                | EffectAnswer::RenderFailed(_)
                | EffectAnswer::ToolCall(_)
                | EffectAnswer::Vfs(_)
                | EffectAnswer::VfsReceipt(_)
                | EffectAnswer::Timer,
            ) => {
                return Err(error::make_internal_error(
                    "an effect's answer must be of the effect's own kind",
                ));
            }
        };
        if let Some(slot) = slot {
            return self.fill_batch_slot(chain, slot, answer);
        }
        self.answer_inline(chain, answer)
    }

    /// Ends `exec`, the identity of the tool call `chain` was parked on.
    fn end_tool_call(&self, chain: ChainIndex, exec: ExecId) {
        let Some(scope) = &self.scope else {
            return;
        };
        let owner = self.chains[chain].access().ok().map(|access| access.id());
        scope.end_access(owner, exec);
    }

    /// Applies a store operation's answer.
    fn accept_vfs(
        &self,
        id: ChainIndex,
        op: StoreOp,
        result: std::result::Result<VfsOutcome, VfsError>,
    ) -> Result<VfsOutcome> {
        let chain = &self.chains[id];
        if let Some((succeeded, failed)) = vfs_observations(op) {
            chain.ctx.emitter().report(
                chain.section_name(),
                if result.is_ok() { succeeded } else { failed },
            );
        }
        result.map_err(|cause| {
            let line = chain.frame().ok().and_then(|frame| frame.vm().call_line());
            place(
                classify_vfs_failure(op, &cause),
                chain.ctx.prompt().file(),
                line,
            )
        })
    }
}
